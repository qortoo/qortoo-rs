use std::{
    collections::{HashMap, hash_map::Entry},
    fmt::{Debug, Display, Formatter},
    sync::Arc,
};

use super::{LocalOperationOutcome, RollbackAction, crdt::GarbageCollect, timed_node::TimedNode};
use crate::{
    DatatypeError,
    datatypes::common::ReturnType,
    errors::{datatypes::InternalReason, messages::datatype as msg},
    operations::transaction::Transaction,
    types::{operation_context::OperationContext, timestamp::Timestamp},
};

#[derive(Default, PartialEq, Eq)]
#[cfg_attr(test, derive(Clone))]
pub struct MapCrdt {
    pub(super) entries: HashMap<Arc<str>, TimedNode>,
    pub(super) live_count: usize,
    pub(super) tombstone_count: usize,
    pub(super) tombstone_bytes: u64,
    logical_bytes: u64,
}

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
    pub(crate) fn len(&self) -> usize {
        self.live_count
    }

    pub(super) fn logical_state_bytes(&self) -> u64 {
        self.logical_bytes
    }

    pub(crate) fn contains_key(&self, key: &str) -> bool {
        self.entries.get(key).is_some_and(|entry| entry.v.is_some())
    }

    pub(crate) fn shared_live_entries(&self) -> Vec<(Arc<str>, Arc<[u8]>)> {
        let mut entries = Vec::with_capacity(self.live_count);
        entries.extend(
            self.entries.iter().filter_map(|(key, entry)| {
                entry.v.as_ref().map(|value| (key.clone(), value.clone()))
            }),
        );
        entries
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.live_count == 0
    }

    pub fn shared_value(&self, key: &str) -> Option<Arc<[u8]>> {
        self.entries.get(key).and_then(|entry| entry.v.clone())
    }

    pub(super) fn replace(
        &mut self,
        key: Arc<str>,
        next: Option<TimedNode>,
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
        entry
            .logical_bytes()
            .and_then(|bytes| bytes.checked_add(key.len() as u64))
            .ok_or_else(|| execution_error(msg::STATE_SIZE_OVERFLOW))
    }

    pub(crate) fn execute_local_operation(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<LocalOperationOutcome, DatatypeError> {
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
        let previous_value = previous.as_ref().and_then(|entry| entry.v.clone());
        Ok(LocalOperationOutcome::new(
            ReturnType::Map(previous_value),
            RollbackAction::Map(MapRollbackAction {
                key: key.clone(),
                previous,
            }),
        ))
    }

    pub(crate) fn execute_remote_operation(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<Option<RollbackAction>, DatatypeError> {
        let (key, value) = context.map_input()?;
        if let Some(entry) = self.entries.get(key) {
            if !context.should_apply_lww(&entry.ts, entry.v.as_deref(), value.map(AsRef::as_ref))? {
                return Ok(None);
            }
        }
        let previous = match value {
            Some(value) => self.put(key.clone(), value.clone(), context.timestamp()),
            None => self.remove(key.clone(), context.timestamp(), context.sseq),
        }?;
        Ok(Some(RollbackAction::Map(MapRollbackAction {
            key: key.clone(),
            previous,
        })))
    }

    #[cfg(test)]
    pub(crate) fn tombstone_sseq(&self, key: &str) -> Option<u64> {
        self.entries.get(key)?.tombstone_sseq
    }

    fn put(
        &mut self,
        key: Arc<str>,
        value: Arc<[u8]>,
        timestamp: &Timestamp,
    ) -> Result<Option<TimedNode>, DatatypeError> {
        self.replace(
            key,
            Some(TimedNode {
                ts: timestamp.clone(),
                v: Some(value),
                tombstone_sseq: None,
            }),
        )
    }

    fn remove(
        &mut self,
        key: Arc<str>,
        timestamp: &Timestamp,
        tombstone_sseq: Option<u64>,
    ) -> Result<Option<TimedNode>, DatatypeError> {
        self.replace(
            key,
            Some(TimedNode {
                ts: timestamp.clone(),
                v: None,
                tombstone_sseq,
            }),
        )
    }

    pub(crate) fn apply_rollback_action(
        &mut self,
        action: MapRollbackAction,
    ) -> Result<(), DatatypeError> {
        self.replace(action.key, action.previous)?;
        Ok(())
    }
}

impl GarbageCollect for MapCrdt {
    fn acknowledge_local_tombstones(
        &mut self,
        transactions: impl Iterator<Item = (Arc<Transaction>, u64)>,
    ) {
        for (tx, accepted_sseq) in transactions {
            for op in tx.iter() {
                if let Some(key) = op.tombstone_key()
                    && let Some(entry) = self.entries.get_mut(key)
                {
                    entry.acknowledge_remove(&Timestamp::new(op.lamport, &tx.cuid), accepted_sseq);
                }
            }
        }
    }

    fn collect_tombstones(&mut self, safe_sseq: u64) {
        if self.tombstone_count == 0 || safe_sseq == 0 {
            return;
        }
        let mut removed_count = 0;
        let mut removed_bytes = 0;
        self.entries.retain(|key, entry| {
            if entry.v.is_some() || entry.tombstone_sseq.is_none_or(|seq| seq > safe_sseq) {
                return true;
            }
            removed_count += 1;
            removed_bytes += Self::entry_logical_bytes(key, Some(entry))
                .expect("the removed entry is already accounted for");
            false
        });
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
mod tests {
    use super::*;

    #[test]
    fn can_share_map_operation_keys_and_values_with_new_entries() {
        use crate::{operations::Operation, types::uid::Cuid};

        let mut map = MapCrdt::default();
        let cuid = Cuid::new();
        let key: Arc<str> = "live".into();
        let value: Arc<[u8]> = b"null".as_slice().into();
        let mut put = Operation::new_map_put(key.clone(), value.clone());
        put.set_lamport(1);
        let cloned_put = put.clone();
        let context = OperationContext::try_new(&cloned_put, &cuid, Some(1)).unwrap();
        map.execute_remote_operation(&context).unwrap();

        let (stored_key, entry) = map.entries.get_key_value("live").unwrap();
        assert!(Arc::ptr_eq(&key, stored_key));
        assert!(Arc::ptr_eq(&value, entry.v.as_ref().unwrap()));

        let deleted_key: Arc<str> = "deleted".into();
        let mut remove = Operation::new_map_remove(deleted_key.clone());
        remove.set_lamport(2);
        let cloned_remove = remove.clone();
        let context = OperationContext::try_new(&cloned_remove, &cuid, Some(2)).unwrap();
        map.execute_remote_operation(&context).unwrap();

        let (stored_key, tombstone) = map.entries.get_key_value("deleted").unwrap();
        assert!(Arc::ptr_eq(&deleted_key, stored_key));
        assert!(tombstone.v.is_none());
        assert_eq!(tombstone.tombstone_sseq, Some(2));
    }

    #[test]
    fn can_reject_state_size_overflow_without_changing_the_map() {
        let mut map = MapCrdt {
            logical_bytes: u64::MAX,
            ..Default::default()
        };
        let before = map.clone();
        let error = map
            .put(
                "key".into(),
                b"null".as_slice().into(),
                &Timestamp::initial(),
            )
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "[E202] internal error: execute operation: logical state size exceeds its accounting range"
        );
        assert_eq!(map, before);
    }
}
