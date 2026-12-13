use crate::{
    DatatypeError,
    datatypes::crdts::list_crdt::{
        ListCrdt,
        tests::{apply, check, timestamp},
    },
    types::element_id::ElementId,
};

#[test]
fn can_converge_on_concurrent_batches_and_a_causal_insert_inside_one_batch() {
    let a = timestamp(1, 1);
    let b = timestamp(2, 1);
    let c = timestamp(1, 2);
    for sequence in ["AB", "BA", "ABC", "ACB", "BAC"] {
        let mut list = ListCrdt::default();
        for op in sequence.chars() {
            match op {
                'A' => apply(&mut list, &a, None, &["1", "2"]),
                'B' => apply(&mut list, &b, None, &["3", "4"]),
                'C' => apply(&mut list, &c, Some(ElementId::new(&a, 0)), &["5"]),
                _ => unreachable!(),
            }
            .unwrap();
        }
        let mut ids = vec![
            ElementId::new(&b, 0),
            ElementId::new(&b, 1),
            ElementId::new(&a, 0),
            ElementId::new(&a, 1),
        ];
        if sequence.contains('C') {
            ids.insert(3, ElementId::new(&c, 0));
            check(&list, &["3", "4", "1", "5", "2"]);
        } else {
            check(&list, &["3", "4", "1", "2"]);
        }
        assert!(list.visible_ids(0, ids.len()).unwrap().eq(&ids));
    }
}

#[test]
fn can_resolve_and_validate_visible_ranges() {
    let mut list = ListCrdt::default();
    let a = timestamp(1, 1);
    assert_eq!(list.predecessor_id(0).unwrap(), None);
    assert!(list.visible_ids(0, 1).is_err());
    apply(&mut list, &a, None, &["0", "null", "2", "3", "4"]).unwrap();
    let id = |i| ElementId::new(&a, i);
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
fn can_undo_nested_insertions_in_reverse_order() {
    let mut list = ListCrdt::default();
    let a = timestamp(1, 1);
    let first = apply(&mut list, &a, None, &["1", "2"]).unwrap();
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
    list.undo_insert(second);
    assert!(list == before);
    list.undo_insert(first);
    check(&list, &[]);
}

#[test]
fn can_reject_invalid_batches_without_partial_insertions() {
    let mut list = ListCrdt::default();
    let a = timestamp(1, 1);
    apply(&mut list, &a, None, &["1"]).unwrap();
    let before = list.clone();
    let next = timestamp(2, 2);
    for (ts, predecessor_id, values) in [
        (&next, None, vec![]),
        (&next, None, vec!["1", "{"]),
        (&next, Some(ElementId::new(&a, 1)), vec!["2"]),
        (&timestamp(2, 1), Some(ElementId::new(&a, 0)), vec!["2"]),
        (&a, None, vec!["2", "3"]),
    ] {
        assert!(apply(&mut list, ts, predecessor_id, &values).is_err());
        assert!(list == before);
    }
}
