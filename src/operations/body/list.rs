//! Share the entire batch when cloning an operation. Individual JSON values
//! can outlive the operation without retaining the rest of the batch.

use std::sync::Arc;

use derive_more::{Debug, Display};

use super::{OperationBody, OperationBodyProperties};
use crate::{operations::Operation, types::element_id::ElementId};

#[derive(Debug, Display, PartialEq, Eq)]
#[debug("ListInsertBody{}", self)]
#[display("(count:{})", values.len())]
pub struct ListInsertBody {
    /// ID immediately before the insertion position on the originating replica, or None at the head.
    pub(crate) predecessor_id: Option<ElementId>,
    pub(crate) values: Vec<Arc<[u8]>>,
}

#[derive(Debug, Display, PartialEq, Eq)]
#[debug("ListUpdateBody{}", self)]
#[display("(count:{})", entries.len())]
pub struct ListUpdateBody {
    pub(crate) entries: Vec<(ElementId, Arc<[u8]>)>,
}

#[derive(Debug, Display, PartialEq, Eq)]
#[debug("ListRemoveBody{}", self)]
#[display("(count:{})", targets.len())]
pub struct ListRemoveBody {
    pub(crate) targets: Vec<ElementId>,
}

impl OperationBodyProperties for ListInsertBody {
    fn size(&self) -> u64 {
        let predecessor_bytes = if self.predecessor_id.is_some() {
            ElementId::SIZE
        } else {
            0
        };
        predecessor_bytes
            + self
                .values
                .iter()
                .map(|value| value.len() as u64)
                .sum::<u64>()
    }

    fn tombstone_key(&self) -> Option<&str> {
        None
    }
}

impl OperationBodyProperties for ListUpdateBody {
    fn size(&self) -> u64 {
        self.entries
            .iter()
            .map(|(_, value)| ElementId::SIZE + value.len() as u64)
            .sum()
    }

    fn tombstone_key(&self) -> Option<&str> {
        None
    }
}

impl OperationBodyProperties for ListRemoveBody {
    fn size(&self) -> u64 {
        self.targets.len() as u64 * ElementId::SIZE
    }

    fn tombstone_key(&self) -> Option<&str> {
        None
    }
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "List writes are not wired to the SDK yet")
)]
impl Operation {
    pub(crate) fn new_list_insert(
        predecessor_id: Option<ElementId>,
        values: Vec<Arc<[u8]>>,
    ) -> Self {
        Self::new(OperationBody::ListInsert(Arc::new(ListInsertBody {
            predecessor_id,
            values,
        })))
    }

    pub(crate) fn new_list_update(entries: Vec<(ElementId, Arc<[u8]>)>) -> Self {
        Self::new(OperationBody::ListUpdate(Arc::new(ListUpdateBody {
            entries,
        })))
    }

    pub(crate) fn new_list_remove(targets: Vec<ElementId>) -> Self {
        Self::new(OperationBody::ListRemove(Arc::new(ListRemoveBody {
            targets,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        operations::transaction::Transaction,
        types::{timestamp::Timestamp, uid::Cuid},
    };

    #[test]
    fn can_measure_list_payloads_and_log_only_counts() {
        let ts = Timestamp::new(5, &Cuid::new());
        let a = ElementId::new(&ts, 0);
        let b = ElementId::new(&ts, 1);
        let x: Arc<[u8]> = Arc::from(b"null".as_slice());
        let y: Arc<[u8]> = Arc::from(b"123".as_slice());
        let head = Operation::new_list_insert(None, vec![x.clone()]);
        let insert = Operation::new_list_insert(Some(a.clone()), vec![x.clone(), y.clone()]);
        let update = Operation::new_list_update(vec![(a.clone(), x), (b.clone(), y)]);
        let remove = Operation::new_list_remove(vec![a, b]);
        for (op, bytes, text) in [
            (head, 4, "ListInsert(count:1)"),
            (insert, 28 + 7, "ListInsert(count:2)"),
            (update, 56 + 7, "ListUpdate(count:2)"),
            (remove, 56, "ListRemove(count:2)"),
        ] {
            assert_eq!(op.body.size(), bytes);
            assert_eq!(op.tombstone_key(), None);
            assert_eq!(op.body.to_string(), text);
            assert_eq!(format!("{:?}", op.body), text);
        }
    }

    #[test]
    fn can_move_batches_and_share_them_when_assigning_server_sequence() {
        let cuid = Cuid::new();
        let ts = Timestamp::new(5, &cuid);
        let id = |i| ElementId::new(&ts, i);
        let json: Arc<[u8]> = Arc::from(b"null".as_slice());
        let values = vec![json.clone(); 1024];
        let entries: Vec<_> = (0..1024).map(|i| (id(i), json.clone())).collect();
        let targets: Vec<_> = (0..1024).map(id).collect();
        let buffers = (values.as_ptr(), entries.as_ptr(), targets.as_ptr());
        let mut tx = Transaction::new(&cuid, 1);
        tx.push_operation(Operation::new_list_insert(Some(id(0)), values));
        tx.push_operation(Operation::new_list_update(entries));
        tx.push_operation(Operation::new_list_remove(targets));
        let refs = Arc::strong_count(&json);
        let mut accepted = tx.clone();
        accepted.sseq = 7;
        assert_eq!(tx.sseq, 0);
        assert_eq!(accepted.operations.len(), 3);
        assert_eq!(Arc::strong_count(&json), refs);
        for (original, copy) in tx.iter().zip(accepted.iter()) {
            match (&original.body, &copy.body) {
                (OperationBody::ListInsert(a), OperationBody::ListInsert(b)) => {
                    assert!(Arc::ptr_eq(a, b));
                    assert_eq!(a.values.as_ptr(), buffers.0);
                    assert_eq!(a.predecessor_id, Some(id(0)));
                }
                (OperationBody::ListUpdate(a), OperationBody::ListUpdate(b)) => {
                    assert!(Arc::ptr_eq(a, b));
                    assert_eq!(a.entries.as_ptr(), buffers.1);
                }
                (OperationBody::ListRemove(a), OperationBody::ListRemove(b)) => {
                    assert!(Arc::ptr_eq(a, b));
                    assert_eq!(a.targets.as_ptr(), buffers.2);
                }
                _ => panic!("unexpected operation body"),
            }
        }
        drop(tx);
        let OperationBody::ListUpdate(body) = &accepted.operations[1].body else {
            panic!()
        };
        assert_eq!(body.entries[1023].0, id(1023));
        assert!(Arc::ptr_eq(&body.entries[1023].1, &json));
    }
}
