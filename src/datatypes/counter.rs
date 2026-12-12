use std::sync::Arc;

use tracing::trace;

use crate::{
    DatatypeError, IntoString,
    datatypes::{
        common::{ReturnType, datatype_instrument},
        datatype::DatatypeBlanket,
        transactional::{TransactionContext, TransactionalDatatype},
    },
    errors::{BoxedError, datatypes::InternalReason, messages::datatype as msg},
    operations::Operation,
};

/// A conflict-free datatype that accumulates signed increments.
///
/// The value starts at `0`. Replicas converge to the sum of their increments.
/// Addition wraps modulo 2^64, including during rollback.
///
/// Use [`DatatypeBuilder::build_counter`](crate::DatatypeBuilder::build_counter)
/// to obtain a handle and [`Datatype`](crate::Datatype) for lifecycle,
/// synchronization, and handlers. Reads are local and available in every
/// lifecycle state, including on read-only handles. See the
/// [Counter guide](https://github.com/qortoo/qortoo-rs/blob/main/docs/counter.md).
///
/// # Examples
///
/// ```
/// use qortoo::Client;
///
/// let client = Client::builder("doc-example", "counter")
///     .build_and_open()
///     .unwrap();
/// let counter = client.create_datatype("balance").build_counter().unwrap();
///
/// assert_eq!(counter.get_value(), 0);
/// assert_eq!(counter.increase_by(5).unwrap(), 5);
/// assert_eq!(counter.increase_by(-2).unwrap(), 3);
/// assert_eq!(counter.increase().unwrap(), 4);
/// ```
#[derive(Clone)]
pub struct Counter {
    datatype: Arc<TransactionalDatatype>,
    tx_ctx: Arc<TransactionContext>,
}

