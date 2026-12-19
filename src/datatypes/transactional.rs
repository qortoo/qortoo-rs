#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    collections::BTreeMap,
    sync::Arc,
    thread::{self, ThreadId},
};

use parking_lot::{MappedRwLockReadGuard, MutexGuard, RwLock, RwLockReadGuard};
use serde_json::Value;
use tracing::{Span, info_span, instrument};

use crate::{
    DataType, DatatypeHandler, DatatypeState, IntoString,
    datatypes::{
        Crdt,
        common::{Attribute, ReturnType, internal_datatype_instrument},
        core::DatatypeCore,
        datatype::Datatype,
        event_loop::EventLoop,
        mutable::MutableDatatype,
        wired::WiredDatatype,
    },
    errors::{
        connectivity::ConnectivityError,
        datatypes::{DatatypeError, RecoveryAction},
        messages::datatype as msg,
        with_err_out,
    },
    observability::trace::add_span_event,
    operations::Operation,
    utils::json::decode_json_value,
};

#[derive(Debug, Default)]
pub struct TransactionContext {
    tag: Option<String>,
}

impl TransactionContext {
    pub fn new(tag: impl IntoString) -> Self {
        Self {
            tag: Some(tag.into()),
        }
    }

    pub fn has_tag(&self) -> bool {
        self.tag.is_some()
    }
}

impl PartialEq for TransactionContext {
    fn eq(&self, other: &Self) -> bool {
        let s_ptr: *const Self = self;
        let o_ptr: *const Self = other;
        s_ptr == o_ptr
    }
}

#[cfg(test)]
mod tests_transaction_context {
    use std::sync::Arc;

    use super::*;
    #[test]
    fn can_compare_transaction_contexts() {
        let ctx1 = TransactionContext::default();
        let ctx2 = TransactionContext::default();
        assert_eq!(ctx1, ctx1);
        assert_ne!(ctx1, ctx2);

        let ctx3 = Arc::new(TransactionContext::default());
        let ctx4 = ctx3.clone();
        assert_eq!(ctx3, ctx4);
        assert_ne!(ctx1, *ctx3);
    }
}

#[derive(derive_more::Display)]
enum TransactionAdmission<'a> {
    #[display("Started")]
    Started(TransactionGuard<'a>),
    #[display("JoinedExisting")]
    JoinedExisting,
}

/// Owns one local transaction and the mutex guard that admits it.
/// Joined operations and waiting callers never own this transaction's cleanup.
struct TransactionGuard<'a> {
    datatype: &'a TransactionalDatatype,
    context: Arc<TransactionContext>,
    mutex_guard: Option<MutexGuard<'a, ()>>,
    finished: bool,
}

impl TransactionGuard<'_> {
    fn commit(&mut self) -> Result<(), DatatypeError> {
        let result = self
            .datatype
            .end_transaction(self.context.tag.clone(), true);
        self.finished = true;
        result
    }
}

impl Drop for TransactionGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self
                .datatype
                .end_transaction(self.context.tag.clone(), false);
        }
        // Cleanup clears the context before fair handoff. If cleanup unwinds,
        // the remaining MutexGuard field still releases the mutex.
        if let Some(guard) = self.mutex_guard.take() {
            MutexGuard::unlock_fair(guard);
        }
    }
}

/// Associates the active context with the thread executing its local transaction.
struct ActiveTransactionContext {
    context: Arc<TransactionContext>,
    owner_thread: ThreadId,
}

pub struct TransactionalDatatype {
    pub(crate) core: Arc<DatatypeCore>,
    active_tx_ctx: RwLock<Option<ActiveTransactionContext>>,
    #[cfg(test)]
    tx_waiters: AtomicUsize,
    event_loop: Arc<EventLoop>,
}

impl Datatype for TransactionalDatatype {
    fn get_key(&self) -> &str {
        self.core.attr.key.as_ref()
    }

    fn get_type(&self) -> DataType {
        self.core.attr.r#type
    }

    fn get_state(&self) -> DatatypeState {
        self.core.mutable.read().get_state()
    }

    internal_datatype_instrument! {
    "to_json",
    fn to_json(&self) -> Result<Value, DatatypeError> {
        let crdt = self.read_crdt();
        match &*crdt {
            Crdt::Counter(counter) => Ok(Value::from(counter.value())),
            Crdt::Variable(variable) => {
                let value = variable.shared_value();
                drop(crdt);
                decode_json_value(&value)
            }
            Crdt::List(list) => {
                let values = list.shared_live_values();
                drop(crdt);
                values.iter().map(|value| decode_json_value(value)).collect::<Result<Vec<_>,_>>().map(Value::Array)
            }
            Crdt::Map(map) => {
                let entries = map.shared_live_entries();
                drop(crdt);
                let mut object = serde_json::Map::new();
                for (key, value) in entries {
                    object.insert(key.to_string(), decode_json_value(&value)?);
                }
                Ok(Value::Object(object))
            }
        }
    }}

    fn get_state_bytes(&self) -> u64 {
        self.read_crdt().logical_state_bytes()
    }

    fn get_server_version(&self) -> u64 {
        self.core.mutable.read().checkpoint.sseq
    }

    fn get_client_version(&self) -> u64 {
        self.core.mutable.read().op_id.cseq
    }

    fn get_synced_client_version(&self) -> u64 {
        self.core.mutable.read().checkpoint.cseq
    }

    fn sync(&self) -> Result<(), DatatypeError> {
        self.check_sync_allowed()?;
        self.event_loop.send_push_transaction_with_guarantee()
    }

    fn unsubscribe(&self) -> Result<(), DatatypeError> {
        let (result, mut effects) = self.core.prepare_state_effects(|mutable| {
            self.check_subscribed_state(mutable.get_state(), msg::UNSUBSCRIBE_OPERATION)?;
            mutable.set_state(DatatypeState::Unsubscribing);
            Ok::<(), DatatypeError>(())
        });
        result?;
        effects.dispatch();
        self.event_loop.send_push_transaction_with_best_effort();
        Ok(())
    }

    fn destroy(&self) -> Result<(), DatatypeError> {
        self.check_not_transaction_owner(msg::DESTROY_ON_TRANSACTION_OWNER)?;
        if self.core.attr.is_readonly {
            return Err(DatatypeError::ReadonlyViolation);
        }
        let _transaction = self.core.tx_mutex.lock();
        let (result, mut effects) = self.core.prepare_state_effects(|mutable| {
            if mutable.get_state() == DatatypeState::Destroying {
                return Ok(());
            }
            self.check_subscribed_state(mutable.get_state(), msg::DESTROY_OPERATION)?;
            mutable.set_state(DatatypeState::Destroying);
            Ok(())
        });
        result?;
        effects.dispatch();
        self.event_loop.send_push_transaction_with_best_effort();
        Ok(())
    }

