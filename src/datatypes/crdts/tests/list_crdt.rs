use std::sync::Arc;

use super::{ListCrdt, ListRollbackAction};
use crate::{
    DatatypeError,
    datatypes::{
        common::ReturnType,
        crdts::{Crdt, OperationExecutor, tests::permutations},
    },
    operations::{Operation, transaction::Transaction},
    types::{
        element_id::ElementId, operation_context::OperationContext, timestamp::Timestamp, uid::Cuid,
    },
    utils::json::JsonBytes,
};

fn timestamp(writer: u8, clock: u64) -> Timestamp {
    Timestamp::new(clock, &Cuid::try_from(format!("{writer:016}")).unwrap())
}

fn json(value: &str) -> JsonBytes {
    JsonBytes::try_from(Arc::from(value.as_bytes())).unwrap()
}

fn apply(
    list: &mut ListCrdt,
    ts: &Timestamp,
    predecessor_id: Option<ElementId>,
    values: &[&str],
) -> Result<ListRollbackAction, DatatypeError> {
    let op = Operation::new_list_insert(
        predecessor_id,
        values
            .iter()
            .map(|s| Operation::decode_list_value(Arc::from(s.as_bytes())))
            .collect::<Result<_, _>>()?,
    );
    execute(list, ts, op, None).map(|action| action.expect("insert always changes the list"))
}

fn execute(
    list: &mut ListCrdt,
    ts: &Timestamp,
    mut op: Operation,
    sseq: Option<u64>,
) -> Result<Option<ListRollbackAction>, DatatypeError> {
    op.set_lamport(ts.lamport());
    list.apply_remote(&OperationContext::try_new(&op, ts.cuid(), sseq)?)
}

fn check(list: &ListCrdt, expected: &[&str]) {
    assert_eq!(list.len(), expected.len());
    list.nodes.check_links();
    let mut bytes = 0;
    let mut visible = Vec::new();
    for (_, node) in list.nodes.iter() {
        bytes += 70;
        if let Some(value) = &node.v {
            bytes += value.len() as u64;
            visible.push(std::str::from_utf8(value).unwrap());
        }
    }
    assert_eq!(list.logical_state_bytes(), bytes);
    assert_eq!(visible, expected);
}

#[test]
fn can_converge_on_concurrent_batches_and_a_causal_insert_inside_one_batch() {
    let a_ts = timestamp(1, 1);
    let b_ts = timestamp(2, 1);
    let c_ts = timestamp(1, 2);
    let mut reference = None;
    for sequence in ["AB", "BA", "ABC", "ACB", "BAC"] {
        let mut list = ListCrdt::default();
        for op in sequence.chars() {
            match op {
                'A' => apply(&mut list, &a_ts, None, &["1", "2"]),
                'B' => apply(&mut list, &b_ts, None, &["3", "4"]),
                'C' => apply(&mut list, &c_ts, Some(ElementId::new(&a_ts, 0)), &["5"]),
                _ => unreachable!(),
            }
            .unwrap();
        }
        let mut ids = vec![
            ElementId::new(&b_ts, 0),
            ElementId::new(&b_ts, 1),
            ElementId::new(&a_ts, 0),
            ElementId::new(&a_ts, 1),
        ];
        if sequence.contains('C') {
            ids.insert(3, ElementId::new(&c_ts, 0));
            check(&list, &["3", "4", "1", "5", "2"]);
        } else {
            check(&list, &["3", "4", "1", "2"]);
        }
        assert!(list.visible_ids(0, ids.len()).unwrap().eq(&ids));
        if sequence.contains('C') {
            assert_eq!(&list, reference.get_or_insert_with(|| list.clone()));
        }
    }
}

#[test]
fn can_resolve_and_validate_visible_ranges() {
    let mut list = ListCrdt::default();
    let a_ts = timestamp(1, 1);
    assert_eq!(list.predecessor_id(0).unwrap(), None);
    assert!(list.visible_ids(0, 1).is_err());
    apply(&mut list, &a_ts, None, &["0", "null", "2", "3", "4"]).unwrap();
    let id = |i| ElementId::new(&a_ts, i);
    assert_eq!(list.predecessor_id(3).unwrap(), Some(&id(2)));
    assert_eq!(
        list.visible_ids(1, 2).unwrap().collect::<Vec<_>>(),
        [&id(1), &id(2)]
    );
    assert_eq!(list.predecessor_id(5).unwrap(), Some(&id(4)));
    assert!(list.predecessor_id(6).is_err());
    for (pos, count) in [(0, 0), (1, usize::MAX), (5, 1), (usize::MAX, 1)] {
        assert!(matches!(
            list.visible_ids(pos, count),
            Err(DatatypeError::InvalidArgument(_))
        ));
    }
}

