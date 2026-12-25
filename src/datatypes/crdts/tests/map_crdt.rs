use std::sync::Arc;

use super::{MapCrdt, MapRollbackAction};
use crate::{
    DatatypeError, SnapshotErrorReason, SnapshotLimits,
    datatypes::{
        common::ReturnType,
        crdts::{
            Crdt, GarbageCollect, LocalOperationOutcome, OperationExecutor,
            snapshot::SnapshotCodec, tests::permutations,
        },
    },
    operations::{Operation, transaction::Transaction},
    types::{operation_context::OperationContext, timestamp::Timestamp, uid::Cuid},
    utils::test_utils::snapshot_write_options,
};

fn operation(key: &str, value: Option<&[u8]>, lamport: u64) -> Operation {
    let mut op = match value {
        Some(value) => Operation::new_map_put(key.into(), value.try_into().unwrap()),
        None => Operation::new_map_remove(key.into()),
    };
    op.set_lamport(lamport);
    op
}

fn remote(map: &mut MapCrdt, op: &Operation, writer: &str) -> Result<(), DatatypeError> {
    map.apply_remote(&OperationContext::try_new(
        op,
        &Cuid::try_from(writer).unwrap(),
        None,
    )?)
    .map(|_| ())
}

fn local(
    map: &mut MapCrdt,
    key: &str,
    value: Option<&[u8]>,
    lamport: u64,
) -> LocalOperationOutcome<MapRollbackAction> {
    let op = operation(key, value, lamport);
    map.apply_local(&OperationContext::try_new(&op, &Cuid::new_nil(), None).unwrap())
        .unwrap()
}

fn approve(map: &mut MapCrdt, key: &str, sseq: u64) {
    let ts = map.entries[key].ts.clone();
    map.mark_tombstones_for_gc(ts.cuid(), &operation(key, None, ts.lamport()), sseq);
}

fn first_candidate(map: &MapCrdt) -> Option<u64> {
    map.gc.candidates().next().map(|(seq, _)| seq)
}

fn previous(outcome: &LocalOperationOutcome<MapRollbackAction>) -> Option<&[u8]> {
    let (LocalOperationOutcome::Applied {
        return_value: ReturnType::Map(value),
        ..
    }
    | LocalOperationOutcome::NoOp {
        return_value: ReturnType::Map(value),
    }) = outcome
    else {
        panic!("expected a map result")
    };
    value.as_deref()
}

#[test]
fn can_return_previous_values_and_distinguish_null_from_missing() {
    let mut map = MapCrdt::default();
    assert!(map.is_empty());
    assert_eq!(previous(&local(&mut map, "k", Some(b"null"), 1)), None);
    assert_eq!(map.shared_value("k").as_deref(), Some(b"null".as_slice()));
    assert_eq!(map.len(), 1);
    assert_eq!(
        previous(&local(&mut map, "k", Some(b"9007199254740993"), 2)),
        Some(b"null".as_slice())
    );
    assert_eq!(
        previous(&local(&mut map, "k", None, 3)),
        Some(b"9007199254740993".as_slice())
    );
    assert_eq!(map.shared_value("k"), None);
    assert_eq!(
        (map.len(), map.tombstone_count, map.tombstone_bytes),
        (0, 1, 43)
    );
    let before = map.clone();
    assert!(matches!(
        local(&mut map, "k", None, 1),
        LocalOperationOutcome::NoOp { .. }
    ));
    assert!(matches!(
        local(&mut map, "absent", None, 4),
        LocalOperationOutcome::NoOp { .. }
    ));
    assert_eq!(map, before);
    local(&mut map, "k", Some(b"true"), 4);
    assert_eq!(
        (map.len(), map.tombstone_count, map.tombstone_bytes),
        (1, 0, 0)
    );
}