    fn set_handler(&self, id: usize, handler: DatatypeHandler) {
        let replaced = self.core.mutable.write().set_handler(id, handler);
        drop(replaced);
    }

    fn unset_handler(&self, id: usize) -> bool {
        let removed = self.core.mutable.write().unset_handler(id);
        removed.is_some()
    }

    #[cfg(test)]
    fn get_attr(&self) -> std::sync::Arc<Attribute> {
        self.core.attr.clone()
    }
}

impl TransactionalDatatype {
    pub fn new_arc(
        attr: Arc<Attribute>,
        state: DatatypeState,
        handlers: BTreeMap<usize, DatatypeHandler>,
    ) -> Result<Arc<Self>, ConnectivityError> {
        let core = DatatypeCore::new_arc(attr.clone(), state, handlers);
        let wired = Arc::new(WiredDatatype::new(core.clone()));
        let event_loop = EventLoop::new_registered(&wired)?;

        let arc_td = Arc::new(Self {
            core,
            event_loop: event_loop.clone(),
            active_tx_ctx: Default::default(),
            #[cfg(test)]
            tx_waiters: Default::default(),
        });

        attr.set_transactional(Arc::downgrade(&arc_td));
        Span::current().in_scope(|| event_loop.run(wired));
        Ok(arc_td)
    }

    /// Borrows the CRDT under the datatype read lock.
    pub(crate) fn read_crdt(&self) -> MappedRwLockReadGuard<'_, Crdt> {
        RwLockReadGuard::map(self.core.mutable.read(), |mutable| &mutable.crdt)
    }

    /// Checks whether this datatype is writable based on its readonly flag and state.
    ///
    /// Returns an error if:
    /// - The datatype is marked as readonly
    /// - The datatype state does not allow writes
    pub fn check_writable(&self) -> Result<(), DatatypeError> {
        use crate::errors::with_err_out;

        let state = self.get_state();
        if !state.is_read_writable() {
            return Err(with_err_out!(DatatypeError::NotWritable(
                msg::not_writable(&self.core.attr.key, state)
            )));
        }

        if self.core.attr.is_readonly {
            return Err(with_err_out!(DatatypeError::ReadonlyViolation));
        }

        Ok(())
    }

    fn check_sync_allowed(&self) -> Result<(), DatatypeError> {
        if self.core.mutable.read().get_state() == DatatypeState::Disabled {
            return Err(DatatypeError::NotWritable(msg::SYNC_DISABLED.to_owned()));
        }
        self.check_not_transaction_owner(msg::SYNC_ON_TRANSACTION_OWNER)
    }

    // A thread holding the transaction gate cannot wait for sync or deletion.
    fn check_not_transaction_owner(&self, message: &str) -> Result<(), DatatypeError> {
        if self
            .active_tx_ctx
            .read()
            .as_ref()
            .is_some_and(|active| active.owner_thread == thread::current().id())
        {
            return Err(DatatypeError::Disallowed(message.into()));
        }
        Ok(())
    }

    fn check_subscribed_state(&self, state: DatatypeState, op: &str) -> Result<(), DatatypeError> {
        if state != DatatypeState::Subscribed {
            return Err(with_err_out!(DatatypeError::NotWritable(
                msg::operation_requires_subscription(op, state)
            )));
        }
        Ok(())
    }

    pub fn execute_local_operation_as_tx(
        &self,
        tx_ctx: Arc<TransactionContext>,
        op: Operation,
    ) -> Result<ReturnType, DatatypeError> {
        self.with_local_operation_as_tx(tx_ctx, |mutable| mutable.execute_local_operation(op))
    }

    pub(crate) fn with_local_operation_as_tx<R>(
        &self,
        tx_ctx: Arc<TransactionContext>,
        action: impl FnOnce(&mut MutableDatatype) -> Result<R, DatatypeError>,
    ) -> Result<R, DatatypeError> {
        self.check_writable()?;
        self.with_local_transaction(self.begin_transaction(tx_ctx)?, || {
            // The state may have changed while waiting for the transaction gate.
            self.check_writable()?;
            // Release the mutable write lock before the transaction guard performs cleanup.
            action(&mut self.core.mutable.write())
        })
    }

    /// Runs local work and explicitly commits an owned transaction before returning success.
    /// Joined work leaves commit and rollback to its enclosing transaction.
    fn with_local_transaction<R>(
        &self,
        admission: TransactionAdmission<'_>,
        action: impl FnOnce() -> Result<R, DatatypeError>,
    ) -> Result<R, DatatypeError> {
        match admission {
            TransactionAdmission::Started(mut guard) => {
                let result = action()?;
                guard.commit()?;
                Ok(result)
            }
            TransactionAdmission::JoinedExisting => action(),
        }
    }

    #[instrument(skip_all)]
    fn end_transaction(&self, tag: Option<String>, committed: bool) -> Result<(), DatatypeError> {
        let (result, mut effects) = self.core.prepare_state_effects(|mutable| {
            match mutable.end_transaction(tag, committed) {
                Ok(push) => Ok(push),
                Err(dewa) => {
                    // Commit recovery and its handler snapshot share the same mutable boundary.
                    debug_assert!(matches!(dewa.recovery, RecoveryAction::RollbackTransaction));
                    mutable.apply_action(dewa.recovery);
                    mutable.reserve_error_notification(dewa.error.clone());
                    Err(dewa.error)
                }
            }
        });
        self.active_tx_ctx.write().take();
        effects.dispatch();
        if matches!(result, Ok(true)) {
            self.event_loop.send_push_transaction_with_best_effort();
        }
        result.map(|_| ())
    }

    fn begin_transaction(
        &self,
        tx_ctx: Arc<TransactionContext>,
    ) -> Result<TransactionAdmission<'_>, DatatypeError> {
        // Only the callback context can join. Check ownership before waiting so
        // a captured standalone handle cannot wait for its own transaction to finish.
        {
            let active = self.active_tx_ctx.read();
            if let Some(active_context) = active.as_ref() {
                if tx_ctx.has_tag() && active_context.context == tx_ctx {
                    let tag = tx_ctx.tag.clone().unwrap_or("NONE".to_owned());
                    drop(active);
                    add_span_event!("JoinedLocalTransaction", "tag" => tag);
                    return Ok(TransactionAdmission::JoinedExisting);
                }
                if active_context.owner_thread == thread::current().id() {
                    return Err(DatatypeError::Disallowed(
                        msg::REENTRANT_TRANSACTION.to_owned(),
                    ));
                }
            }
        }

        // The current local transaction keeps this mutex until cleanup is complete.
        // A waiter that receives the guard becomes the next owner directly,
        // rather than releasing it and racing through begin_transaction again.
        #[cfg(test)]
        self.tx_waiters.fetch_add(1, Ordering::SeqCst);
        let mutex_guard = self.core.tx_mutex.lock();
        #[cfg(test)]
        self.tx_waiters.fetch_sub(1, Ordering::SeqCst);

        let current = if tx_ctx.has_tag() {
            tx_ctx
        } else {
            Arc::new(TransactionContext::default())
        };
        let tag = current.tag.clone().unwrap_or("NONE".to_owned());
        let mut active = self.active_tx_ctx.write();
        debug_assert!(active.is_none());
        *active = Some(ActiveTransactionContext {
            context: current.clone(),
            owner_thread: thread::current().id(),
        });
        drop(active);
        add_span_event!("StartedLocalTransaction", "tag" => tag);
        Ok(TransactionAdmission::Started(TransactionGuard {
            datatype: self,
            context: current,
            mutex_guard: Some(mutex_guard),
            finished: false,
        }))
    }

    pub fn do_transaction<F>(
        &self,
        tx_ctx: Arc<TransactionContext>,
        tx_func: F,
    ) -> Result<(), DatatypeError>
    where
        F: FnOnce() -> Result<(), DatatypeError>,
    {
        let admission = self.begin_transaction(tx_ctx)?;
        if matches!(admission, TransactionAdmission::JoinedExisting) {
            return Err(DatatypeError::Disallowed(
                msg::NESTED_TRANSACTION.to_owned(),
            ));
        }
        self.with_local_transaction(admission, || {
            let tx_func_span = info_span!("tx_func");
            tx_func_span.in_scope(tx_func)
        })
    }

    pub fn push_transaction(&self) {
        // TODO: implement pushing transactions to remote server
    }
}