#[test]
fn can_roll_back_nested_insertions_in_reverse_order() {
    let mut list = ListCrdt::default();
    let a_ts = timestamp(1, 1);
    let first = apply(&mut list, &a_ts, None, &["1", "2"]).unwrap();
    let before = list.clone();
    let predecessor_id = list.predecessor_id(1).unwrap().cloned();
    let second = apply(
        &mut list,
        &timestamp(1, 2),
        predecessor_id,
        &["null", "[1,2]"],
    )
    .unwrap();
    check(&list, &["1", "null", "[1,2]", "2"]);
    list.apply_rollback(second).unwrap();
    assert!(list == before);
    list.apply_rollback(first).unwrap();
    check(&list, &[]);
}

#[test]
fn can_reject_invalid_batches_without_partial_insertions() {
    let mut list = ListCrdt::default();
    let a_ts = timestamp(1, 1);
    apply(&mut list, &a_ts, None, &["1"]).unwrap();
    let before = list.clone();
    let next_ts = timestamp(2, 2);
    for (ts, predecessor_id, values) in [
        (&next_ts, None, vec![]),
        (&next_ts, None, vec!["1", "{"]),
        (&next_ts, Some(ElementId::new(&a_ts, 1)), vec!["2"]),
        (&timestamp(2, 1), Some(ElementId::new(&a_ts, 0)), vec!["2"]),
    ] {
        assert!(apply(&mut list, ts, predecessor_id, &values).is_err());
        assert!(list == before);
    }
    assert_execution_error(
        apply(&mut list, &a_ts, None, &["2", "3"]),
        "element identity already exists",
    );
    assert!(list == before);
}

fn assert_execution_error<T>(result: Result<T, DatatypeError>, expected: &str) {
    let Err(error) = result else {
        panic!("expected operation to fail")
    };
    assert_eq!(
        error.to_string(),
        format!("[E202] internal error: execute operation: {expected}")
    );
}

fn update(entries: &[(ElementId, &str)]) -> Operation {
    Operation::new_list_update(
        entries
            .iter()
            .map(|(id, value)| (id.clone(), json(value)))
            .collect(),
    )
}

#[test]
fn can_update_original_targets_across_a_concurrent_insertion() {
    let ts = timestamp(1, 1);
    let id = |i| ElementId::new(&ts, i);
    let mut initial = ListCrdt::default();
    apply(&mut initial, &ts, None, &["0", "1", "2"]).unwrap();
    let insert = Operation::new_list_insert(Some(id(1)), vec![json("4")]);
    let edit = update(&[(id(1), "null"), (id(2), "[1,2]")]);
    // The second target may already carry a newer edit when the insert arrives.
    let events = [(timestamp(2, 2), insert), (timestamp(1, 8), edit)];
    let replay = |order: [usize; 2]| {
        let mut list = initial.clone();
        for i in order {
            let (event_ts, op) = &events[i];
            execute(&mut list, event_ts, op.clone(), Some(i as u64 + 1)).unwrap();
        }
        list
    };
    let list = replay([0, 1]);
    assert!(list == replay([1, 0]));
    check(&list, &["0", "null", "4", "[1,2]"]);
    assert_eq!(
        list.visible_ids(1, 3).unwrap().cloned().collect::<Vec<_>>(),
        [id(1), ElementId::new(&timestamp(2, 2), 0), id(2)]
    );
}

