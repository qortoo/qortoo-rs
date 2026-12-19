//! Revision-one snapshot framing. Callers must supply limits; no product defaults live here.
use std::borrow::Cow;

#[cfg(feature = "snapshot-zstd")]
use super::compression;
use super::{SnapshotResult, buffer_with_capacity};
use crate::{
    SnapshotCodecKind, SnapshotCompression, SnapshotErrorReason, SnapshotLimits as Limits,
    SnapshotWriteOptions,
};

pub(super) const HEADER_BYTES: usize = 24;

pub(super) fn take_bytes<'a>(input: &mut &'a [u8], len: usize) -> SnapshotResult<&'a [u8]> {
    let (value, rest) = input
        .split_at_checked(len)
        .ok_or(SnapshotErrorReason::Invalid)?;
    *input = rest;
    Ok(value)
}

pub(super) fn read_size(input: &mut &[u8]) -> SnapshotResult<usize> {
    usize::try_from(u64::from_le_bytes(
        take_bytes(input, 8)?.try_into().unwrap(),
    ))
    .map_err(|_| SnapshotErrorReason::Invalid)
}

pub(super) fn write_size(out: &mut Vec<u8>, size: usize) -> SnapshotResult<()> {
    out.extend_from_slice(
        &u64::try_from(size)
            .map_err(|_| SnapshotErrorReason::Invalid)?
            .to_le_bytes(),
    );
    Ok(())
}

/// Frames an encoded payload using a supported writer policy.
pub(super) fn encode_frame(
    kind: u8,
    options: SnapshotWriteOptions,
    raw: &[u8],
    limits: Limits,
    window_log: u32,
) -> SnapshotResult<Box<[u8]>> {
    #[cfg(not(feature = "snapshot-zstd"))]
    let _ = window_log;
    if raw.len() > limits.max_raw_bytes {
        return Err(SnapshotErrorReason::LimitExceeded);
    }
    let payload = match options.compression {
        SnapshotCompression::None => Cow::Borrowed(raw),
        #[cfg(feature = "snapshot-zstd")]
        SnapshotCompression::Zstd1 => Cow::Owned(compression::encode(raw, window_log)?),
    };
    let frame_len = HEADER_BYTES
        .checked_add(payload.len())
        .ok_or(SnapshotErrorReason::LimitExceeded)?;
    if frame_len > limits.max_frame_bytes {
        return Err(SnapshotErrorReason::LimitExceeded);
    }
    let mut out = buffer_with_capacity(frame_len)?;
    out.extend_from_slice(b"QTSN");
    out.extend_from_slice(&[1, kind, options.codec.id(), options.compression.id()]);
    write_size(&mut out, payload.len())?;
    write_size(&mut out, raw.len())?;
    out.extend_from_slice(&payload);
    Ok(out.into_boxed_slice())
}

pub(super) fn decode_frame(
    input: &[u8],
    kind: u8,
    limits: Limits,
    window_log: u32,
) -> SnapshotResult<(SnapshotCodecKind, Cow<'_, [u8]>)> {
    #[cfg(not(feature = "snapshot-zstd"))]
    let _ = window_log;
    if input.len() > limits.max_frame_bytes {
        return Err(SnapshotErrorReason::LimitExceeded);
    }
    let mut cursor = input;
    let header = take_bytes(&mut cursor, HEADER_BYTES)?;
    if &header[..4] != b"QTSN" {
        return Err(SnapshotErrorReason::Invalid);
    }
    if header[4] != 1 || !(1..=4).contains(&header[5]) {
        return Err(SnapshotErrorReason::Unsupported);
    }
    if header[5] != kind {
        return Err(SnapshotErrorReason::Invalid);
    }
    let codec = SnapshotCodecKind::from_id(header[6]).ok_or(SnapshotErrorReason::Unsupported)?;
    let compression =
        SnapshotCompression::from_id(header[7]).ok_or(SnapshotErrorReason::Unsupported)?;
    let mut lengths = &header[8..];
    let stored = read_size(&mut lengths)?;
    let raw = read_size(&mut lengths)?;
    if raw > limits.max_raw_bytes {
        return Err(SnapshotErrorReason::LimitExceeded);
    }
    if stored != cursor.len() {
        return Err(SnapshotErrorReason::Invalid);
    }
    let payload = match compression {
        SnapshotCompression::None => {
            if stored != raw {
                return Err(SnapshotErrorReason::Invalid);
            }
            Cow::Borrowed(cursor)
        }
        #[cfg(feature = "snapshot-zstd")]
        SnapshotCompression::Zstd1 => Cow::Owned(compression::decode(cursor, raw, window_log)?),
    };
    Ok((codec, payload))
}
