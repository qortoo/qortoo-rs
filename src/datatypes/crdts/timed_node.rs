use std::{
    fmt::{Debug, Formatter},
    sync::Arc,
};

use crate::{
    DatatypeError,
    errors::{datatypes::InternalReason, messages::datatype as msg},
    types::timestamp::Timestamp,
};

/// Logical metadata cost, including the reservation for GC approval.
const LOGICAL_OVERHEAD_BYTES: u64 = 42;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct TimedNode {
    pub(super) ts: Timestamp,
    pub(super) v: Option<Arc<[u8]>>,
    // Set only from verified server acceptance of this exact deletion.
    pub(super) tombstone_sseq: Option<u64>,
}

impl TimedNode {
    pub(super) fn logical_bytes(&self) -> Option<u64> {
        Self::logical_bytes_for(self.v.as_ref().map_or(0, |value| value.len()))
    }

    pub(super) fn logical_bytes_for(value_len: usize) -> Option<u64> {
        LOGICAL_OVERHEAD_BYTES.checked_add(value_len as u64)
    }

    pub(super) fn acknowledge_remove(&mut self, timestamp: &Timestamp, sseq: u64) {
        if self.v.is_none() && self.ts == *timestamp && self.tombstone_sseq.is_none() {
            self.tombstone_sseq = Some(sseq);
        }
    }

    pub(super) fn validate_local_timestamp(
        &self,
        timestamp: &Timestamp,
    ) -> Result<(), DatatypeError> {
        if timestamp <= &self.ts {
            return Err(
                InternalReason::ExecuteOperation(msg::LOCAL_TIMESTAMP_NOT_ADVANCED.into())
                    .into_error(),
            );
        }
        Ok(())
    }
}

impl Debug for TimedNode {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TimedNode")
            .field("ts", &self.ts)
            .field("v_size", &self.v.as_ref().map(|value| value.len()))
            .field("tombstone_sseq", &self.tombstone_sseq)
            .finish()
    }
}