#[test]
fn can_converge_on_lww_then_remove_wins_in_every_delivery_order() {
    let mut initial = ListCrdt::default();
    let ts = timestamp(1, 1);
    apply(&mut initial, &ts, None, &["0", "1"]).unwrap();
    let id = ElementId::new(&ts, 1);
    let events = [
        (timestamp(1, 10), update(&[(id.clone(), "2")]), 2),
        (timestamp(2, 10), update(&[(id.clone(), "3")]), 3),
        (
            timestamp(3, 8),
            Operation::new_list_remove(vec![id.clone()]),
            4,
        ),
        (
            timestamp(4, 7),
            Operation::new_list_remove(vec![id.clone()]),
            6,
        ),
    ];
    let mut expected = initial.clone();
    execute(
        &mut expected,
        &timestamp(3, 8),
        Operation::new_list_remove(vec![id]),
        Some(6),
    )
    .unwrap();
    for count in [2, 4] {
        let mut indices = [0, 1, 2, 3];
        permutations(&mut indices[..count], 0, &mut |order| {
            let mut list = initial.clone();
            for &index in order {
                let (event_ts, op, seq) = &events[index];
                execute(&mut list, event_ts, op.clone(), Some(*seq)).unwrap();
            }
            if count == 2 {
                check(&list, &["0", "3"]);
            } else {
                check(&list, &["0"]);
                assert!(list == expected, "{order:?}");
            }
            for &index in order.iter().rev() {
                let (event_ts, op, seq) = &events[index];
                assert!(
                    execute(&mut list, event_ts, op.clone(), Some(*seq))
                        .unwrap()
                        .is_none()
                );
            }
        });
    }
}

#[test]
fn can_skip_deleted_targets_and_reverse_mixed_batches() {
    let mut list = ListCrdt::default();
    let ts = timestamp(1, 1);
    let id = |i| ElementId::new(&ts, i);
    let insert = apply(&mut list, &ts, None, &["0", "1", "2"]).unwrap();
    let initial = list.clone();
    let remove = execute(
        &mut list,
        &timestamp(2, 2),
        Operation::new_list_remove(vec![id(0), id(2)]),
        Some(4),
    )
    .unwrap()
    .unwrap();
    check(&list, &["1"]);
    let deleted = list.clone();
    let edit = execute(
        &mut list,
        &timestamp(1, 3),
        update(&[(id(0), "5"), (id(1), "null"), (id(2), "6")]),
        Some(5),
    )
    .unwrap()
    .unwrap();
    check(&list, &["null"]);
    let edited = list.clone();
    let again = execute(
        &mut list,
        &timestamp(3, 4),
        Operation::new_list_remove(vec![id(1), id(2)]),
        Some(6),
    )
    .unwrap()
    .unwrap();
    check(&list, &[]);
    for (action, expected) in [
        (again, edited),
        (edit, deleted),
        (remove, initial),
        (insert, ListCrdt::default()),
    ] {
        list.apply_rollback(action).unwrap();
        assert!(list == expected);
    }
}

#[test]
fn can_reject_invalid_edits_without_applying_earlier_targets() {
    let mut list = ListCrdt::default();
    let ts = timestamp(1, 1);
    let id = |i| ElementId::new(&ts, i);
    apply(&mut list, &ts, None, &["1", "2"]).unwrap();
    let newer_ts = timestamp(2, 3);
    execute(&mut list, &newer_ts, update(&[(id(1), "3")]), Some(2)).unwrap();
    let before = list.clone();
    let empty = "operation requires at least one target";
    let duplicate = "operation contains a duplicate target";
    let invalid = "operation requires an existing target with a lower creation Lamport time";
    for (op, expected) in [
        (update(&[]), empty),
        (Operation::new_list_remove(vec![]), empty),
        (update(&[(id(0), "4"), (id(0), "4")]), duplicate),
        (Operation::new_list_remove(vec![id(0), id(0)]), duplicate),
        (update(&[(id(0), "4"), (id(2), "5")]), invalid),
        (Operation::new_list_remove(vec![id(0), id(2)]), invalid),
    ] {
        assert_execution_error(execute(&mut list, &newer_ts, op, Some(3)), expected);
        assert!(list == before);
    }
    let conflict = update(&[(id(0), "4"), (id(1), "99")]);
    assert!(execute(&mut list, &newer_ts, conflict, Some(3)).is_err());
    assert!(list == before);
    let remove = Operation::new_list_remove(vec![id(0)]);
    assert_execution_error(
        execute(&mut list, &timestamp(2, 1), remove, Some(3)),
        invalid,
    );
    assert!(list == before);
}

