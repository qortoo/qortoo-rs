use std::{
    collections::{HashMap, hash_map::Entry},
    fmt::{Debug, Display, Formatter},
    sync::Arc,
};

use super::{
    GarbageCollect, LocalOperationOutcome, OperationExecutor,
    garbage_collector::{EditDirection, GarbageCollector},
    timed_node::TimedNode,
};
use crate::{
    DatatypeError, QValue,
    datatypes::common::ReturnType,
    errors::{datatypes::InternalReason, messages::datatype as msg},
    operations::{Operation, body::OperationBody},
    types::{operation_context::OperationContext, timestamp::Timestamp, uid::Cuid},
};

#[derive(Default)]
#[cfg_attr(test, derive(Clone))]
pub struct MapCrdt {
    pub(super) entries: HashMap<Arc<str>, TimedNode>,
    pub(super) live_count: usize,
    pub(super) tombstone_count: usize,
    pub(super) tombstone_bytes: u64,
    logical_bytes: u64,
    gc: GarbageCollector<Arc<str>>,
}

// The candidate index depends on local edit history and is rebuilt on snapshot restore.
impl PartialEq for MapCrdt {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
            && self.live_count == other.live_count
            && self.tombstone_count == other.tombstone_count
            && self.tombstone_bytes == other.tombstone_bytes
            && self.logical_bytes == other.logical_bytes
    }
}

impl Eq for MapCrdt {}

#[derive(PartialEq, Eq)]
pub(crate) struct MapRollbackAction {
    key: Arc<str>,
    previous: Option<TimedNode>,
}

impl Debug for MapRollbackAction {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MapRollbackAction")
            .field("key_size", &self.key.len())
            .field("previous", &self.previous)
            .finish()
    }
}

impl MapCrdt {
    /// Node metadata and the UTF-8 key length field, excluding key and JSON bytes.
    const ENTRY_METADATA_BYTES: u64 = TimedNode::METADATA_BYTES + size_of::<u64>() as u64;

    pub(crate) fn len(&self) -> usize {
        self.live_count
    }

    pub(super) fn logical_state_bytes(&self) -> u64 {
        self.logical_bytes
    }

    pub(crate) fn contains_key(&self, key: &str) -> bool {
        self.entries.get(key).is_some_and(|entry| entry.v.is_some())
    }

    pub(crate) fn shared_live_entries(&self) -> Vec<(Arc<str>, QValue)> {
        let mut entries = Vec::with_capacity(self.live_count);
        entries.extend(
            self.entries
                .iter()
                .filter_map(|(key, entry)| entry.shared_value().map(|value| (key.clone(), value))),
        );
        entries
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.live_count == 0
    }

    pub fn shared_value(&self, key: &str) -> Option<QValue> {
        self.entries.get(key).and_then(TimedNode::shared_value)
    }

    pub(super) fn replace(
        &mut self,
        key: Arc<str>,
        next: Option<TimedNode>,
    ) -> Result<Option<TimedNode>, DatatypeError> {
        self.replace_entry(key, next, EditDirection::Apply)
    }

    fn replace_entry(
        &mut self,
        key: Arc<str>,
        next: Option<TimedNode>,
        change: EditDirection,
    ) -> Result<Option<TimedNode>, DatatypeError> {
        let slot = self.entries.entry(key);
        let previous = match &slot {
            Entry::Occupied(slot) => Some(slot.get()),
            Entry::Vacant(_) => None,
        };
        let previous_bytes = Self::entry_logical_bytes(slot.key(), previous)?;
        let next_bytes = Self::entry_logical_bytes(slot.key(), next.as_ref())?;
        let logical_bytes = self
            .logical_bytes
            .checked_sub(previous_bytes)
            .and_then(|remaining| remaining.checked_add(next_bytes))
            .ok_or_else(|| execution_error(msg::STATE_SIZE_OVERFLOW))?;

        // Tombstone bytes are a subset of the checked total before and after replacement.
        if let Some(entry) = previous {
            if entry.v.is_some() {
                self.live_count -= 1;
            } else {
                self.tombstone_count -= 1;
                self.tombstone_bytes -= previous_bytes;
            }
        }
        if let Some(entry) = &next {
            if entry.v.is_some() {
                self.live_count += 1;
            } else {
                self.tombstone_count += 1;
                self.tombstone_bytes += next_bytes;
            }
        }
        self.gc.track(
            slot.key(),
            previous.and_then(|e| e.sseq),
            next.as_ref().and_then(|e| e.sseq),
            change,
        );
        self.logical_bytes = logical_bytes;

        Ok(match (slot, next) {
            (Entry::Occupied(mut slot), Some(entry)) => Some(slot.insert(entry)),
            (Entry::Occupied(slot), None) => Some(slot.remove()),
            (Entry::Vacant(slot), Some(entry)) => {
                slot.insert(entry);
                None
            }
            (Entry::Vacant(_), None) => None,
        })
    }

