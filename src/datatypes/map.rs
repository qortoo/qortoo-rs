use std::sync::Arc;

use crate::{
    BoxedError, DatatypeError, IntoQValue, IntoString, QValue,
    datatypes::{
        common::{ReturnType, datatype_instrument},
        crdts::MapCrdt,
        datatype::DatatypeBlanket,
        transactional::{TransactionContext, TransactionalDatatype},
    },
    errors::{datatypes::InternalReason, messages::datatype as msg},
    operations::Operation,
};

/// A conflict-free datatype that stores JSON values by key.
///
/// A new map is empty. Writes to the same key converge to the change with the
/// greatest logical timestamp. Keys accept any UTF-8 string, including the empty
/// string. A stored JSON `null` counts as a present entry.
///
/// Use [`DatatypeBuilder::build_map`](crate::DatatypeBuilder::build_map) to obtain
/// a handle and [`Datatype`](crate::Datatype) for lifecycle, synchronization, and
/// handlers. Reads are local and available in every lifecycle state, including
/// on read-only handles. See the [Map guide](https://github.com/qortoo/qortoo-rs/blob/main/docs/map.md).
///
/// # Examples
///
/// ```
/// use qortoo::{Client, QJson, QValue};
/// use serde_json::Value;
///
/// let client = Client::builder("doc-example", "map")
///     .build_and_open()
///     .unwrap();
/// let map = client.create_datatype("settings").build_map().unwrap();
///
/// assert_eq!(map.get("theme"), None);
/// assert_eq!(map.put("theme", Value::Null).unwrap(), None);
/// assert_eq!(map.get("theme").unwrap().to_value().unwrap(), Value::Null);
///
/// let json = br#" "dark" "#;
/// let previous: Option<QValue> = map.put("theme", QJson(json)).unwrap();
/// assert_eq!(previous.as_deref(), Some(b"null".as_slice()));
/// let removed = map.remove("theme").unwrap().unwrap();
/// assert_eq!(removed.as_bytes(), json);
/// assert!(map.is_empty());
/// map.put("theme", removed).unwrap();
/// assert_eq!(map.get("theme").unwrap().deserialize::<String>().unwrap(), "dark");
/// ```
#[derive(Clone)]
pub struct Map {
    datatype: Arc<TransactionalDatatype>,
    tx_ctx: Arc<TransactionContext>,
}

impl Map {
    pub(crate) fn new(datatype: Arc<TransactionalDatatype>) -> Self {
        Self {
            datatype,
            tx_ctx: Default::default(),
        }
    }

    datatype_instrument! {
    /// Stores a serializable value, [`QJson`](crate::QJson) input or existing [`QValue`].
    /// Passing a `QValue` shares its original bytes without re-encoding them.
    ///
    /// Returns the previous JSON without decoding it, or `None` for a missing key.
    /// Use [`QValue::to_value`] or [`QValue::deserialize`] to decode it.
    ///
    /// # Errors
    ///
    /// Returns [`DatatypeError::ValueConversion`] for invalid input before mutation.
    /// Also fails if the write is rejected or cannot commit locally.
    pub fn put(
        &self,
        key: &str,
        value: impl IntoQValue,
    ) -> Result<Option<QValue>, DatatypeError> {
        let encoded = value.into_q_value()?;
        self.write(Operation::new_map_put(key.into(), encoded))
    }}

    /// Shares the current JSON at `key`, or returns `None` for a missing key.
    ///
    /// A stored JSON `null` returns `Some` with its original bytes. Use
    /// [`QValue::deserialize`] to decode a present value.
    pub fn get(&self, key: &str) -> Option<QValue> {
        self.read_map(|crdt| crdt.shared_value(key))
    }

    datatype_instrument! {
    /// Removes a key and returns its previous JSON without decoding it.
    ///
    /// Returns `None` for an absent key. Once write access is checked, removing
    /// an absent key records no operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the write is rejected or cannot commit locally.
    pub fn remove(&self, key: &str) -> Result<Option<QValue>, DatatypeError> {
        self.write(Operation::new_map_remove(key.into()))
    }}

    fn write(&self, operation: Operation) -> Result<Option<QValue>, DatatypeError> {
        match self
            .datatype
            .execute_local_operation_as_tx(self.tx_ctx.clone(), operation)?
        {
            ReturnType::Map(previous) => Ok(previous),
            _ => Err(
                InternalReason::ExecuteOperation(msg::UNEXPECTED_RETURN_TYPE.into()).into_error(),
            ),
        }
    }

    /// Returns the number of keys with a value, including JSON `null` values.
    pub fn len(&self) -> usize {
        self.read_map(MapCrdt::len)
    }

    /// Returns `true` when no keys have a value.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns whether the key is present, including when its value is JSON `null`.
    pub fn contains_key(&self, key: &str) -> bool {
        self.read_map(|crdt| crdt.contains_key(key))
    }

    fn read_map<R>(&self, read: impl FnOnce(&MapCrdt) -> R) -> R {
        let crdt = self.get_core().read_crdt();
        read(crdt.as_map().expect("map datatype must contain a map crdt"))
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
    /// let client = Client::builder("doc-example", "map-transaction")
    ///     .build_and_open()
    ///     .unwrap();
    /// let map = client.create_datatype("settings").build_map().unwrap();
    ///
    /// let result = map.transaction("update settings", |settings| {
    ///     settings.put("theme", "dark")?;
    ///     settings.put("alerts", qortoo::QJson(b"true false"))?;
    ///     Ok(())
    /// });
    /// assert!(matches!(result, Err(DatatypeError::TransactionFailed(_))));
    /// assert!(map.is_empty());
    /// ```
    pub fn transaction<T>(&self, tag: impl IntoString, tx_func: T) -> Result<(), DatatypeError>
    where
        T: FnOnce(Self) -> Result<(), BoxedError> + Send + Sync + 'static,
    {
        self.datatype.check_writable()?;
        let tx_ctx = Arc::new(TransactionContext::new(tag));
        let map = Self {
            datatype: self.datatype.clone(),
            tx_ctx: tx_ctx.clone(),
        };
        self.datatype.do_transaction(tx_ctx, move || {
            tx_func(map).map_err(|error| DatatypeError::TransactionFailed(error.to_string()))
        })
    }}
}

impl DatatypeBlanket for Map {
    fn get_core(&self) -> &TransactionalDatatype {
        self.datatype.as_ref()
    }
}