impl Drop for TransactionalDatatype {
    internal_datatype_instrument! {
    "drop_transactional_datatype",
    fn drop(&mut self) {
        self.event_loop.send_stop();
    }}
}

#[cfg(test)]
mod tests_transactional {
    use std::{
        panic::{AssertUnwindSafe, catch_unwind},
        sync::{Arc, Barrier, atomic::Ordering, mpsc},
        thread,
        time::Duration,
    };

    use parking_lot::Mutex;
    use rstest::rstest;
    use tracing::{Span, info, info_span, instrument};
    use tracing_opentelemetry::OpenTelemetrySpanExt;

    use crate::{
        Client, DataType, Datatype, DatatypeError, DatatypeState, SnapshotLimits,
        clients::common::ClientCommon,
        datatypes::{
            common::{Attribute, ReturnType, new_attribute},
            option::DatatypeOption,
            transactional::{TransactionAdmission, TransactionContext, TransactionalDatatype},
        },
        operations::{Operation, transaction::Transaction},
        utils::{
            json::decode_json_value,
            test_utils::{
                get_test_collection_name, get_test_func_name, local_connectivity,
                snapshot_write_options,
            },
        },
    };

    // Tests inspecting unacknowledged batches must not race automatic synchronization.
    fn manual_counter_attribute() -> Arc<Attribute> {
        let connectivity = local_connectivity();
        connectivity.set_realtime(false);
        let common = ClientCommon::new_arc(
            get_test_collection_name!().into(),
            get_test_func_name!().into(),
            connectivity,
            Default::default(),
        );
        common
            .connectivity
            .open_client(&common.collection, &common.cuid)
            .unwrap();
        Arc::new(Attribute::new(
            get_test_func_name!().into(),
            DataType::Counter,
            common,
            Default::default(),
            false,
        ))
    }

    fn manual_map_attribute() -> Arc<Attribute> {
        let counter = manual_counter_attribute();
        Arc::new(Attribute::new(
            counter.key.clone(),
            DataType::Map,
            counter.client_common.clone(),
            Default::default(),
            false,
        ))
    }

    fn typed_map_write(
        datatype: &TransactionalDatatype,
        context: Arc<TransactionContext>,
        key: &str,
        value: Option<&[u8]>,
    ) -> Result<Option<serde_json::Value>, DatatypeError> {
        datatype.with_local_operation_as_tx(context, |mutable| {
            let previous = mutable
                .crdt
                .as_map()
                .unwrap()
                .shared_value(key)
                .map(|bytes| decode_json_value(&bytes))
                .transpose()?;
            let op = match value {
                Some(value) => Operation::new_map_put(key.into(), value.try_into().unwrap()),
                None => Operation::new_map_remove(key.into()),
            };
            mutable.execute_local_operation(op)?;
            Ok(previous)
        })
    }

    #[rstest]
    #[case(true, false)]
    #[case(false, false)]
    #[case(true, true)]
    #[case(false, true)]
    fn can_fail_typed_map_conversion_before_mutation(
        #[case] propagate: bool,
        #[case] remove: bool,
    ) {
        for raw in [
            b"1e400".to_vec(),
            format!("{}0{}", "[".repeat(130), "]".repeat(130)).into_bytes(),
        ] {
            let datatype = TransactionalDatatype::new_arc(
                manual_map_attribute(),
                DatatypeState::Subscribed,
                Default::default(),
            )
            .unwrap();
            datatype
                .execute_local_operation_as_tx(
                    Default::default(),
                    Operation::new_map_put("raw".into(), raw.as_slice().try_into().unwrap()),
                )
                .unwrap();
            let context = Arc::new(TransactionContext::new("conversion"));
            let result = datatype.do_transaction(context.clone(), || {
                datatype.execute_local_operation_as_tx(
                    context.clone(),
                    Operation::new_map_put(
                        "earlier".into(),
                        b"true".as_slice().try_into().unwrap(),
                    ),
                )?;
                let (id, snapshot) = {
                    let mutable = datatype.core.mutable.read();
                    (
                        mutable.op_id.clone(),
                        mutable
                            .crdt
                            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
                            .unwrap(),
                    )
                };
                let result = typed_map_write(
                    &datatype,
                    context.clone(),
                    "raw",
                    if remove { None } else { Some(b"null") },
                );
                assert!(matches!(result, Err(DatatypeError::ValueConversion(_))));
                {
                    let mutable = datatype.core.mutable.read();
                    assert_eq!(mutable.op_id, id);
                    assert_eq!(
                        mutable
                            .crdt
                            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
                            .unwrap(),
                        snapshot
                    );
                }
                if propagate {
                    result.map(|_| ())
                } else {
                    Ok(())
                }
            });
            assert_eq!(result.is_err(), propagate);
            let mutable = datatype.core.mutable.read();
            assert_eq!(
                mutable
                    .crdt
                    .as_map()
                    .unwrap()
                    .shared_value("raw")
                    .unwrap()
                    .as_ref(),
                raw
            );
            assert_eq!(
                mutable
                    .crdt
                    .as_map()
                    .unwrap()
                    .shared_value("earlier")
                    .is_none(),
                propagate
            );
            assert_eq!(mutable.op_id.cseq, if propagate { 1 } else { 2 });
            drop(mutable);
            let ReturnType::Map(Some(previous)) = datatype
                .execute_local_operation_as_tx(
                    Default::default(),
                    Operation::new_map_remove("raw".into()),
                )
                .unwrap()
            else {
                panic!("expected raw previous value")
            };
            assert_eq!(previous.as_ref(), raw);
        }
    }

