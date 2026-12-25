use std::fmt::{Debug, Formatter};

use crate::{
    DatatypeError, QValue,
    errors::{datatypes::InternalReason, messages::datatype as msg},
    types::timestamp::Timestamp,
};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct TimedNode {
    pub(super) ts: Timestamp,
    pub(super) v: Option<QValue>,
    // Verified deletion sequence. Map tracks the winning deletion, while
    // List retains the highest accepted sequence for a permanently deleted ID.
    pub(super) sseq: Option<u64>,
}

impl TimedNode {
    /// Fixed logical bytes per live node or tombstone, excluding JSON and identity.
    /// The state tag and approval flag each cost one byte. Reserving the deletion
    /// sequence up front keeps the size unchanged when the server acknowledges it.
    pub(super) const METADATA_BYTES: u64 =
        Timestamp::LOGICAL_BYTES + 1 + 1 + size_of::<u64>() as u64;

    pub(super) fn live(ts: Timestamp, value: QValue) -> Self {
        Self {
            ts,
            v: Some(value),
            sseq: None,
        }
    }

    pub(super) fn tombstone(ts: Timestamp, sseq: Option<u64>) -> Self {
        Self { ts, v: None, sseq }
    }

    pub(super) fn shared_value(&self) -> Option<QValue> {
        self.v.clone()
    }

    pub(super) fn value_len(&self) -> usize {
        self.v.as_ref().map_or(0, |value| value.len())
    }

    pub(super) fn try_set_tombstone_sseq(&mut self, ts: &Timestamp, sseq: u64) -> bool {
        if self.v.is_none() && self.ts == *ts && self.sseq.is_none() {
            self.sseq = Some(sseq);
            return true;
        }
        false
    }

    pub(super) fn matches_tombstone_sseq(&self, sseq: u64) -> bool {
        self.sseq == Some(sseq)
    }

    pub(super) fn validate_local_timestamp(&self, ts: &Timestamp) -> Result<(), DatatypeError> {
        if ts <= &self.ts {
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
            .field("sseq", &self.sseq)
            .finish()
    }
}
