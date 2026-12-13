use std::{collections::HashMap, ops::Range, sync::Arc};

use super::timed_node::TimedNode;
use crate::{
    DatatypeError,
    errors::{datatypes::InternalReason, messages::datatype as msg},
    operations::body::OperationBody,
    types::{element_id::ElementId, operation_context::OperationContext, timestamp::Timestamp},
    utils::json::validate_json_str,
};

/// Physical order includes tombstones, which remain valid predecessors for incoming inserts.
#[derive(Default, PartialEq, Eq)]
#[cfg_attr(test, derive(Clone))]
pub(super) struct ListCrdt {
    order: Vec<ElementId>,
    nodes: HashMap<ElementId, TimedNode>,
    live_count: usize,
    logical_bytes: u64,
}

/// Later edits are undone first, so the original batch is contiguous again.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct InsertUndo {
    range: Range<usize>,
    previous_bytes: u64,
}

impl ListCrdt {
    pub(super) fn len(&self) -> usize {
        self.live_count
    }

    pub(super) fn logical_state_bytes(&self) -> u64 {
        self.logical_bytes
    }

    fn is_live(&self, id: &ElementId) -> bool {
        self.nodes[id].v.is_some()
    }

    /// Return the ID immediately before visible position `pos`, or None at the head.
    pub(super) fn predecessor_id(&self, pos: usize) -> Result<Option<&ElementId>, DatatypeError> {
        if pos > self.len() {
            return Err(DatatypeError::InvalidArgument(msg::LIST_RANGE.into()));
        }
        if pos == 0 {
            return Ok(None);
        }
        if pos == self.len() {
            return Ok(self.order.iter().rev().find(|id| self.is_live(id)));
        }
        Ok(self.visible_ids(pos - 1, 1)?.next())
    }

    pub(super) fn visible_ids(
        &self,
        pos: usize,
        count: usize,
    ) -> Result<impl Iterator<Item = &ElementId>, DatatypeError> {
        if count == 0 || pos >= self.len() || count > self.len() - pos {
            return Err(DatatypeError::InvalidArgument(msg::LIST_RANGE.into()));
        }
        let has_tombstones = self.len() != self.order.len();
        let (ids, skip) = if has_tombstones {
            (&self.order[..], pos)
        } else {
            (&self.order[pos..], 0)
        };
        Ok(ids
            .iter()
            .filter(move |id| !has_tombstones || self.is_live(id))
            .skip(skip)
            .take(count))
    }

    fn insertion_index(
        &self,
        predecessor_id: Option<&ElementId>,
        timestamp: &Timestamp,
    ) -> Result<usize, DatatypeError> {
        let start = match predecessor_id {
            None => 0,
            Some(predecessor_id) => {
                if predecessor_id.timestamp().lamport() >= timestamp.lamport() {
                    return Err(execution_error(msg::LIST_PREDECESSOR));
                }
                self.order
                    .iter()
                    .rposition(|id| id == predecessor_id)
                    .ok_or_else(|| execution_error(msg::LIST_PREDECESSOR))?
                    + 1
            }
        };
        // RGA compares creation timestamps, never the last update or delimiter.
        let newer = self.order[start..]
            .iter()
            .take_while(|id| id.timestamp() > timestamp)
            .count();
        Ok(start + newer)
    }

    /// Check the whole batch before changing either index. An earlier element
    /// of a replayed batch may already have been reclaimed, so check every ID.
    fn validate_insert_and_measure(
        &self,
        timestamp: &Timestamp,
        values: &[Arc<[u8]>],
    ) -> Result<u64, DatatypeError> {
        if values.is_empty() || u32::try_from(values.len() - 1).is_err() {
            return Err(execution_error(msg::LIST_INSERT_COUNT));
        }
        let mut bytes = self.logical_bytes;
        for (index, value) in values.iter().enumerate() {
            validate_json_str(value).map_err(|_| execution_error(msg::LIST_INVALID_JSON))?;
            if self
                .nodes
                .contains_key(&ElementId::new(timestamp, index as u32))
            {
                return Err(execution_error(msg::LIST_DUPLICATE_ID));
            }
            bytes = TimedNode::logical_bytes_for(value.len())
                .and_then(|n| n.checked_add(ElementId::SIZE))
                .and_then(|n| bytes.checked_add(n))
                .ok_or_else(|| execution_error(msg::STATE_SIZE_OVERFLOW))?;
        }
        Ok(bytes)
    }

