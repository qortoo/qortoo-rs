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
#[path = "tests/counter.rs"]
mod tests;
