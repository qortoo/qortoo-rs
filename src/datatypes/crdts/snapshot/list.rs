use super::{
    SnapshotCodec, SnapshotHead, SnapshotResult,
    cuid_table::{read_cuid_table, write_cuid_table},
    payload::{decode_payload, encode_payload},
    wire::{read_size, take_bytes, write_size},
};
use crate::{
    SnapshotCodecKind, SnapshotErrorReason,
    datatypes::crdts::{list_crdt::ListCrdt, timed_node::TimedNode},
    types::{element_id::ElementId, timestamp::Timestamp, uid::Cuid},
    utils::json::JsonBytes,
};

#[cfg_attr(feature = "snapshot-bitcode", derive(bitcode::Encode, bitcode::Decode))]
#[cfg_attr(
    feature = "snapshot-postcard",
    derive(serde::Serialize, serde::Deserialize)
)]
#[derive(Default, PartialEq, Eq)]
struct SnapshotListRow<'a> {
    lamport: u64,
    cuid_index: u32,
    ordinal: u32,
    current_lamport: u64,
    current_cuid_index: u32,
    #[cfg_attr(feature = "snapshot-postcard", serde(borrow))]
    value: Option<&'a str>,
    tombstone_sseq: Option<u64>,
}

type SnapshotListBlock<'a> = [SnapshotListRow<'a>; 32];

impl SnapshotCodec for ListCrdt {
    const KIND: u8 = 4;

    fn encode_raw(&self, codec: SnapshotCodecKind) -> SnapshotResult<Vec<u8>> {
        let mut raw = Vec::new();
        let nodes = self.nodes();
        write_size(&mut raw, nodes.len())?;
        let cuids = nodes
            .iter()
            .flat_map(|(id, node)| [id.timestamp().cuid(), node.ts.cuid()]);
        let indices = write_cuid_table(cuids, &mut raw)?;
        let mut entries = nodes.iter();
        for _ in 0..nodes.len().div_ceil(32) {
            let mut block: SnapshotListBlock = Default::default();
            for (row, (id, node)) in block.iter_mut().zip(&mut entries) {
                *row = SnapshotListRow {
                    lamport: id.timestamp().lamport(),
                    cuid_index: indices[&id.timestamp().cuid().to_bytes()],
                    ordinal: id.ordinal(),
                    current_lamport: node.ts.lamport(),
                    current_cuid_index: indices[&node.ts.cuid().to_bytes()],
                    value: node.v.as_ref().map(JsonBytes::as_str),
                    tombstone_sseq: node.tombstone_sseq,
                };
            }
            let bytes = encode_payload!(codec, &block)?;
            write_size(&mut raw, bytes.len())?;
            raw.extend(bytes);
        }
        Ok(raw)
    }

    fn decode_raw(
        codec: SnapshotCodecKind,
        raw: &[u8],
        head: Option<SnapshotHead>,
    ) -> SnapshotResult<Self> {
        let mut cursor = raw;
        let count = read_size(&mut cursor)?;
        if head.is_some_and(|h| (h.sseq == 0) != (h.lamport == 0) || (h.sseq == 0 && count != 0)) {
            return Err(SnapshotErrorReason::Invalid);
        }
        let cuids = read_cuid_table(
            &mut cursor,
            count.checked_mul(2).ok_or(SnapshotErrorReason::Invalid)?,
        )?;
        let mut state = Self::default();
        for start in (0..count).step_by(32) {
            let len = read_size(&mut cursor)?;
            let bytes = take_bytes(&mut cursor, len)?;
            let block: SnapshotListBlock = decode_payload!(codec, bytes)?;
            for (i, row) in block.into_iter().enumerate() {
                if i >= count - start {
                    if row != SnapshotListRow::default() {
                        return Err(SnapshotErrorReason::Invalid);
                    }
                    continue;
                }
                row.append_to(&mut state, &cuids, head)?;
            }
        }
        if !cursor.is_empty() {
            return Err(SnapshotErrorReason::Invalid);
        }
        Ok(state)
    }
}

impl SnapshotListRow<'_> {
    fn append_to(
        self,
        state: &mut ListCrdt,
        cuids: &[Cuid],
        head: Option<SnapshotHead>,
    ) -> SnapshotResult<()> {
        let creator = cuids
            .get(self.cuid_index as usize)
            .ok_or(SnapshotErrorReason::Invalid)?;
        // Only the initial live value shares the insertion timestamp.
        if self.lamport == 0
            || self.lamport > self.current_lamport
            || (self.lamport == self.current_lamport
                && (self.cuid_index != self.current_cuid_index || self.value.is_none()))
        {
            return Err(SnapshotErrorReason::Invalid);
        }
        let id = ElementId::new(&Timestamp::new(self.lamport, creator), self.ordinal);
        let node = TimedNode::decode_snapshot_node(
            self.current_lamport,
            self.current_cuid_index,
            self.value,
            self.tombstone_sseq,
            cuids,
            head,
        )?;
        state.append_snapshot_entry(id, node)
    }
}

#[cfg(test)]
#[path = "tests/list.rs"]
mod tests;
