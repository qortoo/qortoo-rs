//! Codec dispatch for a Counter or Variable payload or a single Map or List block.
macro_rules! encode_payload {
    ($codec:expr, $value:expr) => {{
        use $crate::{SnapshotCodecKind, SnapshotErrorReason};
        match $codec {
            #[cfg(feature = "snapshot-bitcode")]
            SnapshotCodecKind::Bitcode => Ok::<_, SnapshotErrorReason>(bitcode::encode($value)),
            #[cfg(feature = "snapshot-postcard")]
            SnapshotCodecKind::Postcard => {
                postcard::to_allocvec($value).map_err(|_| SnapshotErrorReason::Invalid)
            }
        }
    }};
}

macro_rules! decode_payload {
    ($codec:expr, $bytes:expr) => {{
        use $crate::{SnapshotCodecKind, SnapshotErrorReason};
        match $codec {
            #[cfg(feature = "snapshot-bitcode")]
            SnapshotCodecKind::Bitcode => {
                bitcode::decode($bytes).map_err(|_| SnapshotErrorReason::Invalid)
            }
            #[cfg(feature = "snapshot-postcard")]
            SnapshotCodecKind::Postcard => postcard::take_from_bytes($bytes)
                .map_err(|_| SnapshotErrorReason::Invalid)
                .and_then(|(value, rest)| {
                    if rest.is_empty() {
                        Ok(value)
                    } else {
                        Err(SnapshotErrorReason::Invalid)
                    }
                }),
        }
    }};
}

pub(super) use decode_payload;
pub(super) use encode_payload;
