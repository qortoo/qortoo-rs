use std::sync::Arc;

use crate::{
    BoxedError, DatatypeError, IntoQValue, IntoString, QValue,
    datatypes::{
        common::{ReturnType, datatype_instrument},
        crdts::{Crdt, ListCrdt},
        datatype::DatatypeBlanket,
        transactional::{TransactionContext, TransactionalDatatype},
    },
    errors::{datatypes::InternalReason, messages::datatype as msg},
    operations::Operation,
    types::element_id::ElementId,
};

/// An ordered sequence of JSON values, including JSON null.
///
/// Positions are zero-based and skip deleted elements. Each write resolves positions
/// against the current local sequence. Concurrent edits follow element identities
/// even when positions shift. Deletion wins over updates to the same element.
///
/// Use [`DatatypeBuilder::build_list`](crate::DatatypeBuilder::build_list) to create
/// a handle. Reads are local and available in every state. Use
/// [`Datatype::destroy`](crate::Datatype::destroy) to delete the entire datatype.
///
/// See the [List guide](https://github.com/qortoo/qortoo-rs/blob/main/docs/list.md).
///
/// Writes accept [`IntoQValue`] inputs. Pass an array or slice of serializable values
/// or a collection of [`crate::QJson`] or [`QValue`] handles for a batch.
/// Reads, updates and deletions return [`QValue`] handles in visible order. Decode
/// them explicitly with [`QValue::deserialize`] or [`QValue::to_value`].
///
/// # Examples
///
/// ```
/// use qortoo::{Client, Datatype};
/// use serde_json::json;
///
/// let client = Client::builder("doc-example", "list").build_and_open().unwrap();
/// let list = client.create_datatype("queue").build_list().unwrap();
/// list.insert_many(0, ["a", "b"]).unwrap();
/// list.insert(1, qortoo::QJson(b"[1,2]")).unwrap();
/// assert_eq!(list.delete(1).unwrap().to_value().unwrap(), json!([1, 2]));
/// assert_eq!(list.update(0, "first").unwrap().to_value().unwrap(), json!("a"));
/// assert_eq!(list.to_json().unwrap(), json!(["first", "b"]));
/// ```
#[derive(Clone)]
pub struct List {
    datatype: Arc<TransactionalDatatype>,
    tx_ctx: Arc<TransactionContext>,
}

enum Edit {
    Update(Vec<QValue>),
    Delete(usize),
}

impl Edit {
    fn count(&self) -> usize {
        match self {
            Self::Update(values) => values.len(),
            Self::Delete(count) => *count,
        }
    }

    fn operation(self, ids: impl Iterator<Item = ElementId>) -> Operation {
        match self {
            Self::Update(values) => Operation::new_list_update(ids.zip(values).collect()),
            Self::Delete(_) => Operation::new_list_delete(ids.collect()),
        }
    }
}

fn prepare_values(
    values: impl IntoIterator<Item: IntoQValue>,
) -> Result<Vec<QValue>, DatatypeError> {
    values.into_iter().map(IntoQValue::into_q_value).collect()
}

impl List {
    pub(crate) fn new(datatype: Arc<TransactionalDatatype>) -> Self {
        Self {
            datatype,
            tx_ctx: Default::default(),
        }
    }

    fn list_crdt(crdt: &Crdt) -> &ListCrdt {
        crdt.as_list().expect("list handle requires a list CRDT")
    }

    /// Returns the number of visible elements, including JSON nulls.
    pub fn len(&self) -> usize {
        Self::list_crdt(&self.datatype.read_crdt()).len()
    }