    #[test]
    fn can_rollback_map_mutations_when_commit_is_rejected() {
        let datatype = TransactionalDatatype::new_arc(
            manual_map_attribute(),
            DatatypeState::Subscribed,
            Default::default(),
        )
        .unwrap();
        datatype
            .execute_local_operation_as_tx(
                Default::default(),
                Operation::new_map_put("key".into(), b"null".as_slice().try_into().unwrap()),
            )
            .unwrap();
        let (snapshot, id, buffer_size, option) = {
            let mut mutable = datatype.core.mutable.write();
            let baseline = (
                mutable
                    .crdt
                    .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
                    .unwrap(),
                mutable.op_id.clone(),
                mutable.push_buffer.mem_size,
                mutable.push_buffer.option.clone(),
            );
            mutable.push_buffer.option = Arc::new(DatatypeOption {
                max_mem_size_of_push_buffer: mutable.push_buffer.mem_size,
            });
            baseline
        };
        let context = Arc::new(TransactionContext::new("map rejected"));
        let result = datatype.do_transaction(context.clone(), || {
            datatype.execute_local_operation_as_tx(
                context.clone(),
                Operation::new_map_remove("key".into()),
            )?;
            datatype.execute_local_operation_as_tx(
                context.clone(),
                Operation::new_map_put("new".into(), b"1".as_slice().try_into().unwrap()),
            )?;
            datatype.execute_local_operation_as_tx(
                context.clone(),
                Operation::new_map_remove("new".into()),
            )?;
            Ok(())
        });
        assert_eq!(result, Err(DatatypeError::PushBufferExceededMaxMemSize));
        {
            let mut mutable = datatype.core.mutable.write();
            assert_eq!(
                mutable
                    .crdt
                    .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
                    .unwrap(),
                snapshot
            );
            assert_eq!(mutable.op_id, id);
            assert!(mutable.is_transaction_record_empty());
            assert_eq!(mutable.push_buffer.mem_size, buffer_size);
            assert_eq!(mutable.crdt.as_map().unwrap().len(), 1);
            mutable.push_buffer.option = option;
        }
        assert_eq!(
            typed_map_write(&datatype, Default::default(), "key", Some(b"false")).unwrap(),
            Some(serde_json::Value::Null)
        );
    }

