use std::{collections::BTreeMap, sync::Arc};

use super::{
    SnapshotCodec, SnapshotResult,
    cuid_table::{read_cuid_table, write_cuid_table},
    payload::{decode_payload, encode_payload},
    wire::{read_size, take_bytes, write_size},
};
use crate::{
    SnapshotCodecKind, SnapshotErrorReason,
    datatypes::crdts::{SnapshotHead, map_crdt::MapCrdt, timed_node::TimedNode},
    types::uid::Cuid,
    utils::json::JsonBytes,
};

impl SnapshotCodec for MapCrdt {
    const KIND: u8 = 3;

    fn encode_raw(&self, codec: SnapshotCodecKind) -> SnapshotResult<Vec<u8>> {
        let mut entries: Vec<_> = self.entries.iter().collect();
        entries.sort_unstable_by_key(|(key, _)| *key);
        let mut raw = Vec::new();
        write_size(&mut raw, entries.len())?;
        let cuid_indices =
            write_cuid_table(entries.iter().map(|(_, node)| node.ts.cuid()), &mut raw)?;
        Self::write_map_blocks(&entries, codec, &cuid_indices, &mut raw)?;
        Ok(raw)
    }

    fn decode_raw(
        codec: SnapshotCodecKind,
        raw: &[u8],
        head: Option<SnapshotHead>,
    ) -> SnapshotResult<Self> {
        let mut cursor = raw;
        let count = read_size(&mut cursor)?;
        if head.is_some_and(|h| h.sseq == 0 && (count != 0 || h.lamport != 0)) {
            return Err(SnapshotErrorReason::Invalid);
        }
        let cuids = read_cuid_table(&mut cursor, count)?;
        let state = Self::read_map_blocks(&mut cursor, codec, count, &cuids, head)?;
        if !cursor.is_empty() {
            return Err(SnapshotErrorReason::Invalid);
        }
        Ok(state)
    }
}

#[cfg_attr(feature = "snapshot-bitcode", derive(bitcode::Encode, bitcode::Decode))]
#[cfg_attr(
    feature = "snapshot-postcard",
    derive(serde::Serialize, serde::Deserialize)
)]
#[derive(Clone, PartialEq, Eq)]
pub(super) struct SnapshotMapRow<'a> {
    pub(super) key: &'a str,
    pub(super) lamport: u64,
    pub(super) cuid_index: u32,
    #[cfg_attr(feature = "snapshot-postcard", serde(borrow))]
    pub(super) value: Option<&'a str>,
    pub(super) tombstone_sseq: Option<u64>,
}

pub(super) type SnapshotMapBlock<'a> = [SnapshotMapRow<'a>; 32];

pub(super) fn padding() -> SnapshotMapRow<'static> {
    SnapshotMapRow {
        key: "",
        lamport: 0,
        cuid_index: 0,
        value: None,
        tombstone_sseq: None,
    }
}

impl MapCrdt {
    fn write_map_blocks(
        entries: &[(&Arc<str>, &TimedNode)],
        codec: SnapshotCodecKind,
        cuid_indices: &BTreeMap<[u8; 16], u32>,
        raw: &mut Vec<u8>,
    ) -> SnapshotResult<()> {
        let mut entries = entries.iter();
        loop {
            let mut block: SnapshotMapBlock = std::array::from_fn(|_| padding());
            let mut used = 0;
            for row in &mut block {
                let Some((key, entry)) = entries.next() else {
                    break;
                };
                *row = SnapshotMapRow {
                    key,
                    lamport: entry.ts.lamport(),
                    cuid_index: cuid_indices[&entry.ts.cuid().to_bytes()],
                    tombstone_sseq: entry.tombstone_sseq,
                    value: entry.v.as_ref().map(JsonBytes::as_str),
                };
                used += 1;
            }
            if used == 0 {
                break;
            }
            let bytes = encode_payload!(codec, &block)?;
            write_size(raw, bytes.len())?;
            raw.extend(bytes);
        }
        Ok(())
    }

    fn read_map_blocks(
        cursor: &mut &[u8],
        codec: SnapshotCodecKind,
        count: usize,
        cuids: &[Cuid],
        head: Option<SnapshotHead>,
    ) -> SnapshotResult<Self> {
        let mut state = Self::default();
        let mut previous: Option<Arc<str>> = None;
        let blocks = count.div_ceil(32);
        for i in 0..blocks {
            let len = read_size(cursor)?;
            let bytes = take_bytes(cursor, len)?;
            let block: SnapshotMapBlock = decode_payload!(codec, bytes)?;
            let used = (count - i * 32).min(32);
            for (j, row) in block.into_iter().enumerate() {
                if j >= used {
                    if row != padding() {
                        return Err(SnapshotErrorReason::Invalid);
                    }
                    continue;
                }
                if previous.as_deref().is_some_and(|p| p >= row.key) {
                    return Err(SnapshotErrorReason::Invalid);
                }
                let node = TimedNode::decode_snapshot_node(
                    row.lamport,
                    row.cuid_index,
                    row.value,
                    row.tombstone_sseq,
                    cuids,
                    head,
                )?;
                let key: Arc<str> = row.key.into();
                state
                    .replace(key.clone(), Some(node))
                    .map_err(|_| SnapshotErrorReason::LimitExceeded)?;
                previous = Some(key);
            }
        }
        Ok(state)
    }
}