#[test]
fn can_dispatch_list_writes_return_previous_values_and_roll_back_in_reverse() {
    let mut crdt = Crdt::List(ListCrdt::default());
    let ts = timestamp(1, 1);
    let id = |i| ElementId::new(&ts, i);
    let local = |crdt: &mut Crdt, mut op: Operation, clock| {
        op.set_lamport(clock);
        crdt.apply_local(&OperationContext::try_new(&op, ts.cuid(), None).unwrap())
    };
    let initial = vec![json("null"), json("2")];
    let (result, insert) = local(
        &mut crdt,
        Operation::new_list_insert(None, initial.clone()),
        1,
    )
    .unwrap()
    .into_parts();
    assert!(matches!(result, ReturnType::None));
    let (previous, edit) = local(&mut crdt, update(&[(id(0), "3"), (id(1), "[4]")]), 2)
        .unwrap()
        .into_parts();
    let ReturnType::List(values) = previous else {
        panic!("expected previous List values")
    };
    assert_eq!(values.len(), initial.len());
    for (value, original) in values.iter().zip(&initial) {
        assert!(Arc::ptr_eq(value, original.as_shared()));
    }
    let (previous, remove) = local(&mut crdt, Operation::new_list_remove(vec![id(1)]), 3)
        .unwrap()
        .into_parts();
    assert!(matches!(previous,ReturnType::List(values) if values.len()==1 && &*values[0]==b"[4]"));
    // A handled error must preserve earlier operations, including their rollback records.
    assert_execution_error(
        local(&mut crdt, update(&[(id(0), "5"), (id(1), "6")]), 4),
        "operation target has already been deleted",
    );
    assert_execution_error(
        local(&mut crdt, Operation::new_list_remove(vec![id(2)]), 4),
        "operation requires an existing target with a lower creation Lamport time",
    );
    assert!(local(&mut crdt, Operation::new_list_remove(vec![id(0)]), 2).is_err());
    for (action, expected) in [
        (remove, &["3"][..]),
        (edit, &["3", "[4]"][..]),
        (insert, &["null", "2"][..]),
    ] {
        let Crdt::List(list) = &crdt else {
            unreachable!()
        };
        check(list, expected);
        crdt.apply_rollback(action).unwrap();
    }
    assert_eq!(crdt.logical_state_bytes(), 0);
}

#[test]
fn can_restore_list_and_clock_when_a_remote_transaction_fails() {
    let ts = timestamp(1, 1);
    let id = |i| ElementId::new(&ts, i);
    let mut crdt = Crdt::List(ListCrdt::default());
    let mut clock = 0;
    let mut first = Transaction::new(ts.cuid(), 1);
    first.sseq = 1;
    let mut insert = Operation::new_list_insert(None, vec![json("1")]);
    insert.set_lamport(1);
    first.push_operation(insert);
    crdt.apply_remote_transaction(&first, &mut clock).unwrap();

    let mut tx = Transaction::new(ts.cuid(), 2);
    tx.sseq = 2;
    let mut edit = update(&[(id(0), "22")]);
    edit.set_lamport(2);
    tx.push_operation(edit);
    let mut invalid = Operation::new_list_remove(vec![id(1)]);
    invalid.set_lamport(3);
    tx.push_operation(invalid);
    assert!(crdt.apply_remote_transaction(&tx, &mut clock).is_err());
    assert_eq!(clock, 1);
    let Crdt::List(list) = &crdt else {
        unreachable!()
    };
    check(list, &["1"]);

    tx.operations.pop();
    crdt.apply_remote_transaction(&tx, &mut clock).unwrap();
    assert_eq!(clock, 2);
    let Crdt::List(list) = &crdt else {
        unreachable!()
    };
    check(list, &["22"]);
}

#[test]
fn can_revert_list_operations_across_a_rejected_server_batch() {
    let ts = timestamp(1, 1);
    let mut crdt = Crdt::List(ListCrdt::default());
    let mut first = Transaction::new(ts.cuid(), 1);
    first.sseq = 1;
    let mut insert = Operation::new_list_insert(None, vec![json("1")]);
    insert.set_lamport(1);
    first.push_operation(insert);
    let mut second = Transaction::new(ts.cuid(), 2);
    second.sseq = 2;
    let mut remove = Operation::new_list_remove(vec![ElementId::new(&ts, 0)]);
    remove.set_lamport(2);
    second.push_operation(remove);
    let mut invalid = Operation::new_counter_increase(1);
    invalid.set_lamport(3);
    second.push_operation(invalid);
    let result = crdt.with_remote_batch(|batch| {
        let mut clock = 0;
        batch.apply_transaction(&first, &mut clock)?;
        batch.apply_transaction(&second, &mut clock)
    });
    assert!(result.is_err());
    let Crdt::List(list) = &crdt else {
        unreachable!()
    };
    check(list, &[]);
}

