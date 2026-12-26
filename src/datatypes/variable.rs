use std::sync::Arc;

use tracing::trace;

use crate::{
    DatatypeError, IntoQValue, IntoString, QValue,
    datatypes::{
        common::{ReturnType, datatype_instrument},
        datatype::DatatypeBlanket,
        transactional::{TransactionContext, TransactionalDatatype},
    },
    errors::{BoxedError, datatypes::InternalReason, messages::datatype as msg},
    operations::Operation,
};

/// A conflict-free datatype that stores one JSON value.
///
/// The value starts as JSON `null`. Writes converge to the value with the
/// greatest logical timestamp.
///
/// Use [`DatatypeBuilder::build_variable`](crate::DatatypeBuilder::build_variable)
/// to obtain a handle and [`Datatype`](crate::Datatype) for lifecycle,
/// synchronization, and handlers. Reads are local and available in every
/// lifecycle state, including on read-only handles. See the
/// [Variable guide](https://github.com/qortoo/qortoo-rs/blob/main/docs/variable.md).
///
/// # Examples
///
/// ```
/// use qortoo::{Client, QJson, QValue};
/// use serde_json::Value;
///
/// let client = Client::builder("doc-example", "variable")
///     .build_and_open()
///     .unwrap();
/// let variable = client.create_datatype("status").build_variable().unwrap();
///
/// assert_eq!(variable.get().deserialize::<Option<String>>().unwrap(), None);
/// assert_eq!(variable.set("ready").unwrap().to_value().unwrap(), Value::Null);
/// assert_eq!(variable.get().deserialize::<String>().unwrap(), "ready");
/// let previous: QValue = variable.set(QJson("true")).unwrap();
/// assert_eq!(previous.deserialize::<String>().unwrap(), "ready");
/// assert!(variable.get().deserialize::<bool>().unwrap());
/// variable.set(previous).unwrap();
/// assert_eq!(variable.get().deserialize::<String>().unwrap(), "ready");
/// ```
#[derive(Clone)]
pub struct Variable {
    datatype: Arc<TransactionalDatatype>,
    tx_ctx: Arc<TransactionContext>,
}

impl Variable {
    pub(crate) fn new(datatype: Arc<TransactionalDatatype>) -> Self {
        Variable {
            datatype,
            tx_ctx: Default::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(state: crate::DatatypeState) -> Self {
        Self::new(
            TransactionalDatatype::new_arc(
                crate::datatypes::common::new_attribute!(crate::DataType::Variable),
                state,
                Default::default(),
            )
            .unwrap(),
        )
    }

    datatype_instrument! {
    /// Stores a serializable value, [`QJson`](crate::QJson) input or existing [`QValue`].
    /// Passing a `QValue` shares its original bytes without re-encoding them.
    ///
    /// Returns the previous JSON without decoding it. The initial value is JSON
    /// `null`. Use [`QValue::deserialize`] or [`QValue::to_value`] to decode it.
    ///
    /// # Errors
    ///
    /// Returns [`DatatypeError::ValueConversion`] for invalid input before mutation.
    /// Also fails if the write is rejected or cannot commit locally.
    pub fn set(&self, value: impl IntoQValue) -> Result<QValue, DatatypeError> {
        let op = Operation::new_variable_set(value.into_q_value()?);
        let ret = self
            .datatype
            .execute_local_operation_as_tx(self.tx_ctx.clone(), op)?;
        trace!("set -> {ret:?}");
        match ret {
            ReturnType::Variable(previous) => Ok(previous),
            _ => Err(
                InternalReason::ExecuteOperation(msg::UNEXPECTED_RETURN_TYPE.into()).into_error(),
            ),
        }
    }}

    /// Shares the current JSON without copying or decoding it.
    ///
    /// The initial value is JSON `null`. Use [`QValue::as_bytes`] for the
    /// original bytes or [`QValue::deserialize`] to decode the value.
    pub fn get(&self) -> QValue {
        self.get_core()
            .read_crdt()
            .as_variable()
            .expect("variable datatype must contain a variable crdt")
            .shared_value()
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
    /// [`crate::QJson`] accepts JSON numbers such as `1e400` that
    /// [`serde_json::Value`] cannot represent. Returning the conversion error
    /// from the callback rolls back the write.
    ///
    /// ```
    /// use qortoo::{Client, DatatypeError};
    ///
    /// let client = Client::builder("doc-example", "variable-transaction")
    ///     .build_and_open()
    ///     .unwrap();
    /// let variable = client.create_datatype("measurement").build_variable().unwrap();
    /// variable.set(qortoo::QJson(b"1e400")).unwrap();
    ///
    /// let result = variable.transaction("replace measurement", |measurement| {
    ///     measurement.set(7)?.to_value()?;
    ///     Ok(())
    /// });
    /// assert!(matches!(result, Err(DatatypeError::TransactionFailed(_))));
    /// assert_eq!(&*variable.get(), b"1e400");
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
            let mut variable_clone = self.clone();
            variable_clone.tx_ctx = this_tx_ctx_clone.clone();
            match tx_func(variable_clone) {
                Ok(_) => Ok(()),
                Err(e) => Err(DatatypeError::TransactionFailed(e.to_string())),
            }
        };
        self.datatype.do_transaction(this_tx_ctx, do_tx_func)
    }}
}

impl DatatypeBlanket for Variable {
    fn get_core(&self) -> &TransactionalDatatype {
        self.datatype.as_ref()
    }
}

#[cfg(test)]
#[path = "tests/variable.rs"]
mod tests;
