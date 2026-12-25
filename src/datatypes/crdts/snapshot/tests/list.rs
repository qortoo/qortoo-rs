use super::*;
use crate::{
    DatatypeError, SnapshotCodecKind as Codec, SnapshotCompression, SnapshotLimits,
    SnapshotWriteOptions,
    datatypes::crdts::{
        Crdt,
        snapshot::{WINDOW_LOG, wire::encode_frame},
    },
};

const LIMITS: SnapshotLimits = SnapshotLimits {
    max_frame_bytes: 4096,
    max_raw_bytes: 4096,
};
const HEAD: SnapshotHead = SnapshotHead {
    sseq: 2,
    lamport: 3,
};

fn raw(codec: Codec, change: impl FnOnce(&mut SnapshotListBlock<'static>)) -> Vec<u8> {
    let mut block: SnapshotListBlock = Default::default();
    block[0] = SnapshotListRow {
        lamport: 1,
        current_lamport: 1,
        value: Some("null"),
        ..Default::default()
    };
    block[1] = SnapshotListRow {
        lamport: 1,
        ordinal: 1,
        current_lamport: 3,
        current_cuid_index: 1,
        tombstone_sseq: Some(2),
        ..Default::default()
    };
    change(&mut block);
    let mut raw = Vec::new();
    write_size(&mut raw, 2).unwrap();
    raw.extend(2u32.to_le_bytes());
    raw.extend(b"00000000000000010000000000000002");
    let bytes = encode_payload!(codec, &block).unwrap();
    write_size(&mut raw, bytes.len()).unwrap();
    raw.extend(bytes);
    raw
}

#[test]
fn can_reject_invalid_list_rows_and_frames_without_replacing_state() {
    for codec in [1, 2].into_iter().filter_map(Codec::from_id) {
        let options = SnapshotWriteOptions {
            codec,
            compression: SnapshotCompression::None,
        };
        let frame = |raw: &[u8]| encode_frame(4, options, raw, LIMITS, WINDOW_LOG).unwrap();
        let valid = raw(codec, |_| {});
        let bytes = frame(&valid);
        let original = ListCrdt::decode_snapshot(&bytes, LIMITS, Some(HEAD)).unwrap();
        let mut target = Crdt::List(original.clone());
        let mut reject = |data: &[u8], head| {
            assert!(matches!(
                target.restore_snapshot(data, LIMITS, Some(head)),
                Err(DatatypeError::SnapshotDecode(SnapshotErrorReason::Invalid))
            ));
            let Crdt::List(list) = &target else {
                unreachable!()
            };
            assert_eq!(list, &original);
        };
        for head in [
            SnapshotHead {
                sseq: 0,
                lamport: 0,
            },
            SnapshotHead { sseq: 1, ..HEAD },
            SnapshotHead { lamport: 2, ..HEAD },
        ] {
            reject(&bytes, head);
        }
        for bad in [
            raw(codec, |b| b[1].ordinal = 0),
            raw(codec, |b| b[1].lamport = 0),
            raw(codec, |b| b[1].lamport = 4),
            raw(codec, |b| b[1].cuid_index = 2),
            raw(codec, |b| b[1].current_cuid_index = 2),
            raw(codec, |b| b[0].current_cuid_index = 1),
            raw(codec, |b| b[1].current_lamport = 1),
            raw(codec, |b| b[0].value = Some("{")),
            raw(codec, |b| b[0].tombstone_sseq = Some(1)),
            raw(codec, |b| b[1].tombstone_sseq = Some(0)),
            raw(codec, |b| b[1].tombstone_sseq = None),
            raw(codec, |b| b[2].ordinal = 1),
        ] {
            reject(&frame(&bad), HEAD);
        }
        for offset in [0, 44] {
            let mut bad = valid.clone();
            bad[offset..offset + 8].fill(255);
            reject(&frame(&bad), HEAD);
        }
        let mut bad = valid.clone();
        bad.copy_within(12..28, 28);
        reject(&frame(&bad), HEAD);
        reject(&frame(&valid[..valid.len() - 1]), HEAD);
        reject(&frame(&[valid.as_slice(), &[0]].concat()), HEAD);
        let limits = SnapshotLimits {
            max_frame_bytes: bytes.len() - 1,
            ..LIMITS
        };
        assert!(matches!(
            target.restore_snapshot(&bytes, limits, None),
            Err(DatatypeError::SnapshotDecode(
                SnapshotErrorReason::LimitExceeded
            ))
        ));
        assert!(matches!(
            target.encode_snapshot(options, limits),
            Err(DatatypeError::SnapshotEncode(
                SnapshotErrorReason::LimitExceeded
            ))
        ));
        let local = frame(&raw(codec, |b| b[1].tombstone_sseq = None));
        assert!(ListCrdt::decode_snapshot(&local, LIMITS, None).is_ok());
    }
}