#[test]
fn can_resolve_forward_ranges_from_the_tail_across_tombstones() {
    let mut list = ListCrdt::default();
    let ts = timestamp(1, 1);
    apply(
        &mut list,
        &ts,
        None,
        &["0", "1", "2", "3", "4", "5", "6", "7", "8"],
    )
    .unwrap();
    let id = |i| ElementId::new(&ts, i);
    let remove = Operation::new_list_remove(vec![id(0), id(5), id(8)]);
    execute(&mut list, &timestamp(2, 2), remove, Some(1)).unwrap();
    let ids = [id(1), id(2), id(3), id(4), id(6), id(7)];
    for start in 0..ids.len() {
        assert!(
            list.visible_ids(start, ids.len() - start)
                .unwrap()
                .eq(&ids[start..])
        );
        assert_eq!(list.predecessor_id(start + 1).unwrap(), Some(&ids[start]));
    }
    check(&list, &["1", "2", "3", "4", "6", "7"]);
}

#[test]
fn can_roll_back_batches_after_reusing_slots_at_both_ends() {
    let mut list = ListCrdt::default();
    let base_ts = timestamp(1, 1);
    apply(&mut list, &base_ts, None, &["1", "4"]).unwrap();
    let before = list.clone();
    for i in 0..32 {
        let clock = 2 + i * 3;
        let head = apply(&mut list, &timestamp(1, clock), None, &["0"]).unwrap();
        let tail = apply(
            &mut list,
            &timestamp(1, clock + 1),
            Some(ElementId::new(&base_ts, 1)),
            &["5", "6"],
        )
        .unwrap();
        let middle = apply(
            &mut list,
            &timestamp(1, clock + 2),
            Some(ElementId::new(&base_ts, 0)),
            &["2", "3"],
        )
        .unwrap();
        check(&list, &["0", "1", "2", "3", "4", "5", "6"]);
        list.apply_rollback(middle).unwrap();
        list.apply_rollback(tail).unwrap();
        list.apply_rollback(head).unwrap();
        check(&list, &["1", "4"]);
        assert_eq!(list, before);
    }
}

#[test]
fn can_reuse_a_rolled_back_slot_without_reviving_its_id() {
    let mut list = ListCrdt::default();
    let initial_ts = timestamp(1, 1);
    apply(&mut list, &initial_ts, None, &["1", "4"]).unwrap();
    let first_id = ElementId::new(&initial_ts, 0);
    let temporary_ts = timestamp(1, 2);
    let action = apply(&mut list, &temporary_ts, Some(first_id.clone()), &["0"]).unwrap();
    let old_id = ElementId::new(&temporary_ts, 0);
    let slot = list.nodes.slot_for_id(&old_id).unwrap();
    list.apply_rollback(action).unwrap();
    check(&list, &["1", "4"]);
    let replacement_ts = timestamp(1, 3);
    let new_action = apply(&mut list, &replacement_ts, Some(first_id), &["2", "3"]).unwrap();
    assert_eq!(
        list.nodes.slot_for_id(&ElementId::new(&replacement_ts, 0)),
        Some(slot)
    );
    assert!(list.nodes.node_by_id(&old_id).is_none());
    check(&list, &["1", "2", "3", "4"]);
    assert!(apply(&mut list, &timestamp(1, 4), Some(old_id), &["5"]).is_err());
    list.apply_rollback(new_action).unwrap();
    check(&list, &["1", "4"]);
}