#[test]
fn can_put_remove_and_snapshot_an_empty_key_locally_and_remotely() {
    let mut local_map = MapCrdt::default();
    let mut remote_map = MapCrdt::default();
    for (index, value) in [
        Some(b"1".as_slice()),
        Some(b"null".as_slice()),
        None,
        Some(b"true".as_slice()),
    ]
    .into_iter()
    .enumerate()
    {
        let lamport = index as u64 + 1;
        local(&mut local_map, "", value, lamport);
        let op = operation("", value, lamport);
        let context = OperationContext::try_new(&op, &Cuid::new_nil(), None).unwrap();
        remote_map.apply_remote(&context).unwrap();
        assert_eq!(local_map, remote_map);
        assert_eq!(local_map.shared_value("").as_deref(), value);
        assert_eq!(
            MapCrdt::decode_snapshot(
                &local_map
                    .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
                    .unwrap(),
                Default::default(),
                None,
            )
            .unwrap(),
            local_map
        );
        if value.is_none() {
            assert_eq!(local_map.tombstone_bytes, 42);
        }
    }
}

#[test]
fn can_restore_absent_live_and_approved_tombstone_entries_in_reverse_order() {
    let mut map = MapCrdt::default();
    local(&mut map, "한 글/키\0", Some(b"1"), 1);
    local(&mut map, "한 글/키\0", None, 2);
    approve(&mut map, "한 글/키\0", 9);
    let original = map.clone();
    let mut actions = Vec::new();
    for (key, value, lamport) in [
        ("한 글/키\0", Some(b"null".as_slice()), 3),
        ("한 글/키\0", Some(b"[true]".as_slice()), 4),
        ("한 글/키\0", None, 5),
        ("new", Some(b"{}".as_slice()), 6),
        ("new", None, 7),
    ] {
        let (_, action) = local(&mut map, key, value, lamport).into_parts();
        assert!(!format!("{action:?}").contains("한 글"));
        actions.push(action);
    }
    for action in actions.into_iter().rev() {
        map.apply_rollback(action).unwrap();
    }
    assert_eq!(map, original);
    assert_eq!(first_candidate(&map), Some(9));
    assert_eq!(map.entries.get("한 글/키\0").unwrap().sseq, Some(9));
}

#[test]
fn can_converge_under_every_delivery_order_and_duplicate_replay() {
    // Includes remove-before-put, reinsertion, same-Lamport CUID ties and independent keys.
    let events = [
        (operation("k", Some(b"1"), 1), "0000000000000001"),
        (operation("k", None, 2), "0000000000000001"),
        (operation("k", Some(b"null"), 3), "0000000000000001"),
        (operation("k", None, 3), "0000000000000002"),
        (
            operation("other", Some(b"{ \"b\": 2, \"a\": 1 }"), 1),
            "0000000000000001",
        ),
    ];
    let mut expected = MapCrdt::default();
    for (operation, writer) in &events {
        remote(&mut expected, operation, writer).unwrap();
    }
    let mut count = 0;
    permutations(&mut [0, 1, 2, 3, 4], 0, &mut |order| {
        let mut map = MapCrdt::default();
        for index in order.iter().chain(order.iter().rev()) {
            let (op, writer) = &events[*index];
            remote(&mut map, op, writer).unwrap();
        }
        assert_eq!(map, expected, "{order:?}");
        assert_eq!(
            map.encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
                .unwrap(),
            expected
                .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
                .unwrap()
        );
        count += 1;
    });
    assert_eq!(count, 120);
    assert_eq!((expected.len(), expected.tombstone_count), (1, 1));
}