impl Counter {
    pub(crate) fn new(datatype: Arc<TransactionalDatatype>) -> Self {
        Counter {
            datatype,
            tx_ctx: Default::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(state: crate::DatatypeState) -> Self {
        Self::new(
            TransactionalDatatype::new_arc(
                crate::datatypes::common::new_attribute!(crate::DataType::Counter),
                state,
                Default::default(),
            )
            .unwrap(),
        )
    }

    datatype_instrument! {
    /// Adds `delta` using wrapping addition and returns the new value.
    ///
    /// Use a negative delta to decrease the value. Adding `1` to [`i64::MAX`]
    /// yields [`i64::MIN`].
    ///
    /// # Errors
    ///
    /// Returns an error if the write is rejected or cannot commit locally.
    /// On error, the counter retains its previous value.
    pub fn increase_by(&self, delta: i64) -> Result<i64, DatatypeError> {
        let op = Operation::new_counter_increase(delta);

        let ret = self
            .datatype
            .execute_local_operation_as_tx(self.tx_ctx.clone(), op)?;
        trace!("increased by {delta} -> {ret:?}");
        match ret {
            ReturnType::Counter(cv) => Ok(cv),
            _ => Err(InternalReason::ExecuteOperation(msg::UNEXPECTED_RETURN_TYPE.into()).into_error())
        }
    }}

    /// Adds `1` using wrapping addition and returns the new value.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`increase_by(1)`](Self::increase_by).
    pub fn increase(&self) -> Result<i64, DatatypeError> {
        self.increase_by(1)
    }

    /// Returns the current local counter value.
    pub fn get_value(&self) -> i64 {
        self.get_core()
            .read_crdt()
            .as_counter()
            .expect("counter datatype must contain a counter crdt")
            .value()
    }

    datatype_instrument! {
    /// Executes a batch of writes as one local transaction.
    ///
    /// Use the callback handle or its clones for writes and finish that work
    /// before returning. Reads may observe uncommitted writes. `tag` labels the
    /// transaction. On success, the writes have committed locally. See
    /// [transaction guarantees](https://github.com/qortoo/qortoo-rs/blob/main/docs/transaction-and-rollback.md#rules-and-guarantees).
    ///
    /// # Errors
    ///
    /// Returns an error if writes are disallowed or the batch cannot commit
    /// locally. A callback error becomes [`DatatypeError::TransactionFailed`].
    /// Callback and commit failures roll back the batch. On the callback thread,
    /// starting another transaction on the same datatype or writing through a
    /// captured original handle returns [`DatatypeError::Disallowed`].
    ///
    /// # Examples
    ///
    /// ```
    /// use qortoo::{Client, DatatypeError};
    ///
    /// let client = Client::builder("doc-example", "counter-transaction")
    ///     .build_and_open()
    ///     .unwrap();
    /// let counter = client.create_datatype("balance").build_counter().unwrap();
    ///
    /// counter.transaction("adjust balance", |balance| {
    ///     balance.increase_by(10)?;
    ///     balance.increase_by(-2)?;
    ///     Ok(())
    /// }).unwrap();
    /// assert_eq!(counter.get_value(), 8);
    ///
    /// let result = counter.transaction("cancel adjustment", |balance| {
    ///     balance.increase_by(100)?;
    ///     Err("adjustment canceled".into())
    /// });
    /// assert!(matches!(result, Err(DatatypeError::TransactionFailed(_))));
    /// assert_eq!(counter.get_value(), 8);
    /// ```
    pub fn transaction<T>(
        &self,
        tag: impl IntoString,
        tx_func: T,
    ) -> Result<(), DatatypeError>
    where
        T: FnOnce(Self) -> Result<(), BoxedError> + Send + Sync + 'static,
    {
        self.datatype.check_writable()?;
        let this_tx_ctx = Arc::new(TransactionContext::new(tag));
        let this_tx_ctx_clone = this_tx_ctx.clone();
        let do_tx_func = move || {
            let mut counter_clone = self.clone();
            counter_clone.tx_ctx = this_tx_ctx_clone.clone();
            match tx_func(counter_clone) {
                Ok(_) => Ok(()),
                Err(e) => Err(DatatypeError::TransactionFailed(e.to_string())),
            }
        };
        self.datatype.do_transaction(this_tx_ctx, do_tx_func)
    }}
}

impl DatatypeBlanket for Counter {
    fn get_core(&self) -> &TransactionalDatatype {
        self.datatype.as_ref()
    }
}

#[cfg(test)]
mod tests_counter {
    use std::{sync::Arc, time::Duration};

    use parking_lot::Mutex;
    use tracing::{Span, info_span, instrument};
    use tracing_opentelemetry::OpenTelemetrySpanExt;

    use crate::{
        Client, DataType, DatatypeError, DatatypeHandler, DatatypeState,
        datatypes::{counter::Counter, datatype::Datatype, option::DatatypeOption},
        utils::test_utils::{get_test_collection_name, get_test_func_name, local_connectivity},
    };

    #[rstest::rstest]
    #[case(false)]
    #[case(true)]
    #[instrument]
    fn can_notify_on_error_when_enqueue_fails(#[case] explicit: bool) {
        let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
            .build_and_open()
            .unwrap();
        let counter = client
            .create_datatype(get_test_func_name!())
            .build_counter()
            .unwrap();
        counter.increase_by(3).unwrap();

        let received = Arc::new(Mutex::new(Vec::new()));
        let received_in_handler = received.clone();
        counter.set_handler(
            1,
            DatatypeHandler::new().set_on_error(move |_ds, err| {
                received_in_handler.lock().push(err);
            }),
        );

        let reject_enqueue = |c: &Counter| {
            // Bypass the clamp in DatatypeOption::new to inject a capacity rejection.
            c.datatype.core.mutable.write().push_buffer.option = Arc::new(DatatypeOption {
                max_mem_size_of_push_buffer: 0,
            });
        };
        let result = if explicit {
            counter.transaction("oversize", move |c| {
                c.increase_by(100).unwrap();
                reject_enqueue(&c);
                Ok(())
            })
        } else {
            reject_enqueue(&counter);
            counter.increase_by(100).map(|_| ())
        };
        assert_eq!(result, Err(DatatypeError::PushBufferExceededMaxMemSize));

        // The failed transaction was rolled back and the datatype stays alive.
        assert_eq!(counter.get_value(), 3);
        assert_ne!(counter.get_state(), DatatypeState::Disabled);

        awaitility::at_most(Duration::from_secs(1))
            .poll_interval(Duration::from_millis(1))
            .until(|| !received.lock().is_empty());
        assert_eq!(
            *received.lock(),
            vec![DatatypeError::PushBufferExceededMaxMemSize]
        );
        counter.datatype.core.mutable.write().push_buffer.option = Default::default();
        assert_eq!(counter.increase_by(1).unwrap(), 4);
    }

    #[test]
    fn can_assert_send_and_sync_traits() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Counter>();
    }

    #[test]
    fn can_continue_writing_after_sync_reclaims_a_small_buffer() {
        let connectivity = local_connectivity();
        connectivity.set_realtime(false);
        let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
            .with_connectivity(connectivity)
            .build_and_open()
            .unwrap();
        let counter = client
            .create_datatype(get_test_func_name!())
            .build_counter()
            .unwrap();
        counter.sync().unwrap();
        counter.increase_by(1).unwrap();
        let capacity = {
            let mut mutable = counter.datatype.core.mutable.write();
            let capacity = mutable.push_buffer.mem_size;
            mutable.push_buffer.option = Arc::new(DatatypeOption {
                max_mem_size_of_push_buffer: capacity,
            });
            capacity
        };
        assert_eq!(
            counter.increase_by(100),
            Err(DatatypeError::PushBufferExceededMaxMemSize)
        );
        assert_eq!(counter.get_value(), 1);
        for expected in 1..=20 {
            counter.sync().unwrap();
            {
                let mutable = counter.datatype.core.mutable.read();
                assert_eq!(mutable.push_buffer.mem_size, 0);
                assert_eq!(mutable.push_buffer.iter().count(), 0);
                assert_eq!(mutable.push_buffer.first_cseq, 0);
                assert_eq!(mutable.push_buffer.last_cseq, expected);
            }
            assert_eq!(counter.get_value(), expected as i64);
            assert_eq!(counter.get_client_version(), expected);
            assert_eq!(counter.get_synced_client_version(), expected);
            assert_eq!(counter.get_server_version(), expected);
            counter.sync().unwrap();
            assert_eq!(counter.get_server_version(), expected);
            if expected < 20 {
                assert_eq!(counter.increase_by(1).unwrap(), (expected + 1) as i64);
                assert_eq!(
                    counter.datatype.core.mutable.read().push_buffer.mem_size,
                    capacity
                );
            }
        }
    }

    #[test]
    #[instrument]
    fn can_call_public_blanket_trait_methods() {
        let counter = Counter::new_for_test(DatatypeState::Subscribed);
        assert_eq!(counter.get_type(), DataType::Counter);
        assert_eq!(counter.get_key(), get_test_func_name!());
        assert_eq!(counter.get_state(), DatatypeState::Subscribed);
    }

    #[test]
    #[instrument]
    fn can_use_counter_operations() {
        let counter = Counter::new_for_test(DatatypeState::Creating);
        assert_eq!(1, counter.increase().unwrap());
        assert_eq!(11, counter.increase_by(10).unwrap());
        assert_eq!(11, counter.get_value());
    }

    #[test]
    #[instrument]
    fn can_use_transaction() {
        let counter = Counter::new_for_test(Default::default());
        let result1 = counter.transaction("success", |c| {
            c.increase_by(1).unwrap();
            c.increase_by(2).unwrap();
            Ok(())
        });
        assert!(result1.is_ok());
        assert_eq!(3, counter.get_value());

        let result2 = counter.transaction("failure", |c| {
            c.increase_by(11).unwrap();
            c.increase_by(22).unwrap();
            Err("failed".into())
        });
        assert!(result2.is_err());
        assert_eq!(3, counter.get_value());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 10)]
    #[instrument]
    async fn can_run_transactions_concurrently() {
        let counter = Counter::new_for_test(DatatypeState::Creating);
        let mut join_handles = vec![];
        let parent_span = Span::current();

        for i in 0..5 {
            let counter = counter.clone();
            let parent_span = parent_span.clone();
            join_handles.push(tokio::spawn(async move {
                let thread_span = info_span!("run_transaction", i = i);
                // Only set parent if the span is enabled to avoid SpanDisabled error
                if !parent_span.is_disabled() {
                    let _ = thread_span.set_parent(parent_span.context());
                }
                let _g1 = thread_span.enter();
                let tag = format!("tag:{i}");
                counter.transaction(tag, move |c| {
                    c.increase_by(i).unwrap();
                    Ok(())
                })
            }));
        }

        for jh in join_handles {
            let _ = jh.await.unwrap();
        }
        assert_eq!(1 + 2 + 3 + 4, counter.get_value());
    }
}