#[test]
fn can_resolve_visible_ranges_and_keep_deleted_predecessors() {
    let mut list = ListCrdt::default();
    let a_ts = timestamp(1, 1);
    apply(&mut list, &a_ts, None, &["0", "null", "2", "3", "4"]).unwrap();
    let id = |i| ElementId::new(&a_ts, i);
    let remove = Operation::new_list_remove(vec![id(0), id(2), id(4)]);
    execute(&mut list, &timestamp(2, 9), remove, Some(1)).unwrap();
    check(&list, &["null", "3"]);
    assert_eq!(list.predecessor_id(0).unwrap(), None);
    assert_eq!(list.predecessor_id(1).unwrap(), Some(&id(1)));
    assert_eq!(list.predecessor_id(2).unwrap(), Some(&id(3)));
    assert!(list.predecessor_id(3).is_err());
    assert_eq!(
        list.visible_ids(0, 2).unwrap().collect::<Vec<_>>(),
        [&id(1), &id(3)]
    );
    for (pos, count) in [(0, 0), (1, usize::MAX), (2, 1), (usize::MAX, 1)] {
        assert!(matches!(
            list.visible_ids(pos, count),
            Err(DatatypeError::InvalidArgument(_))
        ));
    }
    apply(&mut list, &timestamp(3, 2), Some(id(2)), &["6"]).unwrap();
    check(&list, &["null", "6", "3"]);
    let predecessor_id = list.predecessor_id(1).unwrap().cloned();
    apply(&mut list, &timestamp(1, 10), predecessor_id, &["7"]).unwrap();
    check(&list, &["null", "7", "6", "3"]);
    assert_eq!(
        list.nodes.iter().nth(2).unwrap().0,
        &ElementId::new(&timestamp(1, 10), 0)
    );
}

#[test]
fn can_reject_state_size_overflow_without_partial_insertions() {
    let mut list = ListCrdt::default();
    apply(&mut list, &timestamp(1, 1), None, &["1"]).unwrap();
    let next_ts = timestamp(2, 2);
    list.logical_bytes = u64::MAX - 71;
    let before = list.clone();
    assert!(apply(&mut list, &next_ts, None, &["1", "2"]).is_err());
    assert!(list == before);
}

#[test]
fn can_rollback_independent_deletion_and_approval_changes() {
    let mut list = ListCrdt::default();
    let ts = timestamp(1, 1);
    apply(&mut list, &ts, None, &["null"]).unwrap();
    let id = ElementId::new(&ts, 0);
    let remove = Operation::new_list_remove(vec![id.clone()]);
    let before = list.clone();
    let local = execute(&mut list, &timestamp(1, 8), remove.clone(), None)
        .unwrap()
        .unwrap();
    assert_eq!(list.nodes.node_by_id(&id).unwrap().tombstone_sseq, None);
    let pending = list.clone();
    let remote = execute(&mut list, &timestamp(2, 7), remove.clone(), Some(6))
        .unwrap()
        .unwrap();
    assert_eq!(list.nodes.node_by_id(&id).unwrap().ts, timestamp(1, 8));
    assert_eq!(list.nodes.node_by_id(&id).unwrap().tombstone_sseq, Some(6));
    let acknowledged = list.clone();
    let newer = execute(&mut list, &timestamp(3, 9), remove, Some(4))
        .unwrap()
        .unwrap();
    assert_eq!(list.nodes.node_by_id(&id).unwrap().ts, timestamp(3, 9));
    assert_eq!(list.nodes.node_by_id(&id).unwrap().tombstone_sseq, Some(6));
    list.apply_rollback(newer).unwrap();
    assert!(list == acknowledged);
    list.apply_rollback(remote).unwrap();
    assert!(list == pending);
    list.apply_rollback(local).unwrap();
    assert!(list == before);
}

#[test]
fn can_reject_size_overflow_at_the_last_update() {
    let mut list = ListCrdt::default();
    let ts = timestamp(1, 1);
    apply(&mut list, &ts, None, &["0", "1"]).unwrap();
    list.logical_bytes = u64::MAX - 1;
    let before = list.clone();
    let update = Operation::new_list_update(
        list.nodes
            .iter()
            .map(|(id, _)| (id.clone(), json("10")))
            .collect(),
    );
    assert!(execute(&mut list, &timestamp(1, 2), update, None).is_err());
    assert!(list == before);
}

#[test]
fn can_detect_a_late_id_collision_after_the_first_element_was_collected() {
    let mut list = ListCrdt::default();
    let ts = timestamp(1, 1);
    apply(&mut list, &ts, None, &["1", "2"]).unwrap();
    list.nodes.unlink_batch_from_id(&ElementId::new(&ts, 0), 1);
    list.live_count -= 1;
    list.logical_bytes -= 71;
    let before = list.clone();
    assert!(apply(&mut list, &ts, None, &["1", "2"]).is_err());
    assert!(list == before);
    check(&list, &["2"]);
}

