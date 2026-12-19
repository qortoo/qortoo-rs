use super::SnapshotResult;
use crate::{
    SnapshotErrorReason,
    datatypes::crdts::{SnapshotHead, timed_node::TimedNode},
    types::{timestamp::Timestamp, uid::Cuid},
    utils::json::JsonBytes,
};

impl TimedNode {
    pub(super) fn decode_snapshot_node(
        lamport: u64,
        cuid_index: u32,
        value: Option<&str>,
        tombstone_sseq: Option<u64>,
        cuids: &[Cuid],
        head: Option<SnapshotHead>,
    ) -> SnapshotResult<Self> {
        if lamport == 0 || head.is_some_and(|h| lamport > h.lamport) {
            return Err(SnapshotErrorReason::Invalid);
        }
        let cuid = cuids
            .get(cuid_index as usize)
            .ok_or(SnapshotErrorReason::Invalid)?;
        let ts = Timestamp::new(lamport, cuid);
        match (value, tombstone_sseq) {
            (Some(json), None) => {
                let value = JsonBytes::try_from(json.as_bytes())
                    .map_err(|_| SnapshotErrorReason::Invalid)?;
                Ok(Self::live(ts, value))
            }
            (None, None) if head.is_none() => Ok(Self::tombstone(ts, None)),
            (None, Some(seq)) if seq > 0 && head.is_none_or(|h| seq <= h.sseq) => {
                Ok(Self::tombstone(ts, Some(seq)))
            }
            _ => Err(SnapshotErrorReason::Invalid),
        }
    }
}
