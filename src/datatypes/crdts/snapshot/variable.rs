use super::{
    SnapshotCodec, SnapshotHead, SnapshotResult,
    payload::{decode_payload, encode_payload},
};
use crate::{
    SnapshotCodecKind, SnapshotErrorReason,
    datatypes::crdts::variable_crdt::VariableCrdt,
    types::{timestamp::Timestamp, uid::Cuid},
};

impl SnapshotCodec for VariableCrdt {
    const KIND: u8 = 2;

    fn encode_raw(&self, codec: SnapshotCodecKind) -> SnapshotResult<Vec<u8>> {
        let dto = SnapshotVariable {
            lamport: self.timestamp().lamport(),
            cuid: self.timestamp().cuid().to_bytes(),
            value: self.validate_state().ok_or(SnapshotErrorReason::Invalid)?,
        };
        encode_payload!(codec, &dto)
    }

    fn decode_raw(
        codec: SnapshotCodecKind,
        raw: &[u8],
        _head: Option<SnapshotHead>,
    ) -> SnapshotResult<Self> {
        let dto: SnapshotVariable = decode_payload!(codec, raw)?;
        let ts = Timestamp::new(
            dto.lamport,
            &Cuid::from_bytes(&dto.cuid).map_err(|_| SnapshotErrorReason::Invalid)?,
        );
        let candidate = VariableCrdt::new(
            dto.value
                .as_bytes()
                .try_into()
                .map_err(|_| SnapshotErrorReason::Invalid)?,
            &ts,
        );
        candidate
            .validate_state()
            .ok_or(SnapshotErrorReason::Invalid)?;
        Ok(candidate)
    }
}

#[cfg_attr(feature = "snapshot-bitcode", derive(bitcode::Encode, bitcode::Decode))]
#[cfg_attr(
    feature = "snapshot-postcard",
    derive(serde::Serialize, serde::Deserialize)
)]
pub(super) struct SnapshotVariable<'a> {
    pub(super) lamport: u64,
    pub(super) cuid: [u8; 16],
    pub(super) value: &'a str,
}