    fn entry_logical_bytes(key: &str, entry: Option<&TimedNode>) -> Result<u64, DatatypeError> {
        let Some(entry) = entry else {
            return Ok(0);
        };
        Self::ENTRY_METADATA_BYTES
            .checked_add(key.len() as u64)
            .and_then(|bytes| bytes.checked_add(entry.value_len() as u64))
            .ok_or_else(|| execution_error(msg::STATE_SIZE_OVERFLOW))
    }

    #[cfg(test)]
    pub(crate) fn tombstone_sseq(&self, key: &str) -> Option<u64> {
        self.entries.get(key)?.sseq
    }

    fn put(
        &mut self,
        key: Arc<str>,
        value: QValue,
        ts: &Timestamp,
    ) -> Result<Option<TimedNode>, DatatypeError> {
        self.replace(key, Some(TimedNode::live(ts.clone(), value)))
    }

    fn remove(
        &mut self,
        key: Arc<str>,
        ts: &Timestamp,
        tombstone_sseq: Option<u64>,
    ) -> Result<Option<TimedNode>, DatatypeError> {
        self.replace(key, Some(TimedNode::tombstone(ts.clone(), tombstone_sseq)))
    }
}

impl OperationExecutor for MapCrdt {
    type Rollback = MapRollbackAction;

    fn apply_local(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<LocalOperationOutcome<Self::Rollback>, DatatypeError> {
        let (key, value) = context.map_input()?;
        let current = self.entries.get(key);
        if value.is_none() && current.is_none_or(|entry| entry.v.is_none()) {
            return Ok(LocalOperationOutcome::NoOp {
                return_value: ReturnType::Map(None),
            });
        }
        if let Some(entry) = current {
            entry.validate_local_timestamp(context.timestamp())?;
        }
        let previous = match value {
            Some(value) => self.put(key.clone(), value.clone(), context.timestamp()),
            None => self.remove(key.clone(), context.timestamp(), None),
        }?;
        let previous_value = previous.as_ref().and_then(TimedNode::shared_value);
        Ok(LocalOperationOutcome::new(
            ReturnType::Map(previous_value),
            MapRollbackAction {
                key: key.clone(),
                previous,
            },
        ))
    }

    fn apply_remote(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<Option<Self::Rollback>, DatatypeError> {
        let (key, value) = context.map_input()?;
        if let Some(entry) = self.entries.get(key) {
            if !context.should_apply_lww(
                &entry.ts,
                entry.v.as_deref(),
                value.map(std::ops::Deref::deref),
            )? {
                return Ok(None);
            }
        }
        let previous = match value {
            Some(value) => self.put(key.clone(), value.clone(), context.timestamp()),
            None => self.remove(key.clone(), context.timestamp(), context.sseq),
        }?;
        Ok(Some(MapRollbackAction {
            key: key.clone(),
            previous,
        }))
    }

    fn apply_rollback(&mut self, action: Self::Rollback) -> Result<(), DatatypeError> {
        self.replace_entry(action.key, action.previous, EditDirection::Rollback)?;
        Ok(())
    }
}

impl GarbageCollect for MapCrdt {
    fn mark_tombstones_for_gc(&mut self, writer: &Cuid, op: &Operation, sseq: u64) {
        if let OperationBody::MapRemove(body) = &op.body
            && let Entry::Occupied(mut entry) = self.entries.entry(body.key.clone())
            && entry
                .get_mut()
                .try_set_tombstone_sseq(&Timestamp::new(op.lamport, writer), sseq)
        {
            self.gc.bury(sseq, entry.key().clone());
        }
    }

    fn collect_tombstones(&mut self, safe_sseq: u64) {
        let mut removed_count = 0;
        let mut removed_bytes = 0;
        while let Some((seq, keys)) = self.gc.sweep(safe_sseq) {
            for key in keys {
                if let Entry::Occupied(slot) = self.entries.entry(key)
                    && slot.get().matches_tombstone_sseq(seq)
                {
                    removed_bytes += Self::entry_logical_bytes(slot.key(), Some(slot.get()))
                        .expect("the removed entry is already accounted for");
                    slot.remove();
                    removed_count += 1;
                }
            }
        }
        self.tombstone_count -= removed_count;
        self.tombstone_bytes -= removed_bytes;
        self.logical_bytes -= removed_bytes;
    }
}

fn execution_error(message: &str) -> DatatypeError {
    InternalReason::ExecuteOperation(message.into()).into_error()
}

impl Debug for MapCrdt {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MapCrdt")
            .field("live_count", &self.live_count)
            .field("tombstone_count", &self.tombstone_count)
            .field("tombstone_bytes", &self.tombstone_bytes)
            .finish()
    }
}

impl Display for MapCrdt {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "(live:{}, tombstones:{}, tombstone_bytes:{})",
            self.live_count, self.tombstone_count, self.tombstone_bytes
        )
    }
}

#[cfg(test)]
#[path = "tests/map_crdt.rs"]
mod tests;
