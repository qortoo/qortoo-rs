use std::collections::{BTreeMap, BTreeSet, btree_map::Entry::Vacant};

use super::{SnapshotResult, wire::take_bytes};
use crate::{SnapshotErrorReason, types::uid::Cuid};

pub(super) fn write_cuid_table<'a>(
    cuids: impl Iterator<Item = &'a Cuid>,
    raw: &mut Vec<u8>,
) -> SnapshotResult<BTreeMap<[u8; 16], u32>> {
    let mut indices = BTreeMap::new();
    let mut table = Vec::new();
    for cuid in cuids {
        let cuid_bytes = cuid.to_bytes();
        if let Vacant(entry) = indices.entry(cuid_bytes) {
            let index = u32::try_from(table.len()).map_err(|_| SnapshotErrorReason::Invalid)?;
            entry.insert(index);
            table.push(cuid_bytes);
        }
    }
    raw.extend_from_slice(
        &u32::try_from(table.len())
            .map_err(|_| SnapshotErrorReason::Invalid)?
            .to_le_bytes(),
    );
    for cuid_bytes in table {
        raw.extend_from_slice(&cuid_bytes);
    }
    Ok(indices)
}

pub(super) fn read_cuid_table(cursor: &mut &[u8], max_cuids: usize) -> SnapshotResult<Vec<Cuid>> {
    let cuid_count = u32::from_le_bytes(take_bytes(cursor, 4)?.try_into().unwrap()) as usize;
    if cuid_count > max_cuids {
        return Err(SnapshotErrorReason::Invalid);
    }
    let table = take_bytes(
        cursor,
        cuid_count
            .checked_mul(16)
            .ok_or(SnapshotErrorReason::Invalid)?,
    )?;
    let mut seen = BTreeSet::new();
    let mut cuids = Vec::new();
    cuids
        .try_reserve_exact(cuid_count)
        .map_err(|_| SnapshotErrorReason::ResourceExhausted)?;
    for cuid_bytes in table.as_chunks::<16>().0 {
        let cuid = Cuid::from_bytes(cuid_bytes).map_err(|_| SnapshotErrorReason::Invalid)?;
        if !seen.insert(cuid.clone()) {
            return Err(SnapshotErrorReason::Invalid);
        }
        cuids.push(cuid);
    }
    Ok(cuids)
}
