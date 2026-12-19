#[cfg(feature = "snapshot-zstd")]
mod compression;
mod counter;
mod cuid_table;
mod list;
mod map;
mod payload;
mod timed_node;
mod variable;
mod wire;

#[cfg(test)]
mod tests;

use super::SnapshotHead;
use crate::{
    SnapshotCodecKind, SnapshotErrorReason, SnapshotLimits, SnapshotWriteOptions,
    defaults::SNAPSHOT_MAX_ZSTD_WINDOW_LOG as WINDOW_LOG,
};

type SnapshotResult<T> = Result<T, SnapshotErrorReason>;

fn buffer_with_capacity(size: usize) -> SnapshotResult<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| SnapshotErrorReason::ResourceExhausted)?;
    Ok(bytes)
}

/// Converts a concrete CRDT state to and from its snapshot representation.
/// Decoding validates a complete candidate before the caller replaces current state.
pub(super) trait SnapshotCodec: Sized {
    const KIND: u8;
    fn encode_raw(&self, codec: SnapshotCodecKind) -> SnapshotResult<Vec<u8>>;

    fn decode_raw(
        codec: SnapshotCodecKind,
        raw: &[u8],
        head: Option<SnapshotHead>,
    ) -> SnapshotResult<Self>;

    fn encode_snapshot(
        &self,
        options: SnapshotWriteOptions,
        limits: SnapshotLimits,
    ) -> SnapshotResult<Box<[u8]>> {
        let raw = self.encode_raw(options.codec)?;
        wire::encode_frame(Self::KIND, options, &raw, limits, WINDOW_LOG)
    }

    /// `head` carries the server metadata when installing a subscription snapshot.
    fn decode_snapshot(
        snapshot: &[u8],
        limits: SnapshotLimits,
        head: Option<SnapshotHead>,
    ) -> SnapshotResult<Self> {
        let (codec, raw) = wire::decode_frame(snapshot, Self::KIND, limits, WINDOW_LOG)?;
        Self::decode_raw(codec, &raw, head)
    }
}