    pub(super) fn insert(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<InsertUndo, DatatypeError> {
        let OperationBody::ListInsert(body) = context.body() else {
            return Err(execution_error(msg::UNSUPPORTED_OPERATION));
        };
        let timestamp = context.timestamp();
        let start = self.insertion_index(body.predecessor_id.as_ref(), timestamp)?;
        let bytes = self.validate_insert_and_measure(timestamp, &body.values)?;
        let count = body.values.len();
        let undo = InsertUndo {
            range: start..start + count,
            previous_bytes: self.logical_bytes,
        };

        self.nodes.reserve(count);
        let ids = body.values.iter().enumerate().map(|(index, value)| {
            let id = ElementId::new(timestamp, index as u32);
            let node = TimedNode {
                ts: timestamp.clone(),
                v: Some(Arc::clone(value)),
                tombstone_sseq: None,
            };
            self.nodes.insert(id.clone(), node);
            id
        });
        self.order.splice(start..start, ids);
        self.live_count += count;
        self.logical_bytes = bytes;
        Ok(undo)
    }

    pub(super) fn undo_insert(&mut self, undo: InsertUndo) {
        self.live_count -= undo.range.len();
        for id in self.order.drain(undo.range) {
            self.nodes.remove(&id);
        }
        self.logical_bytes = undo.previous_bytes;
    }
}

fn execution_error(message: &str) -> DatatypeError {
    InternalReason::ExecuteOperation(message.into()).into_error()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{operations::Operation, types::uid::Cuid};

    pub fn timestamp(writer: u8, clock: u64) -> Timestamp {
        Timestamp::new(clock, &Cuid::try_from(format!("{writer:016}")).unwrap())
    }

    pub fn apply(
        list: &mut ListCrdt,
        ts: &Timestamp,
        predecessor_id: Option<ElementId>,
        values: &[&str],
    ) -> Result<InsertUndo, DatatypeError> {
        let mut op = Operation::new_list_insert(
            predecessor_id,
            values.iter().map(|s| Arc::from(s.as_bytes())).collect(),
        );
        op.set_lamport(ts.lamport());
        list.insert(&OperationContext::try_new(&op, ts.cuid(), None)?)
    }

    pub fn check(list: &ListCrdt, expected: &[&str]) {
        assert_eq!(list.len(), expected.len());
        assert_eq!(list.nodes.len(), list.order.len());
        assert_eq!(
            list.order
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            list.nodes.len()
        );
        let mut bytes = 0;
        let mut visible = Vec::new();
        for id in &list.order {
            let node = &list.nodes[id];
            bytes += 70;
            if let Some(value) = &node.v {
                bytes += value.len() as u64;
                visible.push(std::str::from_utf8(value).unwrap());
            }
        }
        assert_eq!(list.logical_state_bytes(), bytes);
        assert_eq!(visible, expected);
    }

    #[test]
    fn can_resolve_visible_ranges_and_keep_deleted_predecessors() {
        let mut list = ListCrdt::default();
        let a = timestamp(1, 1);
        apply(&mut list, &a, None, &["0", "null", "2", "3", "4"]).unwrap();
        let id = |i| ElementId::new(&a, i);
        for i in [0, 2, 4] {
            let node = list.nodes.get_mut(&id(i)).unwrap();
            node.ts = timestamp(2, 9);
            node.v = None;
            list.live_count -= 1;
            list.logical_bytes -= 1;
        }
        check(&list, &["null", "3"]);
        assert_eq!(list.predecessor_id(0).unwrap(), None);
        assert_eq!(list.predecessor_id(1).unwrap(), Some(&id(1)));
        assert_eq!(list.predecessor_id(2).unwrap(), Some(&id(3)));
        assert!(list.predecessor_id(3).is_err());
        assert_eq!(
            list.visible_ids(0, 2).unwrap().collect::<Vec<_>>(),
            [&id(1), &id(3)]
        );
        for (pos, count) in [(0, 0), (1, usize::MAX), (2, 1), (usize::MAX, 1)] {
            assert!(matches!(
                list.visible_ids(pos, count),
                Err(DatatypeError::InvalidArgument(_))
            ));
        }
        apply(&mut list, &timestamp(3, 2), Some(id(2)), &["6"]).unwrap();
        check(&list, &["null", "6", "3"]);
        let predecessor_id = list.predecessor_id(1).unwrap().cloned();
        apply(&mut list, &timestamp(1, 10), predecessor_id, &["7"]).unwrap();
        check(&list, &["null", "7", "6", "3"]);
        assert_eq!(list.order[2], ElementId::new(&timestamp(1, 10), 0));
    }

    #[test]
    fn can_reject_state_size_overflow_without_partial_insertions() {
        let mut list = ListCrdt::default();
        apply(&mut list, &timestamp(1, 1), None, &["1"]).unwrap();
        let next = timestamp(2, 2);
        list.logical_bytes = u64::MAX - 71;
        let before = list.clone();
        assert!(apply(&mut list, &next, None, &["1", "2"]).is_err());
        assert!(list == before);
    }

    #[test]
    fn can_order_insertions_by_creation_even_after_a_newer_edit() {
        let mut list = ListCrdt::default();
        let initial = timestamp(1, 1);
        apply(&mut list, &initial, None, &["1", "2"]).unwrap();
        let first = ElementId::new(&initial, 0);
        let second = ElementId::new(&initial, 1);
        list.nodes.get_mut(&second).unwrap().ts = timestamp(2, 8);
        apply(&mut list, &timestamp(3, 2), Some(first), &["3"]).unwrap();
        check(&list, &["1", "3", "2"]);
    }

    #[test]
    fn can_detect_a_late_id_collision_after_the_first_element_was_collected() {
        let mut list = ListCrdt::default();
        let ts = timestamp(1, 1);
        apply(&mut list, &ts, None, &["1", "2"]).unwrap();
        let first = list.order.remove(0);
        list.nodes.remove(&first);
        list.live_count -= 1;
        list.logical_bytes -= 71;
        let before = list.clone();
        assert!(apply(&mut list, &ts, None, &["1", "2"]).is_err());
        assert!(list == before);
        check(&list, &["2"]);
    }
}