#[test]
fn can_record_the_server_sequence_only_for_a_winning_remove() {
    let writer = "0000000000000001";
    let mut map = MapCrdt::default();
    for (key, value, lamport, origin) in [
        ("matching", None, 5, writer),
        ("newer", None, 6, writer),
        ("other writer", None, 5, "0000000000000002"),
        ("reinserted", Some(b"1".as_slice()), 6, writer),
    ] {
        remote(&mut map, &operation(key, value, lamport), origin).unwrap();
    }
    let mut accepted = Transaction::new(&Cuid::try_from(writer).unwrap(), 1);
    accepted.sseq = 8;
    for key in ["matching", "newer", "other writer", "reinserted", "absent"] {
        accepted.push_operation(operation(key, None, 5));
    }
    let mut crdt = Crdt::Map(map);
    let mut lamport = 0;
    crdt.apply_remote_transaction(&accepted, &mut lamport)
        .unwrap();
    accepted.sseq = 9;
    crdt.apply_remote_transaction(&accepted, &mut lamport)
        .unwrap();
    let map = crdt.as_map().unwrap();
    assert_eq!(map.tombstone_sseq("absent"), Some(8));
    for key in ["matching", "newer", "other writer", "reinserted"] {
        assert_eq!(map.tombstone_sseq(key), None, "{key}");
    }
    assert_eq!(map.entries.len(), 5);
}

#[test]
fn can_advance_tombstones_without_decrementing_live_count_again() {
    let mut map = MapCrdt::default();
    remote(&mut map, &operation("k", None, 2), "0000000000000001").unwrap();
    assert_eq!(
        (map.len(), map.tombstone_count, map.tombstone_bytes),
        (0, 1, 43)
    );
    approve(&mut map, "k", 10);
    remote(&mut map, &operation("k", None, 3), "0000000000000001").unwrap();
    assert_eq!(
        (map.len(), map.tombstone_count, map.tombstone_bytes),
        (0, 1, 43)
    );
    assert_eq!(map.entries.get("k").unwrap().sseq, None);
    remote(&mut map, &operation("k", Some(b"1"), 2), "0000000000000001").unwrap();
    assert_eq!(map.shared_value("k"), None);
    remote(&mut map, &operation("k", Some(b"2"), 4), "0000000000000001").unwrap();
    assert_eq!(
        (map.len(), map.tombstone_count, map.tombstone_bytes),
        (1, 0, 0)
    );
}

