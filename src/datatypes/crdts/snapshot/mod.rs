#[cfg(feature = "snapshot-zstd")]
mod compression;
mod counter;
mod map;
mod variable;
mod wire;

#[cfg(test)]
mod tests;

use super::SnapshotHead;
use crate::{
    SnapshotCodecKind, SnapshotErrorReason, SnapshotLimits, SnapshotWriteOptions,
    defaults::SNAPSHOT_MAX_ZSTD_WINDOW_LOG as WINDOW_LOG,
};

fn buffer_with_capacity(size: usize) -> Result<Vec<u8>, SnapshotErrorReason> {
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
    fn encode_raw(&self, codec: SnapshotCodecKind) -> Result<Vec<u8>, SnapshotErrorReason>;

    fn encode_snapshot(
        &self,
        options: SnapshotWriteOptions,
        limits: SnapshotLimits,
    ) -> Result<Box<[u8]>, SnapshotErrorReason> {
        wire::encode_frame(
            Self::KIND,
            options,
            &self.encode_raw(options.codec)?,
            limits,
            WINDOW_LOG,
        )
    }

    /// `head` carries the server metadata when installing a subscription snapshot.
    fn decode_snapshot(
        snapshot: &[u8],
        limits: SnapshotLimits,
        head: Option<SnapshotHead>,
    ) -> Result<Self, SnapshotErrorReason>;
}
