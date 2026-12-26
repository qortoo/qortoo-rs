use tracing::info;

use crate::{
    datatypes::{
        crdts::{RollbackAction, counter_crdt::CounterRollbackAction},
        tx_record::TxRecord,
    },
    operations::Operation,
    types::operation_id::OperationId,
};

#[test]
fn can_debug_tx_record() {
    let tx_record = TxRecord::new(Default::default(), Default::default());
    info!("{:?}", tx_record);
}

#[test]
fn can_record_and_take_rollback_actions() {
    let op_id = OperationId::default();
    let mut tx_record = TxRecord::new(Default::default(), op_id.clone());

    assert!(tx_record.record_operation(
        &op_id,
        Default::default(),
        8,
        Operation::new_counter_increase(3),
        RollbackAction::Counter(CounterRollbackAction::Increase { delta: -3 }),
    ));
    assert!(!tx_record.record_operation(
        &op_id,
        Default::default(),
        8,
        Operation::new_counter_increase(5),
        RollbackAction::Counter(CounterRollbackAction::Increase { delta: -5 }),
    ));

    assert_eq!(tx_record.pending.as_ref().unwrap().operations.len(), 2);
    assert_eq!(
        tx_record.take_rollback_actions(),
        vec![
            RollbackAction::Counter(CounterRollbackAction::Increase { delta: -3 }),
            RollbackAction::Counter(CounterRollbackAction::Increase { delta: -5 }),
        ]
    );
    assert!(tx_record.take_rollback_actions().is_empty());
}