#[test]
fn can_reject_ties_with_different_raw_bytes_or_operation_kinds() {
    for (winning, conflict) in [
        (Some(b"1".as_slice()), Some(b"2".as_slice())),
        (Some(b"1".as_slice()), Some(b" 1 ".as_slice())),
        (
            Some(br#"{"a":1,"b":2}"#.as_slice()),
            Some(br#"{"b":2,"a":1}"#.as_slice()),
        ),
        (Some(b"null".as_slice()), None),
        (None, Some(b"null".as_slice())),
    ] {
        let mut map = MapCrdt::default();
        remote(
            &mut map,
            &operation("secret-key", winning, 3),
            "0000000000000001",
        )
        .unwrap();
        let before = map.clone();
        let error = remote(
            &mut map,
            &operation("secret-key", conflict, 3),
            "0000000000000001",
        )
        .unwrap_err();
        assert!(matches!(error, DatatypeError::Internal(_)));
        assert!(
            error
                .to_string()
                .contains("received different values for timestamp")
        );
        assert!(!format!("{error:?}").contains("secret"));
        assert_eq!(map, before);
    }
}

#[test]
fn can_preserve_validated_json_bytes_for_local_and_remote_puts() {
    let mut map = MapCrdt::default();
    let first = b" 1.00 ".as_slice();
    let second = br#"{ "b": 1e400, "a": null }"#.as_slice();
    local(&mut map, "key", Some(first), 1);
    assert_eq!(map.shared_value("key").as_deref(), Some(first));
    remote(
        &mut map,
        &operation("key", Some(second), 2),
        "0000000000000001",
    )
    .unwrap();
    assert_eq!(map.shared_value("key").as_deref(), Some(second));
}

#[test]
fn can_reject_local_operations_without_advancing_the_winning_timestamp() {
    let mut map = MapCrdt::default();
    local(&mut map, "key", Some(b"0"), 5);
    let before = map.clone();
    for lamport in [1, 5] {
        for value in [Some(b"1".as_slice()), None] {
            let op = operation("key", value, lamport);
            let context = OperationContext::try_new(&op, &Cuid::new_nil(), None).unwrap();
            assert!(map.apply_local(&context).is_err());
            assert_eq!(map, before);
        }
    }
}

#[test]
fn can_encode_exact_delete_sequences_without_trusting_standalone_bytes() {
    let empty = MapCrdt::default();
    assert_eq!(
        MapCrdt::decode_snapshot(
            &empty
                .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
                .unwrap(),
            Default::default(),
            None,
        )
        .unwrap(),
        empty
    );
    let mut map = MapCrdt::default();
    local(&mut map, "z", Some(br#"{ "b": 2, "a": 1 }"#), 1);
    local(&mut map, "a", Some(b"null"), 2);
    local(&mut map, "한 글/키\0", Some(b"9007199254740993"), 3);
    local(&mut map, "", Some(b"false"), 4);
    remote(&mut map, &operation("gone", None, 4), "0000000000000000").unwrap();
    let bytes = map
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    approve(&mut map, "gone", 99);
    let approved = map
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    assert_ne!(approved, bytes);
    let decoded = MapCrdt::decode_snapshot(&approved, Default::default(), None).unwrap();
    let recounted: u64 = decoded
        .entries
        .iter()
        .map(|(key, entry)| {
            42 + key.len() as u64 + entry.v.as_deref().unwrap_or_default().len() as u64
        })
        .sum();
    assert_eq!(map.logical_state_bytes(), recounted);
    assert_eq!(decoded.logical_state_bytes(), recounted);
    assert_eq!(decoded.tombstone_sseq("gone"), Some(99));
    assert_eq!(first_candidate(&decoded), Some(99));
    assert_eq!(
        (
            decoded.len(),
            decoded.tombstone_count,
            decoded.tombstone_bytes
        ),
        (4, 1, 46)
    );
    assert_eq!(
        decoded
            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap(),
        approved
    );
    assert_eq!(decoded.shared_value("z"), map.shared_value("z"));
    let mut restored = decoded;
    remote(
        &mut restored,
        &operation("gone", Some(b"true"), 3),
        "0000000000000000",
    )
    .unwrap();
    assert!(restored.shared_value("gone").is_none());
    remote(
        &mut restored,
        &operation("gone", Some(b"true"), 5),
        "0000000000000000",
    )
    .unwrap();
    assert!(restored.shared_value("gone").is_some());
}

#[test]
fn can_reject_malformed_snapshots_without_replacing_the_crdt() {
    let mut crdt = Crdt::new(crate::DataType::Map);
    let op = operation("kept", Some(b"true"), 1);
    crdt.apply_local(&OperationContext::try_new(&op, &Cuid::new_nil(), None).unwrap())
        .unwrap();
    let before = crdt
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    let mut source = MapCrdt::default();
    local(&mut source, "a", Some(b"null"), 1);
    let valid = source
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    let mut cases = (0..valid.len())
        .map(|end| valid[..end].to_vec())
        .collect::<Vec<_>>();
    let mut trailing = valid.to_vec();
    trailing.push(0);
    cases.push(trailing);
    for (index, bytes) in cases.iter().enumerate() {
        assert!(
            matches!(
                crdt.restore_snapshot(bytes, Default::default(), None),
                Err(DatatypeError::SnapshotDecode(SnapshotErrorReason::Invalid))
            ),
            "case {index}"
        );
        assert_eq!(
            crdt.encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
                .unwrap(),
            before
        );
    }
    crdt.restore_snapshot(&valid, Default::default(), None)
        .unwrap();
    assert_eq!(
        crdt.as_map().unwrap().shared_value("a").as_deref(),
        Some(b"null".as_slice())
    );
}

#[test]
fn can_recount_map_entries_after_collecting_only_eligible_tombstones() {
    let mut map = MapCrdt::default();
    let writer = Cuid::new();
    for (key, sseq) in [("eligible", 2), ("later", 3)] {
        let remove = operation(key, None, sseq);
        map.apply_remote(&OperationContext::try_new(&remove, &writer, Some(sseq)).unwrap())
            .unwrap();
    }
    local(&mut map, "pending", Some(b"1"), 4);
    local(&mut map, "pending", None, 5);
    local(&mut map, "live", Some(b"null"), 6);

    map.collect_tombstones(2);
    assert_eq!(first_candidate(&map), Some(3));
    assert!(!map.entries.contains_key("eligible"));
    assert_eq!(map.tombstone_sseq("later"), Some(3));
    assert_eq!(map.entries.get("pending").unwrap().sseq, None);
    assert_eq!(
        map.shared_value("live").as_deref(),
        Some(b"null".as_slice())
    );

    let (mut live, mut tombstones, mut tombstone_bytes, mut total_bytes) = (0, 0, 0, 0);
    for (key, entry) in map.entries.iter() {
        let base_bytes = 42 + key.len() as u64;
        total_bytes += base_bytes;
        if let Some(value) = &entry.v {
            live += 1;
            total_bytes += value.len() as u64;
        } else {
            tombstones += 1;
            tombstone_bytes += base_bytes;
        }
    }
    assert_eq!((live, tombstones), (1, 2));
    assert_eq!(map.len(), live);
    assert_eq!(map.tombstone_count, tombstones);
    assert_eq!(map.tombstone_bytes, tombstone_bytes);
    assert_eq!(map.logical_state_bytes(), total_bytes);
}

#[test]
fn can_share_map_operation_keys_and_values_with_new_entries() {
    let mut map = MapCrdt::default();
    let cuid = Cuid::new();
    let key: Arc<str> = "live".into();
    let value: Arc<[u8]> = b"null".as_slice().into();
    let mut put = Operation::new_map_put(key.clone(), value.clone().try_into().unwrap());
    put.set_lamport(1);
    let cloned_put = put.clone();
    let context = OperationContext::try_new(&cloned_put, &cuid, Some(1)).unwrap();
    map.apply_remote(&context).unwrap();

    let (stored_key, entry) = map.entries.get_key_value("live").unwrap();
    assert!(Arc::ptr_eq(&key, stored_key));
    assert!(Arc::ptr_eq(&value, entry.v.as_ref().unwrap().as_shared()));

    let deleted_key: Arc<str> = "deleted".into();
    let mut remove = Operation::new_map_remove(deleted_key.clone());
    remove.set_lamport(2);
    let cloned_remove = remove.clone();
    let context = OperationContext::try_new(&cloned_remove, &cuid, Some(2)).unwrap();
    map.apply_remote(&context).unwrap();

    let (stored_key, tombstone) = map.entries.get_key_value("deleted").unwrap();
    assert!(Arc::ptr_eq(&deleted_key, stored_key));
    assert!(tombstone.v.is_none());
    assert_eq!(tombstone.sseq, Some(2));
}

#[test]
fn can_reject_state_size_overflow_without_changing_the_map() {
    let mut map = MapCrdt {
        logical_bytes: u64::MAX,
        ..Default::default()
    };
    let before = map.clone();
    let error = map
        .put(
            "key".into(),
            b"null".as_slice().try_into().unwrap(),
            &Timestamp::initial(),
        )
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "[E202] internal error: execute operation: logical state size exceeds its accounting range"
    );
    assert_eq!(map, before);
}

#[test]
fn can_discard_a_stale_candidate_and_collect_a_late_local_approval() {
    let mut map = MapCrdt::default();
    let writer = Cuid::new();
    for (key, seq) in [("old", 2), ("later", 8)] {
        let op = operation(key, None, seq);
        map.apply_remote(&OperationContext::try_new(&op, &writer, Some(seq)).unwrap())
            .unwrap();
    }
    local(&mut map, "pending", Some(b"1"), 3);
    local(&mut map, "pending", None, 4);
    local(&mut map, "old", Some(b"2"), 5);

    // Replacing the earliest tombstone leaves its candidate until collection.
    let before_gc = map.clone();
    map.collect_tombstones(2);
    assert_eq!(map, before_gc);
    assert_eq!(first_candidate(&map), Some(8));
    assert!(map.gc.sweep(7).is_none());

    // An earlier local transaction can be acknowledged after a later remote one.
    approve(&mut map, "pending", 6);
    assert_eq!(first_candidate(&map), Some(6));
    map.collect_tombstones(6);
    assert!(!map.entries.contains_key("pending"));
    assert_eq!(first_candidate(&map), Some(8));
    map.collect_tombstones(8);
    assert_eq!(first_candidate(&map), None);
    assert_eq!(map.shared_value("old").as_deref(), Some(b"2".as_slice()));
}

#[test]
fn can_ignore_an_approval_for_a_superseded_remove() {
    let mut map = MapCrdt::default();
    local(&mut map, "k", Some(b"1"), 1);
    local(&mut map, "k", None, 2);
    local(&mut map, "k", Some(b"2"), 3);
    local(&mut map, "k", None, 4);
    map.mark_tombstones_for_gc(&Cuid::new_nil(), &operation("k", None, 2), 2);
    assert_eq!(first_candidate(&map), None);
    map.collect_tombstones(2);
    assert_eq!(map.tombstone_count, 1);
    approve(&mut map, "k", 4);
    map.collect_tombstones(4);
    assert_eq!(map.tombstone_count, 0);
}

#[test]
fn can_retry_a_rejected_batch_without_retaining_tentative_map_deletions() {
    let writer = Cuid::new();
    let mut map = MapCrdt::default();
    let original = operation("a", None, 1);
    map.apply_remote(&OperationContext::try_new(&original, &writer, Some(1)).unwrap())
        .unwrap();
    let mut crdt = Crdt::Map(map);
    let mut tx = Transaction::new(&writer, 2);
    tx.sseq = 2;
    tx.push_operation(operation("a", None, 2));
    tx.push_operation(operation("b", None, 3));
    let mut invalid = Operation::new_counter_increase(1);
    invalid.set_lamport(4);
    tx.push_operation(invalid);
    for _ in 0..3 {
        let mut clock = 1;
        let result = crdt.with_remote_batch(|batch| batch.apply_transaction(&tx, &mut clock));
        assert!(result.is_err());
        let Crdt::Map(map) = &crdt else {
            unreachable!()
        };
        assert_eq!(map.tombstone_sseq("a"), Some(1));
        assert!(!map.entries.contains_key("b"));
        assert!(
            map.gc
                .candidates()
                .map(|(seq, key)| (seq, key.as_ref()))
                .eq([(1, "a")])
        );
    }
}

#[test]
fn can_collect_a_redeleted_key_once_after_its_earlier_group_expires() {
    let writer = Cuid::new();
    let mut map = MapCrdt::default();
    for (lamport, value, seq) in [
        (1, None, 1),
        (2, None, 2),
        (3, Some(b"1".as_slice()), 2),
        (4, None, 2),
    ] {
        let op = operation("k", value, lamport);
        map.apply_remote(&OperationContext::try_new(&op, &writer, Some(seq)).unwrap())
            .unwrap();
    }
    map.collect_tombstones(1);
    assert_eq!(map.tombstone_sseq("k"), Some(2));
    assert_eq!(map.tombstone_count, 1);
    map.collect_tombstones(2);
    assert_eq!(map, MapCrdt::default());
    assert_eq!(first_candidate(&map), None);
}
