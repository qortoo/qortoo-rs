use std::collections::HashSet;

use super::{
    GarbageCollect, LocalOperationOutcome, OperationExecutor,
    garbage_collector::EditDirection,
    list_arena::{ListArena, SlotId},
    timed_node::TimedNode,
};
use crate::{
    DatatypeError, QValue, SnapshotErrorReason,
    datatypes::common::ReturnType,
    errors::{datatypes::InternalReason, messages::datatype as msg},
    operations::{
        Operation,
        body::{ListDeleteBody, ListInsertBody, ListUpdateBody, OperationBody},
    },
    types::{
        element_id::ElementId, operation_context::OperationContext, timestamp::Timestamp, uid::Cuid,
    },
};

#[derive(Default, PartialEq, Eq, derive_more::Debug, derive_more::Display)]
#[cfg_attr(test, derive(Clone))]
#[debug("ListCrdt(live:{}, nodes:{})", live_count, nodes.len())]
#[display("(live:{}, nodes:{})", live_count, nodes.len())]
pub struct ListCrdt {
    nodes: ListArena,
    live_count: usize,
    logical_bytes: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ListRollbackAction {
    previous_bytes: u64,
    previous_live_count: usize,
    change: ListChange,
}

#[derive(derive_more::Debug, PartialEq, Eq)]
enum ListChange {
    // Later edits are rolled back first, so the original batch is contiguous again.
    Insert {
        first: ElementId,
        count: usize,
    },
    #[debug("Replace(count:{})", _0.len())]
    Replace(Vec<(ElementId, TimedNode)>),
}

impl ListCrdt {
    /// Creation ID and node metadata for each retained element, excluding JSON bytes.
    const ELEMENT_METADATA_BYTES: u64 = ElementId::LOGICAL_BYTES + TimedNode::METADATA_BYTES;

    pub(super) fn nodes(&self) -> &ListArena {
        &self.nodes
    }

    pub(super) fn append_snapshot_entry(
        &mut self,
        id: ElementId,
        node: TimedNode,
    ) -> Result<(), SnapshotErrorReason> {
        if self.nodes.slot_for_id(&id).is_some() {
            return Err(SnapshotErrorReason::Invalid);
        }
        self.logical_bytes = Self::bytes_after_entry(self.logical_bytes, node.value_len())
            .ok_or(SnapshotErrorReason::LimitExceeded)?;
        self.live_count += usize::from(node.v.is_some());
        self.nodes.append(id, node);
        Ok(())
    }

    pub(crate) fn len(&self) -> usize {
        self.live_count
    }

    pub(super) fn logical_state_bytes(&self) -> u64 {
        self.logical_bytes
    }

    pub(crate) fn shared_live_values(&self) -> Vec<QValue> {
        self.nodes
            .iter()
            .filter_map(|(_, node)| node.shared_value())
            .collect()
    }

    /// Return the ID immediately before visible position `pos`, or None at the head.
    pub(crate) fn predecessor_id(&self, pos: usize) -> Result<Option<&ElementId>, DatatypeError> {
        if pos > self.len() {
            return Err(DatatypeError::InvalidArgument(msg::LIST_RANGE.into()));
        }
        if pos == 0 {
            return Ok(None);
        }
        Ok(self.visible_ids(pos - 1, 1)?.next())
    }

    pub(crate) fn visible_ids(
        &self,
        pos: usize,
        count: usize,
    ) -> Result<impl Iterator<Item = &ElementId>, DatatypeError> {
        Ok(self.visible_entries(pos, count)?.map(|(id, _)| id))
    }

    pub(crate) fn visible_entries(
        &self,
        pos: usize,
        count: usize,
    ) -> Result<impl Iterator<Item = (&ElementId, &QValue)>, DatatypeError> {
        if count == 0 || pos >= self.len() || count > self.len() - pos {
            return Err(DatatypeError::InvalidArgument(msg::LIST_RANGE.into()));
        }
        Ok(self.nodes.visible_entries(pos, self.len()).take(count))
    }

    /// Resolve the operation's predecessor, then skip concurrent insertions with
    /// newer creation timestamps. A retained tombstone is still a valid predecessor.
    fn resolve_rga_predecessor(
        &self,
        predecessor_id: Option<&ElementId>,
        ts: &Timestamp,
    ) -> Result<Option<SlotId>, DatatypeError> {
        let previous = match predecessor_id {
            None => None,
            Some(id) => Some(
                self.nodes
                    .slot_for_id(id)
                    .filter(|_| id.timestamp().lamport() < ts.lamport())
                    .ok_or_else(|| execution_error(msg::LIST_PREDECESSOR))?,
            ),
        };
        Ok(self
            .nodes
            .successors_after_slot(previous)
            .take_while(|(_, id)| id.timestamp() > ts)
            .last()
            .map(|(slot, _)| slot)
            .or(previous))
    }

