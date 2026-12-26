use tracing::instrument;

use crate::{
    Counter, DataType, Datatype, DatatypeState, Variable,
    clients::common::new_client_common,
    datatypes::{
        datatype::DatatypeBlanket, datatype_set::DatatypeSet, tests::manual_client_common,
        transactional::TransactionalDatatype,
    },
};

#[test]
#[instrument]
fn can_clone_datatype_set() {
    let ds1 = DatatypeSet::new(
        DataType::Counter,
        "k1".into(),
        DatatypeState::Creating,
        new_client_common!(),
        Default::default(),
        false,
        Default::default(),
    )
    .unwrap();
    let ds2 = ds1.clone();
    let cnt1 = ds1.into_counter().unwrap();
    let cnt2 = ds2.into_counter().unwrap();

    // Cloned DatatypeSet contains a cloned Counter (same variant, same key)
    assert_eq!(cnt1.get_key(), cnt2.get_key());
    assert_eq!(cnt1.get_type(), cnt2.get_type());

    // Verify the cloned Counter operates correctly and shares state
    assert_eq!(0, cnt1.get_value());
    assert_eq!(2, cnt2.increase_by(2).unwrap());
    assert_eq!(2, cnt1.get_value());

    // Verify the cloned Counter is different from the original
    let ptr1: *const Counter = &cnt1;
    let ptr2: *const Counter = &cnt2;
    assert_ne!(ptr1, ptr2);

    // Verify the cloned Counter has the same TransactionalDatatype as the original
    let ptr1: *const TransactionalDatatype = cnt1.get_core();
    let ptr2: *const TransactionalDatatype = cnt2.get_core();
    assert_eq!(ptr1, ptr2);
}

#[test]
#[instrument]
fn can_verify_from_into() {
    let counter = Counter::new_for_test(Default::default());
    fn assert_datatype_set(_ds: DatatypeSet) {}
    assert_datatype_set(counter.into());
}

#[test]
#[instrument]
fn can_construct_a_variable_datatype_set() {
    let ds = DatatypeSet::new(
        DataType::Variable,
        "k1".into(),
        DatatypeState::Creating,
        manual_client_common(),
        Default::default(),
        false,
        Default::default(),
    )
    .unwrap();
    assert_eq!(ds.get_type(), DataType::Variable);
    assert_eq!(ds.get_state(), DatatypeState::Creating);
    assert!(ds.into_variable().is_some());
}

#[test]
#[instrument]
fn can_reject_the_mismatched_accessor_for_each_variant() {
    let counter_ds = DatatypeSet::from(Counter::new_for_test(Default::default()));
    assert!(counter_ds.into_variable().is_none());

    let variable_ds = DatatypeSet::from(Variable::new_for_test(Default::default()));
    assert!(variable_ds.into_counter().is_none());
}