    /// Returns whether the list has no visible elements.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    datatype_instrument! {
    /// Inserts one value before `pos`, or appends at [`len`](Self::len).
    ///
    /// # Errors
    ///
    /// Fails if encoding fails, the position exceeds the length, or the write is rejected.
    pub fn insert(
        &self,
        pos: usize,
        value: impl IntoQValue,
    ) -> Result<(), DatatypeError> {
        self.insert_values(pos, vec![value.into_q_value()?])
    }}

    datatype_instrument! {
    /// Inserts values in iteration order as one operation. Use [`serde_json::Value`] for mixed types.
    ///
    /// # Errors
    ///
    /// Returns [`DatatypeError::InvalidArgument`] for a position past the end or
    /// a count outside 1 through 2³². Encoding and write failures leave the list unchanged.
    pub fn insert_many(
        &self,
        pos: usize,
        values: impl IntoIterator<Item: IntoQValue, IntoIter: ExactSizeIterator>,
    ) -> Result<(), DatatypeError> {
        let values = values.into_iter();
        if !ListCrdt::valid_insert_count(values.len()) {
            return Err(DatatypeError::InvalidArgument(msg::LIST_INSERT_COUNT.into()));
        }
        self.insert_values(pos, prepare_values(values)?)
    }}

    fn insert_values(&self, pos: usize, values: Vec<QValue>) -> Result<(), DatatypeError> {
        self.datatype
            .with_local_operation_as_tx(self.tx_ctx.clone(), |mutable| {
                let list = Self::list_crdt(&mutable.crdt);
                let predecessor = list.predecessor_id(pos)?.cloned();
                mutable.execute_local_operation(Operation::new_list_insert(predecessor, values))?;
                Ok(())
            })
    }

    /// Shares the JSON at the visible position `pos` without decoding it.
    ///
    /// # Errors
    ///
    /// Returns [`DatatypeError::InvalidArgument`] for a missing position.
    pub fn get(&self, pos: usize) -> Result<QValue, DatatypeError> {
        let crdt = self.datatype.read_crdt();
        let mut entries = Self::list_crdt(&crdt).visible_entries(pos, 1)?;
        let (_, value) = entries
            .next()
            .expect("validated position has a visible element");
        Ok(value.clone())
    }

    /// Shares consecutive values from one local view in visible order.
    ///
    /// # Errors
    ///
    /// Returns [`DatatypeError::InvalidArgument`] for an empty or out-of-bounds range.
    pub fn get_many(&self, pos: usize, count: usize) -> Result<Vec<QValue>, DatatypeError> {
        let crdt = self.datatype.read_crdt();
        let list = Self::list_crdt(&crdt);
        if pos == 0 && count != 0 && count == list.len() {
            return Ok(list.shared_live_values());
        }
        let entries = list.visible_entries(pos, count)?;
        let mut values = Vec::with_capacity(count);
        values.extend(entries.map(|(_, value)| value.clone()));
        Ok(values)
    }

    datatype_instrument! {
    /// Replaces the element at `pos` and returns the previous value.
    ///
    /// # Errors
    ///
    /// Fails without changing the list for a missing position, invalid input, or a rejected write.
    pub fn update(
        &self,
        pos: usize,
        value: impl IntoQValue,
    ) -> Result<QValue, DatatypeError> {
        Ok(self
            .update_or_delete(pos, Edit::Update(vec![value.into_q_value()?]))?
            .remove(0))
    }}

    datatype_instrument! {
    /// Replaces consecutive elements starting at `pos` and returns the previous values in visible order.
    ///
    /// # Errors
    ///
    /// Fails without changing the list for an empty or out-of-bounds range, invalid input, or a rejected write.
    pub fn update_many(
        &self,
        pos: usize,
        values: impl IntoIterator<Item: IntoQValue, IntoIter: ExactSizeIterator>,
    ) -> Result<Vec<QValue>, DatatypeError> {
        self.update_or_delete(pos, Edit::Update(prepare_values(values)?))
    }}

    datatype_instrument! {
    /// Deletes the element at `pos` and returns the previous value.
    ///
    /// # Errors
    ///
    /// Fails without changing the list for a missing position or a rejected write.
    pub fn delete(&self, pos: usize) -> Result<QValue, DatatypeError> {
        Ok(self.update_or_delete(pos, Edit::Delete(1))?.remove(0))
    }}

    datatype_instrument! {
    /// Deletes consecutive elements starting at `pos` and returns the previous values in visible order.
    ///
    /// # Errors
    ///
    /// Fails without changing the list for an empty or out-of-bounds range or a rejected write.
    pub fn delete_many(&self, pos: usize, count: usize) -> Result<Vec<QValue>, DatatypeError> {
        self.update_or_delete(pos, Edit::Delete(count))
    }}

    fn update_or_delete(&self, pos: usize, edit: Edit) -> Result<Vec<QValue>, DatatypeError> {
        let result = self
            .datatype
            .with_local_operation_as_tx(self.tx_ctx.clone(), |mutable| {
                let list = Self::list_crdt(&mutable.crdt);
                let ids = list.visible_ids(pos, edit.count())?;
                let operation = edit.operation(ids.cloned());
                mutable.execute_local_operation(operation)
            })?;
        match result {
            ReturnType::List(previous) => Ok(previous),
            _ => Err(
                InternalReason::ExecuteOperation(msg::UNEXPECTED_RETURN_TYPE.into()).into_error(),
            ),
        }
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
    pub fn transaction<T>(&self, tag: impl IntoString, tx_func: T) -> Result<(), DatatypeError>
    where
        T: FnOnce(Self) -> Result<(), BoxedError> + Send + Sync + 'static,
    {
        self.datatype.check_writable()?;
        let tx_ctx = Arc::new(TransactionContext::new(tag));
        let list = Self {
            datatype: self.datatype.clone(),
            tx_ctx: tx_ctx.clone(),
        };
        self.datatype.do_transaction(tx_ctx, move || {
            tx_func(list).map_err(|error| DatatypeError::TransactionFailed(error.to_string()))
        })
    }}
}