    fn bytes_after_entry(bytes: u64, value_len: usize) -> Option<u64> {
        bytes
            .checked_add(Self::ELEMENT_METADATA_BYTES)?
            .checked_add(value_len as u64)
    }

    pub(crate) fn valid_insert_count(count: usize) -> bool {
        count > 0 && u32::try_from(count - 1).is_ok()
    }

    /// Check the whole batch before linking any nodes. An earlier element
    /// of a replayed batch may already have been reclaimed, so check every ID.
    fn validate_insert_and_measure(
        &self,
        ts: &Timestamp,
        values: &[QValue],
    ) -> Result<u64, DatatypeError> {
        if !Self::valid_insert_count(values.len()) {
            return Err(execution_error(msg::LIST_INSERT_COUNT));
        }
        let mut bytes = self.logical_bytes;
        for (index, value) in values.iter().enumerate() {
            if self
                .nodes
                .slot_for_id(&ElementId::new(ts, index as u32))
                .is_some()
            {
                return Err(execution_error(msg::DUPLICATE_ELEMENT_ID));
            }
            bytes = Self::bytes_after_entry(bytes, value.len())
                .ok_or_else(|| execution_error(msg::STATE_SIZE_OVERFLOW))?;
        }
        Ok(bytes)
    }

    fn execute_operation(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<Option<ListRollbackAction>, DatatypeError> {
        match context.body() {
            OperationBody::ListInsert(body) => self.insert(context.timestamp(), body).map(Some),
            OperationBody::ListUpdate(body) => self.update(context, body),
            OperationBody::ListDelete(body) => self.delete(context, body),
            _ => Err(execution_error(msg::UNSUPPORTED_OPERATION)),
        }
    }

    fn insert(
        &mut self,
        ts: &Timestamp,
        body: &ListInsertBody,
    ) -> Result<ListRollbackAction, DatatypeError> {
        let mut previous = self.resolve_rga_predecessor(body.predecessor_id.as_ref(), ts)?;
        let bytes = self.validate_insert_and_measure(ts, &body.values)?;
        let count = body.values.len();
        let action = self.rollback_action(ListChange::Insert {
            first: ElementId::new(ts, 0),
            count,
        });

        self.nodes.reserve(count);
        for (index, value) in body.values.iter().enumerate() {
            let id = ElementId::new(ts, index as u32);
            let node = TimedNode::live(ts.clone(), value.clone());
            previous = Some(self.nodes.insert_after_slot(previous, id, node));
        }
        self.live_count += count;
        self.logical_bytes = bytes;
        Ok(action)
    }

    fn update(
        &mut self,
        context: &OperationContext<'_>,
        body: &ListUpdateBody,
    ) -> Result<Option<ListRollbackAction>, DatatypeError> {
        self.update_or_delete(
            context,
            body.entries.iter().map(|(id, value)| (id, Some(value))),
        )
    }

    fn delete(
        &mut self,
        context: &OperationContext<'_>,
        body: &ListDeleteBody,
    ) -> Result<Option<ListRollbackAction>, DatatypeError> {
        self.update_or_delete(context, body.targets.iter().map(|id| (id, None)))
    }

    /// Stage only winning changes. Swapping them into the index reuses the
    /// same buffer for rollback without cloning the previous nodes.
    fn update_or_delete<'a>(
        &mut self,
        context: &OperationContext<'_>,
        targets: impl ExactSizeIterator<Item = (&'a ElementId, Option<&'a QValue>)>,
    ) -> Result<Option<ListRollbackAction>, DatatypeError> {
        let count = targets.len();
        if count == 0 {
            return Err(execution_error(msg::EMPTY_OPERATION_TARGETS));
        }
        let mut seen = HashSet::new();
        let mut changes = Vec::new();
        let mut bytes = self.logical_bytes;
        let mut live_count = self.live_count;
        for (id, value) in targets {
            if count > 1 && !seen.insert(id) {
                return Err(execution_error(msg::DUPLICATE_OPERATION_TARGET));
            }
            let current = self
                .nodes
                .node_by_id(id)
                .filter(|_| id.timestamp().lamport() < context.timestamp().lamport())
                .ok_or_else(|| execution_error(msg::INVALID_OPERATION_TARGET))?;
            let Some(next) = Self::replacement(context, current, value)? else {
                // Conflict resolution leaves this element unchanged.
                continue;
            };
            // The ID and metadata cost stay fixed, even on deletion.
            bytes = bytes
                .checked_sub(current.value_len() as u64)
                .and_then(|n| n.checked_add(next.value_len() as u64))
                .ok_or_else(|| execution_error(msg::STATE_SIZE_OVERFLOW))?;
            // Only the first deletion of an element reduces the live count.
            if current.v.is_some() && next.v.is_none() {
                live_count -= 1;
            }
            changes.push((id.clone(), next));
        }
        if changes.is_empty() {
            return Ok(None);
        }
        for (id, node) in &mut changes {
            self.nodes.swap_node(id, node, EditDirection::Apply);
        }
        let action = self.rollback_action(ListChange::Replace(changes));
        self.logical_bytes = bytes;
        self.live_count = live_count;
        Ok(Some(action))
    }