    #[test]
    fn can_serialize_map_previous_values_with_their_writes() {
        let datatype = TransactionalDatatype::new_arc(
            manual_map_attribute(),
            DatatypeState::Subscribed,
            Default::default(),
        )
        .unwrap();
        let barrier = Arc::new(Barrier::new(8));
        let workers: Vec<_> = (0..8)
            .map(|value| {
                let datatype = datatype.clone();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    barrier.wait();
                    typed_map_write(
                        &datatype,
                        Default::default(),
                        "key",
                        Some(value.to_string().as_bytes()),
                    )
                    .unwrap()
                })
            })
            .collect();
        let mut observed: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap().map(|value| value.as_u64().unwrap()))
            .collect();
        let mutable = datatype.core.mutable.read();
        let current: serde_json::Value =
            decode_json_value(&mutable.crdt.as_map().unwrap().shared_value("key").unwrap())
                .unwrap();
        observed.push(Some(current.as_u64().unwrap()));
        observed.sort();
        assert_eq!(
            observed,
            std::iter::once(None)
                .chain((0..8).map(Some))
                .collect::<Vec<_>>()
        );
        assert_eq!(mutable.op_id.cseq, 8);
    }

    const WAIT_TIMEOUT: Duration = Duration::from_secs(5);

    #[test]
    fn can_reject_sync_on_the_local_transaction_owner_thread() {
        let attr = new_attribute!(DataType::Counter);
        let datatype =
            TransactionalDatatype::new_arc(attr, Default::default(), Default::default()).unwrap();
        let TransactionAdmission::Started(_transaction) = datatype
            .begin_transaction(Arc::new(TransactionContext::new("active")))
            .unwrap()
        else {
            panic!("a new context must start a local transaction");
        };

        assert!(matches!(
            datatype.sync(),
            Err(DatatypeError::Disallowed(message))
                if message == "sync is not allowed on the thread that owns the active local transaction"
        ));
    }

    #[test]
    fn can_reject_sync_from_both_handles_inside_a_transaction_callback() {
        let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
            .build_and_open()
            .unwrap();
        let counter = client.create_datatype("counter").build_counter().unwrap();
        let original = counter.clone();
        counter
            .transaction("owner", move |transaction_handle| {
                assert!(matches!(
                    transaction_handle.sync(),
                    Err(DatatypeError::Disallowed(_))
                ));
                assert!(matches!(original.sync(), Err(DatatypeError::Disallowed(_))));
                transaction_handle.increase()?;
                Ok(())
            })
            .unwrap();
        counter.sync().unwrap();
        assert_eq!(counter.get_value(), 1);
    }

    #[derive(Clone, Copy, Debug)]
    enum ReentrantCall {
        CallbackTransaction,
        OriginalTransaction,
        OriginalWrite,
    }

    #[rstest]
    #[case(ReentrantCall::CallbackTransaction, false)]
    #[case(ReentrantCall::OriginalTransaction, false)]
    #[case(ReentrantCall::OriginalWrite, false)]
    #[case(ReentrantCall::CallbackTransaction, true)]
    #[case(ReentrantCall::OriginalTransaction, true)]
    #[case(ReentrantCall::OriginalWrite, true)]
    fn can_reject_reentrant_calls_without_losing_transaction_ownership(
        #[case] call: ReentrantCall,
        #[case] propagate: bool,
    ) {
        let connectivity = local_connectivity();
        connectivity.set_realtime(false);
        let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
            .with_connectivity(connectivity)
            .build_and_open()
            .unwrap();
        let counter = client.create_datatype("counter").build_counter().unwrap();
        let original = counter.clone();
        let (finished_tx, finished_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let captured = original.clone();
            let result = original.transaction("outer", move |callback| {
                callback.increase()?;
                let error = match call {
                    ReentrantCall::CallbackTransaction => callback
                        .transaction("outer", |_| panic!("nested callback must not execute"))
                        .unwrap_err(),
                    ReentrantCall::OriginalTransaction => captured
                        .transaction("outer", |_| panic!("nested callback must not execute"))
                        .unwrap_err(),
                    ReentrantCall::OriginalWrite => captured.increase().unwrap_err(),
                };
                assert!(matches!(error, DatatypeError::Disallowed(_)));
                assert_eq!(callback.get_value(), 1);
                assert_eq!(captured.get_value(), 1);
                assert_eq!(captured.get_client_version(), 1);
                if propagate {
                    return Err(error.into());
                }
                callback.increase_by(2)?;
                Ok(())
            });
            finished_tx.send(result).unwrap();
        });
        let result = finished_rx.recv_timeout(WAIT_TIMEOUT).unwrap();
        worker.join().unwrap();
        if propagate {
            assert!(matches!(result, Err(DatatypeError::TransactionFailed(_))));
        } else {
            result.unwrap();
        }
        assert_eq!(counter.get_value(), if propagate { 0 } else { 3 });
        assert_eq!(counter.get_client_version(), u64::from(!propagate));
        counter.increase().unwrap();
        assert_eq!(counter.get_value(), if propagate { 1 } else { 4 });
        assert_eq!(counter.get_client_version(), if propagate { 1 } else { 2 });
    }

    #[test]
    fn can_reject_nested_entry_with_the_active_context() {
        let datatype = TransactionalDatatype::new_arc(
            manual_counter_attribute(),
            Default::default(),
            Default::default(),
        )
        .unwrap();
        let context = Arc::new(TransactionContext::new("outer"));
        datatype
            .do_transaction(context.clone(), || {
                assert!(matches!(
                    datatype.do_transaction(context.clone(), || panic!("must not execute")),
                    Err(DatatypeError::Disallowed(_))
                ));
                datatype.execute_local_operation_as_tx(
                    context.clone(),
                    Operation::new_counter_increase(1),
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(datatype.core.mutable.read().op_id.cseq, 1);
        assert!(datatype.active_tx_ctx.read().is_none());
    }

    #[test]
    fn can_read_uncommitted_values_and_join_callback_writes_from_another_thread() {
        let connectivity = local_connectivity();
        connectivity.set_realtime(false);
        let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
            .with_connectivity(connectivity)
            .build_and_open()
            .unwrap();
        let counter = client.create_datatype("counter").build_counter().unwrap();
        let reader = counter.clone();
        let result = counter.transaction("shared", move |callback| {
            callback.increase_by(10)?;
            let (finished_tx, finished_rx) = mpsc::channel();
            let worker = thread::spawn(move || {
                assert_eq!(reader.get_value(), 10);
                assert_eq!(reader.get_client_version(), 1);
                assert_eq!(callback.increase().unwrap(), 11);
                finished_tx.send(()).unwrap();
            });
            finished_rx.recv_timeout(WAIT_TIMEOUT).unwrap();
            worker.join().unwrap();
            Err("rollback joined writes".into())
        });
        assert!(matches!(result, Err(DatatypeError::TransactionFailed(_))));
        assert_eq!(counter.get_value(), 0);
        assert_eq!(counter.get_client_version(), 0);
        counter.increase().unwrap();
        assert_eq!(counter.get_value(), 1);
    }

    #[test]
    fn can_complete_sync_from_another_thread_after_local_rollback() {
        let connectivity = local_connectivity();
        connectivity.set_realtime(false);
        let collection = get_test_collection_name!();
        let client = Client::builder(collection.clone(), get_test_func_name!())
            .with_connectivity(connectivity.clone())
            .build_and_open()
            .unwrap();
        let counter = client.create_datatype("counter").build_counter().unwrap();
        counter.sync().unwrap();
        let (response_tx, response_rx) = crossbeam_channel::unbounded();
        connectivity
            .get_wired_interceptor(&format!("{collection}/counter"), &client.get_cuid())
            .unwrap()
            .set_after_pull(move |_| {
                response_tx.send(()).unwrap();
                Ok(())
            });
        let (finished_tx, finished_rx) = crossbeam_channel::unbounded();
        let callback_finished_rx = finished_rx.clone();
        let sync_counter = counter.clone();
        let result = counter.transaction("rollback", move |transaction_handle| {
            transaction_handle.increase_by(10)?;
            thread::spawn(move || {
                finished_tx.send(sync_counter.sync()).unwrap();
            });
            response_rx.recv_timeout(WAIT_TIMEOUT).unwrap();
            // The network exchange finished while this callback still owns the gate.
            assert!(callback_finished_rx.try_recv().is_err());
            Err("rollback".into())
        });
        assert!(matches!(result, Err(DatatypeError::TransactionFailed(_))));
        finished_rx.recv_timeout(WAIT_TIMEOUT).unwrap().unwrap();
        assert_eq!(counter.get_value(), 0);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn can_hold_standalone_transaction_until_commit_before_admitting_waiters(
        #[case] explicit_waiter: bool,
    ) {
        let attr = manual_counter_attribute();
        let datatype =
            TransactionalDatatype::new_arc(attr, Default::default(), Default::default()).unwrap();
        let context = Arc::new(TransactionContext::default());
        let TransactionAdmission::Started(mut owner) =
            datatype.begin_transaction(context.clone()).unwrap()
        else {
            panic!("a standalone write must own a new local transaction");
        };

        // Pause the standalone path after its local transaction begins. Its mutex guard and
        // active context must already exclude competing local transactions.
        assert!(datatype.core.tx_mutex.try_lock().is_none());
        assert!(datatype.active_tx_ctx.read().is_some());

        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let waiting_datatype = datatype.clone();
        let waiter = thread::spawn(move || {
            let context = Arc::new(if explicit_waiter {
                TransactionContext::new("waiting")
            } else {
                TransactionContext::default()
            });
            waiting_tx.send(()).unwrap();
            if explicit_waiter {
                waiting_datatype
                    .do_transaction(context.clone(), || {
                        waiting_datatype.execute_local_operation_as_tx(
                            context,
                            Operation::new_counter_increase(1),
                        )?;
                        Ok(())
                    })
                    .unwrap();
            } else {
                waiting_datatype
                    .execute_local_operation_as_tx(context, Operation::new_counter_increase(1))
                    .unwrap();
            }
            finished_tx.send(()).unwrap();
        });
        waiting_rx.recv_timeout(WAIT_TIMEOUT).unwrap();
        awaitility::at_most(WAIT_TIMEOUT).until(|| datatype.tx_waiters.load(Ordering::SeqCst) == 1);
        assert!(finished_rx.try_recv().is_err());

        datatype
            .core
            .mutable
            .write()
            .execute_local_operation(Operation::new_counter_increase(10))
            .unwrap();
        owner.commit().unwrap();
        drop(owner);

        finished_rx.recv_timeout(WAIT_TIMEOUT).unwrap();
        waiter.join().unwrap();
        let mutable = datatype.core.mutable.read();
        assert_eq!(mutable.crdt.as_counter().unwrap().value(), 11);
        assert_eq!(mutable.op_id.cseq, 2);
        let values: Vec<_> = mutable
            .push_buffer
            .iter()
            .map(|tx| tx.operations.len())
            .collect();
        assert_eq!(values, vec![1, 1]);
        assert!(datatype.active_tx_ctx.read().is_none());
    }

    #[derive(Clone, Copy, Debug)]
    enum TransactionOutcome {
        Commit,
        CallbackError,
        Panic,
        EnqueueError,
    }

    #[rstest]
    #[case(TransactionOutcome::Commit)]
    #[case(TransactionOutcome::CallbackError)]
    #[case(TransactionOutcome::Panic)]
    #[case(TransactionOutcome::EnqueueError)]
    fn can_serialize_concurrent_operations_in_one_transaction(#[case] outcome: TransactionOutcome) {
        const WORKERS: usize = 4;
        const OPERATIONS_PER_WORKER: usize = 16;
        const TOTAL_OPERATIONS: usize = WORKERS * OPERATIONS_PER_WORKER;
        let attr = manual_counter_attribute();
        let datatype =
            TransactionalDatatype::new_arc(attr, Default::default(), Default::default()).unwrap();
        let context = Arc::new(TransactionContext::new("shared"));
        let result = catch_unwind(AssertUnwindSafe(|| {
            datatype.do_transaction(context.clone(), || {
                let barrier = Arc::new(Barrier::new(WORKERS));
                let mut values = thread::scope(|scope| {
                    let workers: Vec<_> = (0..WORKERS)
                        .map(|_| {
                            let datatype = &datatype;
                            let context = context.clone();
                            let barrier = barrier.clone();
                            scope.spawn(move || {
                                barrier.wait();
                                (0..OPERATIONS_PER_WORKER)
                                    .map(|_| {
                                        let ReturnType::Counter(value) = datatype
                                            .execute_local_operation_as_tx(
                                                context.clone(),
                                                Operation::new_counter_increase(1),
                                            )
                                            .unwrap()
                                        else {
                                            panic!("expected a counter result");
                                        };
                                        value
                                    })
                                    .collect::<Vec<_>>()
                            })
                        })
                        .collect();
                    workers
                        .into_iter()
                        .flat_map(|worker| worker.join().unwrap())
                        .collect::<Vec<_>>()
                });
                values.sort_unstable();
                assert_eq!(values, (1..=TOTAL_OPERATIONS as i64).collect::<Vec<_>>());

                // An operation error leaves earlier operations and their counters intact.
                assert!(
                    datatype
                        .execute_local_operation_as_tx(
                            context.clone(),
                            Operation::new_snapshot(Vec::new().into_boxed_slice()),
                        )
                        .is_err()
                );
                assert!(matches!(
                    datatype.execute_local_operation_as_tx(
                        context.clone(),
                        Operation::new_counter_increase(1),
                    )?,
                    ReturnType::Counter(value) if value == (TOTAL_OPERATIONS + 1) as i64
                ));
                if matches!(outcome, TransactionOutcome::EnqueueError) {
                    let mut mutable = datatype.core.mutable.write();
                    let mut transaction = Transaction::new(&mutable.op_id.cuid, 1);
                    transaction.push_operation(Operation::new_counter_increase(1));
                    mutable.push_buffer.option = Arc::new(DatatypeOption {
                        max_mem_size_of_push_buffer: transaction.size(),
                    });
                }
                match outcome {
                    TransactionOutcome::Commit | TransactionOutcome::EnqueueError => Ok(()),
                    TransactionOutcome::CallbackError => {
                        Err(DatatypeError::TransactionFailed("abort".into()))
                    }
                    TransactionOutcome::Panic => panic!("abort concurrent transaction"),
                }
            })
        }));
        match outcome {
            TransactionOutcome::Panic => assert!(result.is_err()),
            TransactionOutcome::CallbackError | TransactionOutcome::EnqueueError => {
                assert!(result.unwrap().is_err());
            }
            TransactionOutcome::Commit => assert!(result.unwrap().is_ok()),
        }
        let committed = matches!(outcome, TransactionOutcome::Commit);
        {
            let mutable = datatype.core.mutable.read();
            let operation_count = if committed { TOTAL_OPERATIONS + 1 } else { 0 };
            assert_eq!(
                mutable.crdt.as_counter().unwrap().value(),
                operation_count as i64
            );
            assert_eq!(mutable.op_id.lamport, operation_count as u64);
            assert_eq!(mutable.op_id.cseq, u64::from(committed));
            let batches: Vec<_> = mutable.push_buffer.iter().collect();
            assert_eq!(batches.len(), usize::from(committed));
            if committed {
                assert_eq!(batches[0].operations.len(), operation_count);
                assert_eq!(batches[0].cseq, 1);
                assert_eq!(batches[0].tag.as_deref(), Some("shared"));
            }
        }
        assert!(datatype.active_tx_ctx.read().is_none());
        datatype
            .execute_local_operation_as_tx(Default::default(), Operation::new_counter_increase(1))
            .unwrap();
        let mutable = datatype.core.mutable.read();
        assert_eq!(mutable.op_id.cseq, if committed { 2 } else { 1 });
        assert_eq!(
            mutable.crdt.as_counter().unwrap().value(),
            if committed {
                (TOTAL_OPERATIONS + 2) as i64
            } else {
                1
            }
        );
    }

    #[rstest]
    #[case(TransactionOutcome::Commit)]
    #[case(TransactionOutcome::CallbackError)]
    #[case(TransactionOutcome::Panic)]
    #[case(TransactionOutcome::EnqueueError)]
    fn can_finish_transaction_cleanup_before_releasing_waiters(
        #[case] outcome: TransactionOutcome,
    ) {
        let attr = manual_counter_attribute();
        let datatype =
            TransactionalDatatype::new_arc(attr, Default::default(), Default::default()).unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (owner_done_tx, owner_done_rx) = mpsc::channel();
        let owner_datatype = datatype.clone();
        let owner = thread::spawn(move || {
            let context = Arc::new(TransactionContext::new("owner"));
            let result = catch_unwind(AssertUnwindSafe(|| {
                owner_datatype.do_transaction(context.clone(), || {
                    owner_datatype.execute_local_operation_as_tx(
                        context.clone(),
                        Operation::new_counter_increase(10),
                    )?;
                    // Each operation releases mutable; the enclosing transaction
                    // retains its transaction guard between operations.
                    assert_eq!(
                        owner_datatype
                            .active_tx_ctx
                            .read()
                            .as_ref()
                            .map(|active| &active.context),
                        Some(&context)
                    );
                    assert!(owner_datatype.core.tx_mutex.try_lock().is_none());
                    if matches!(outcome, TransactionOutcome::EnqueueError) {
                        // Reject this two-operation transaction while leaving
                        // enough capacity for the waiter's single operation.
                        owner_datatype.execute_local_operation_as_tx(
                            context,
                            Operation::new_counter_increase(10),
                        )?;
                        let mut mutable = owner_datatype.core.mutable.write();
                        let op_id = &mutable.op_id;
                        let mut tx = Transaction::new(&op_id.cuid, 1);
                        tx.push_operation(Operation::new_counter_increase(1));
                        mutable.push_buffer.option = Arc::new(DatatypeOption {
                            max_mem_size_of_push_buffer: tx.size(),
                        });
                    }
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(WAIT_TIMEOUT).unwrap();
                    match outcome {
                        TransactionOutcome::Commit | TransactionOutcome::EnqueueError => Ok(()),
                        TransactionOutcome::CallbackError => {
                            Err(DatatypeError::TransactionFailed("abort".into()))
                        }
                        TransactionOutcome::Panic => panic!("abort the transaction by unwinding"),
                    }
                })
            }));
            match outcome {
                TransactionOutcome::Panic => assert!(result.is_err()),
                TransactionOutcome::CallbackError | TransactionOutcome::EnqueueError => {
                    assert!(result.unwrap().is_err());
                }
                TransactionOutcome::Commit => assert!(result.unwrap().is_ok()),
            }
            owner_done_tx.send(()).unwrap();
        });
        entered_rx.recv_timeout(WAIT_TIMEOUT).unwrap();

        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let waiting_datatype = datatype.clone();
        let waiter = thread::spawn(move || {
            let context = Arc::new(TransactionContext::default());
            waiting_tx.send(()).unwrap();
            waiting_datatype
                .execute_local_operation_as_tx(context, Operation::new_counter_increase(1))
                .unwrap();
            finished_tx.send(()).unwrap();
        });
        waiting_rx.recv_timeout(WAIT_TIMEOUT).unwrap();
        awaitility::at_most(WAIT_TIMEOUT).until(|| datatype.tx_waiters.load(Ordering::SeqCst) == 1);
        assert!(finished_rx.try_recv().is_err());
        release_tx.send(()).unwrap();
        owner_done_rx.recv_timeout(WAIT_TIMEOUT).unwrap();
        finished_rx.recv_timeout(WAIT_TIMEOUT).unwrap();
        owner.join().unwrap();
        waiter.join().unwrap();

        let committed = matches!(outcome, TransactionOutcome::Commit);
        let mutable = datatype.core.mutable.read();
        assert_eq!(
            mutable.crdt.as_counter().unwrap().value(),
            if committed { 11 } else { 1 }
        );
        assert_eq!(mutable.op_id.cseq, if committed { 2 } else { 1 });
        assert_eq!(
            mutable.push_buffer.iter().count(),
            if committed { 2 } else { 1 }
        );
        assert!(datatype.active_tx_ctx.read().is_none());
    }

    #[test]
    fn can_release_standalone_locks_after_operation_failure() {
        let attr = new_attribute!(DataType::Counter);
        let datatype =
            TransactionalDatatype::new_arc(attr, Default::default(), Default::default()).unwrap();
        assert!(
            datatype
                .execute_local_operation_as_tx(
                    Default::default(),
                    Operation::new_snapshot(Vec::new().into_boxed_slice()),
                )
                .is_err()
        );
        assert!(datatype.active_tx_ctx.read().is_none());
        datatype
            .execute_local_operation_as_tx(Default::default(), Operation::new_counter_increase(1))
            .unwrap();
        assert_eq!(
            datatype
                .core
                .mutable
                .read()
                .crdt
                .as_counter()
                .unwrap()
                .value(),
            1
        );
    }

    #[rstest]
    #[case(false, false)]
    #[case(false, true)]
    #[case(true, false)]
    #[case(true, true)]
    fn can_return_commit_failure_and_resume_writes(
        #[case] explicit: bool,
        #[case] sequence_failure: bool,
    ) {
        let attr = manual_counter_attribute();
        let datatype =
            TransactionalDatatype::new_arc(attr, DatatypeState::Subscribed, Default::default())
                .unwrap();
        datatype
            .execute_local_operation_as_tx(Default::default(), Operation::new_counter_increase(3))
            .unwrap();
        let (buffer_size, option) = {
            let mut mutable = datatype.core.mutable.write();
            let baseline = (
                mutable.push_buffer.mem_size,
                mutable.push_buffer.option.clone(),
            );
            if sequence_failure {
                mutable.push_buffer.last_cseq = 42;
            } else {
                mutable.push_buffer.option = Arc::new(DatatypeOption {
                    max_mem_size_of_push_buffer: mutable.push_buffer.mem_size,
                });
            }
            baseline
        };
        let context = Arc::new(TransactionContext::new("rejected"));
        let operation = || {
            datatype
                .execute_local_operation_as_tx(context.clone(), Operation::new_counter_increase(5))
        };
        let result = if explicit {
            datatype.do_transaction(context.clone(), || {
                assert!(matches!(operation()?, ReturnType::Counter(8)));
                Ok(())
            })
        } else {
            operation().map(|_| ())
        };
        if sequence_failure {
            assert!(matches!(result, Err(DatatypeError::Internal(_))));
        } else {
            assert_eq!(result, Err(DatatypeError::PushBufferExceededMaxMemSize));
        }
        assert!(datatype.active_tx_ctx.read().is_none());
        {
            let mut mutable = datatype.core.mutable.write();
            assert_eq!(mutable.crdt.as_counter().unwrap().value(), 3);
            assert_eq!(mutable.op_id.cseq, 1);
            assert_eq!(mutable.op_id.lamport, 1);
            assert_eq!(mutable.get_state(), DatatypeState::Subscribed);
            assert!(mutable.is_transaction_record_empty());
            assert_eq!(mutable.push_buffer.mem_size, buffer_size);
            assert_eq!(mutable.push_buffer.iter().count(), 1);
            // Repair the injected rejection before checking subsequent progress.
            mutable.push_buffer.option = option;
            mutable.push_buffer.last_cseq = 1;
        }
        assert!(matches!(
            datatype
                .execute_local_operation_as_tx(
                    Default::default(),
                    Operation::new_counter_increase(2),
                )
                .unwrap(),
            ReturnType::Counter(5)
        ));
        let mutable = datatype.core.mutable.read();
        assert_eq!(mutable.op_id.cseq, 2);
        assert_eq!(mutable.op_id.lamport, 2);
        assert_eq!(mutable.push_buffer.iter().count(), 2);
    }

    #[rstest]
    #[case(true)]
    #[case(false)]
    fn can_resolve_transaction_after_operation_error(#[case] propagate: bool) {
        let attr = new_attribute!(DataType::Counter);
        let datatype =
            TransactionalDatatype::new_arc(attr, Default::default(), Default::default()).unwrap();
        let context = Arc::new(TransactionContext::new("operation_error"));
        let result = datatype.do_transaction(context.clone(), || {
            datatype.execute_local_operation_as_tx(
                context.clone(),
                Operation::new_counter_increase(3),
            )?;
            let failed = datatype.execute_local_operation_as_tx(
                context.clone(),
                Operation::new_snapshot(Vec::new().into_boxed_slice()),
            );
            if propagate {
                failed?;
            } else {
                assert!(failed.is_err());
            }
            Ok(())
        });
        assert_eq!(result.is_err(), propagate);
        let mutable = datatype.core.mutable.read();
        assert_eq!(
            mutable.crdt.as_counter().unwrap().value(),
            if propagate { 0 } else { 3 }
        );
        assert_eq!(mutable.op_id.cseq, u64::from(!propagate));
        assert!(mutable.is_transaction_record_empty());
        drop(mutable);
        assert!(datatype.active_tx_ctx.read().is_none());
        datatype
            .execute_local_operation_as_tx(Default::default(), Operation::new_counter_increase(1))
            .unwrap();
    }

    #[test]
    fn can_finish_empty_transaction_without_enqueue() {
        let attr = new_attribute!(DataType::Counter);
        let datatype =
            TransactionalDatatype::new_arc(attr, Default::default(), Default::default()).unwrap();
        datatype.core.mutable.write().push_buffer.option = Arc::new(DatatypeOption {
            max_mem_size_of_push_buffer: 0,
        });
        datatype
            .do_transaction(Arc::new(TransactionContext::new("empty")), || Ok(()))
            .unwrap();
        assert!(datatype.active_tx_ctx.read().is_none());
        let mut mutable = datatype.core.mutable.write();
        assert_eq!(mutable.op_id.cseq, 0);
        assert_eq!(mutable.op_id.lamport, 0);
        assert!(mutable.is_transaction_record_empty());
        assert_eq!(mutable.push_buffer.iter().count(), 0);
        mutable.push_buffer.option = Default::default();
        drop(mutable);
        datatype
            .execute_local_operation_as_tx(Default::default(), Operation::new_counter_increase(1))
            .unwrap();
    }

    #[test]
    #[instrument]
    fn can_rollback_on_enqueue_failure() {
        let attr = manual_counter_attribute();
        let tx_dt =
            TransactionalDatatype::new_arc(attr, Default::default(), Default::default()).unwrap();
        let tx_ctx = Arc::new(TransactionContext::new("non_sequential_cseq"));

        let tx_dt_in_tx = tx_dt.clone();
        let tx_ctx_in_tx = tx_ctx.clone();
        let result = tx_dt.do_transaction(tx_ctx, move || {
            tx_dt_in_tx.execute_local_operation_as_tx(
                tx_ctx_in_tx.clone(),
                Operation::new_counter_increase(5),
            )?;
            // Corrupt the buffer sequence so the commit-time enqueue fails with
            // InternalReason::NonSequentialCseq.
            tx_dt_in_tx.core.mutable.write().push_buffer.last_cseq = 42;
            Ok(())
        });
        assert!(matches!(result, Err(DatatypeError::Internal(_))));

        let mutable = tx_dt.core.mutable.read();
        let c = mutable.crdt.as_counter().expect("expected a counter crdt");
        assert_eq!(c.value(), 0);
        assert_eq!(mutable.op_id.cseq, 0);
        assert_ne!(mutable.get_state(), DatatypeState::Disabled);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 10)]
    #[instrument]
    async fn can_execute_the_same_tx_ctx_continuously_with_none_tx_ctx() {
        let client1 = Client::builder(get_test_collection_name!(), get_test_func_name!())
            .build_and_open()
            .unwrap();
        let counter = client1
            .create_datatype(get_test_func_name!())
            .build_counter()
            .unwrap();

        let counter_with_tx = counter.clone();
        let parent_span_no_tag = Span::current();
        let parent_span_tag = parent_span_no_tag.clone();
        let executions = Arc::new(Mutex::new(vec![]));
        let mut join_handles = vec![];

        for i in 0..5 {
            let parent_span_no_tag = parent_span_no_tag.clone();
            let counter_without_tx = counter.clone();
            let executions = executions.clone();
            join_handles.push(tokio::spawn(async move {
                let thread_span = info_span!("thread_with_no_tag", i = i);
                if !parent_span_no_tag.is_disabled() {
                    let _ = thread_span.set_parent(parent_span_no_tag.context());
                }
                let _g_thread_span = thread_span.enter();
                counter_without_tx.increase().unwrap();
                executions.lock().push(i + 1);
            }));
        }

        let executions_in_tx = executions.clone();
        join_handles.push(tokio::spawn(async move {
            let thread_span = info_span!("thread_with_tag");
            if !parent_span_tag.is_disabled() {
                let _ = thread_span.set_parent(parent_span_tag.context());
            }
            let _g_thread_span = thread_span.enter();
            counter_with_tx
                .transaction("with_tx", move |counter_in_tx| {
                    for i in 0..5 {
                        counter_in_tx.increase().unwrap();
                        executions_in_tx.lock().push(-(i + 1));
                    }
                    Ok(())
                })
                .unwrap();
        }));

        for jh in join_handles {
            jh.await.unwrap();
        }
        let executions = executions.lock();
        info!("{:?}", *executions);
        assert!(check_negatives_contiguous(&executions))
    }

    fn check_negatives_contiguous(nums: &Vec<i32>) -> bool {
        let mut in_negative_block = false;
        let mut finished_negative_block = false;

        for &n in nums {
            if n < 0 {
                if finished_negative_block {
                    return false;
                }
                in_negative_block = true;
            } else if in_negative_block {
                finished_negative_block = true;
                in_negative_block = false;
            }
        }
        true
    }
}