impl DatatypeBlanket for List {
    fn get_core(&self) -> &TransactionalDatatype {
        self.datatype.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use crate::{Client, Datatype, DatatypeError, utils::test_utils::local_connectivity};

    #[test]
    fn can_keep_only_successful_operations_pending_after_callback_errors() {
        let backend = local_connectivity();
        backend.set_realtime(false);
        let client = Client::builder("list-callback", "writer")
            .with_connectivity(backend)
            .build_and_open()
            .unwrap();
        let list = client.create_datatype("items").build_list().unwrap();
        list.transaction("keep", |tx| {
            tx.insert_many(0, [crate::QJson("1"), crate::QJson("1e400")])?;
            assert!(matches!(
                tx.update_many(0, [crate::QJson("2"), crate::QJson("invalid")]),
                Err(DatatypeError::ValueConversion(_))
            ));
            assert!(matches!(
                tx.update_many(0, [2, 3])?[1].to_value(),
                Err(DatatypeError::ValueConversion(_))
            ));
            assert!(matches!(
                tx.delete(2),
                Err(DatatypeError::InvalidArgument(_))
            ));
            tx.insert(2, crate::QJson("1e400"))?;
            Ok(())
        })
        .unwrap();
        let before = list.get_many(0, 3).unwrap();
        assert_eq!(&*before[0], b"2");
        assert_eq!(&*before[1], b"3");
        let result = list.transaction("abort", |tx| {
            tx.delete(0)?;
            tx.update(0, crate::QJson("9"))?;
            tx.delete_many(0, 2)?[1].to_value()?;
            Ok(())
        });
        assert!(matches!(result, Err(DatatypeError::TransactionFailed(_))));
        assert_eq!(list.get_many(0, 3).unwrap(), before);
        {
            let state = list.datatype.core.mutable.read();
            assert_eq!(state.op_id.lamport, 3);
            assert_eq!(state.op_id.cseq, 1);
            let mut pending = state.push_buffer.iter();
            let tx = pending.next().unwrap();
            assert_eq!(tx.tag.as_deref(), Some("keep"));
            assert_eq!(tx.operations.len(), 3);
            assert!(pending.next().is_none());
        }
        list.sync().unwrap();
        assert_eq!(list.get_synced_client_version(), 1);
        assert_eq!(&*list.delete(2).unwrap(), b"1e400");
    }
}