    fn replacement(
        context: &OperationContext<'_>,
        current: &TimedNode,
        value: Option<&QValue>,
    ) -> Result<Option<TimedNode>, DatatypeError> {
        let ts = context.timestamp();
        if let Some(value) = value {
            if current.v.is_none()
                || !context.should_apply_lww(&current.ts, current.v.as_deref(), Some(value))?
            {
                return Ok(None);
            }
            return Ok(Some(TimedNode::live(ts.clone(), value.clone())));
        }

        // Delete wins over every update. Only compare timestamps between
        // deletions; the highest accepted sseq may come from a different one.
        let mut deletion_ts = ts;
        let mut sseq = context.sseq;
        if current.v.is_none() {
            deletion_ts = deletion_ts.max(&current.ts);
            sseq = sseq.max(current.sseq);
            if deletion_ts == &current.ts && sseq == current.sseq {
                return Ok(None);
            }
        }
        Ok(Some(TimedNode::tombstone(deletion_ts.clone(), sseq)))
    }

    fn rollback_action(&self, change: ListChange) -> ListRollbackAction {
        ListRollbackAction {
            previous_bytes: self.logical_bytes,
            previous_live_count: self.live_count,
            change,
        }
    }
}

impl GarbageCollect for ListCrdt {
    fn mark_tombstones_for_gc(&mut self, _writer: &Cuid, op: &Operation, sseq: u64) {
        if let OperationBody::ListDelete(body) = &op.body {
            for id in &body.targets {
                self.nodes.mark_tombstone_for_gc(id, sseq);
            }
        }
    }

    fn collect_tombstones(&mut self, safe_sseq: u64) {
        let reclaimed = self.nodes.collect_tombstones(safe_sseq);
        self.logical_bytes -= reclaimed as u64 * Self::ELEMENT_METADATA_BYTES;
    }
}

impl OperationExecutor for ListCrdt {
    type Rollback = ListRollbackAction;

    fn apply_local(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<LocalOperationOutcome<Self::Rollback>, DatatypeError> {
        // Local positions resolve to live elements under the same write lock.
        // A stale target is a failed local write, never a partial remote-style merge.
        let previous = |id: &ElementId| {
            let node = self
                .nodes
                .node_by_id(id)
                .ok_or_else(|| execution_error(msg::INVALID_OPERATION_TARGET))?;
            node.validate_local_timestamp(context.timestamp())?;
            node.shared_value()
                .ok_or_else(|| execution_error(msg::TARGET_ALREADY_DELETED))
        };
        let result = match context.body() {
            OperationBody::ListInsert(_) => ReturnType::None,
            OperationBody::ListUpdate(body) => ReturnType::List(
                body.entries
                    .iter()
                    .map(|(id, _)| previous(id))
                    .collect::<Result<_, _>>()?,
            ),
            OperationBody::ListDelete(body) => ReturnType::List(
                body.targets
                    .iter()
                    .map(previous)
                    .collect::<Result<_, _>>()?,
            ),
            _ => return Err(execution_error(msg::UNSUPPORTED_OPERATION)),
        };
        let action = self
            .execute_operation(context)?
            .ok_or_else(|| execution_error(msg::LOCAL_TIMESTAMP_NOT_ADVANCED))?;
        Ok(LocalOperationOutcome::new(result, action))
    }

    fn apply_remote(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<Option<Self::Rollback>, DatatypeError> {
        self.execute_operation(context)
    }

    fn apply_rollback(&mut self, action: Self::Rollback) -> Result<(), DatatypeError> {
        match action.change {
            ListChange::Insert { first, count } => self.nodes.unlink_batch_from_id(&first, count),
            ListChange::Replace(previous) => {
                // Undo tentative approvals in stack order, including within a batch.
                for (id, mut node) in previous.into_iter().rev() {
                    self.nodes
                        .swap_node(&id, &mut node, EditDirection::Rollback);
                }
            }
        }
        self.live_count = action.previous_live_count;
        self.logical_bytes = action.previous_bytes;
        Ok(())
    }
}

fn execution_error(message: &str) -> DatatypeError {
    InternalReason::ExecuteOperation(message.into()).into_error()
}

#[cfg(test)]
#[path = "tests/list_crdt.rs"]
mod tests;