#[test]
fn can_resume_list_edits_from_a_snapshot_in_link_order() {
    use crate::{
        SnapshotCodecKind, SnapshotCompression, SnapshotLimits, SnapshotWriteOptions,
        datatypes::crdts::SnapshotHead,
    };
    let created = timestamp(1, 1);
    let removed = ElementId::new(&created, 15);
    let last = ElementId::new(&created, 31);
    let mut replay = ListCrdt::default();
    apply(&mut replay, &created, None, &["null"; 32]).unwrap();
    apply(&mut replay, &timestamp(2, 2), Some(removed.clone()), &["2"]).unwrap();
    execute(
        &mut replay,
        &timestamp(2, 3),
        update(&[(last.clone(), "3")]),
        Some(3),
    )
    .unwrap();
    execute(
        &mut replay,
        &timestamp(3, 5),
        Operation::new_list_remove(vec![removed.clone()]),
        Some(4),
    )
    .unwrap();
    execute(
        &mut replay,
        &timestamp(2, 4),
        Operation::new_list_remove(vec![removed.clone()]),
        Some(5),
    )
    .unwrap();
    let head = Some(SnapshotHead {
        sseq: 5,
        lamport: 5,
    });
    let edit = |list: &mut ListCrdt| {
        apply(list, &timestamp(1, 6), Some(removed.clone()), &["6"]).unwrap();
        execute(
            list,
            &timestamp(3, 7),
            update(&[(last.clone(), "7")]),
            Some(7),
        )
        .unwrap();
        list.nodes.check_links();
    };
    let mut expected = replay.clone();
    edit(&mut expected);
    for codec in [1, 2].into_iter().filter_map(SnapshotCodecKind::from_id) {
        for compression in [0, 1].into_iter().filter_map(SnapshotCompression::from_id) {
            let options = SnapshotWriteOptions { codec, compression };
            let bytes = Crdt::List(replay.clone())
                .encode_snapshot(options, SnapshotLimits::UNLIMITED)
                .unwrap();
            assert_eq!(bytes[5], 4);
            let mut target = Crdt::List(ListCrdt::default());
            target
                .restore_snapshot(&bytes, SnapshotLimits::UNLIMITED, head)
                .unwrap();
            let Crdt::List(mut restored) = target else {
                unreachable!()
            };
            assert_eq!(restored, replay);
            assert_eq!(restored.visible_ids(31, 1).unwrap().next(), Some(&last));
            edit(&mut restored);
            assert_eq!(restored, expected);
        }
    }
}

#[test]
fn can_continue_the_writer_clock_after_an_empty_list_snapshot() {
    use crate::{
        DataType, SnapshotLimits,
        datatypes::{common::new_attribute, mutable::MutableDatatype},
        types::checkpoint::CheckPoint,
        utils::test_utils::snapshot_write_options,
    };
    // Until List registration, supply the internal CRDT directly to the shared receiver.
    let mut receiver = MutableDatatype::new(
        new_attribute!(DataType::Map),
        Default::default(),
        Default::default(),
    );
    receiver.crdt = Crdt::List(ListCrdt::default());
    let writer = receiver.op_id.cuid.clone();
    let bytes = receiver
        .crdt
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    let mut tx = Transaction::new(&Cuid::new_nil(), 0);
    tx.sseq = 8;
    let snapshot = Operation::new_snapshot(bytes);
    tx.push_operation(snapshot);
    let original = receiver.op_id.clone();
    assert!(matches!(
        receiver.apply_snapshot_transaction(&tx, &CheckPoint::new(8, 2)),
        Err(DatatypeError::SnapshotDecode(
            crate::SnapshotErrorReason::Invalid
        ))
    ));
    assert_eq!(receiver.op_id, original);
    tx.operations[0].set_lamport(12);
    receiver
        .apply_snapshot_transaction(&tx, &CheckPoint::new(8, 2))
        .unwrap();
    receiver
        .execute_local_operation(Operation::new_list_insert(None, vec![json("1")]))
        .unwrap();
    let Crdt::List(list) = &receiver.crdt else {
        unreachable!()
    };
    assert_eq!(
        list.predecessor_id(1).unwrap(),
        Some(&ElementId::new(&Timestamp::new(13, &writer), 0))
    );
}
