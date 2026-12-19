use super::{
    SnapshotCodec, SnapshotHead, SnapshotResult,
    payload::{decode_payload, encode_payload},
};
use crate::{SnapshotCodecKind, datatypes::crdts::counter_crdt::CounterCrdt};

impl SnapshotCodec for CounterCrdt {
    const KIND: u8 = 1;

    fn encode_raw(&self, codec: SnapshotCodecKind) -> SnapshotResult<Vec<u8>> {
        let dto = SnapshotCounter { value: self.value };
        encode_payload!(codec, &dto)
    }

    fn decode_raw(
        codec: SnapshotCodecKind,
        raw: &[u8],
        _head: Option<SnapshotHead>,
    ) -> SnapshotResult<Self> {
        let dto: SnapshotCounter = decode_payload!(codec, raw)?;
        Ok(CounterCrdt { value: dto.value })
    }
}

#[cfg_attr(feature = "snapshot-bitcode", derive(bitcode::Encode, bitcode::Decode))]
#[cfg_attr(
    feature = "snapshot-postcard",
    derive(serde::Serialize, serde::Deserialize)
)]
pub(super) struct SnapshotCounter {
    pub(super) value: i64,
}
