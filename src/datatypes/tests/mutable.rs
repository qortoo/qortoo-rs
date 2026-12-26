use tracing::instrument;

use super::MutableDatatype;
use crate::{
    DataType, DatatypeError, DatatypeState, SnapshotErrorReason, SnapshotLimits,
    datatypes::{common::new_attribute, transactional::TransactionalDatatype},
    operations::{Operation, transaction::Transaction},
    types::uid::Cuid,
    utils::test_utils::snapshot_write_options,
};

#[test]
fn can_commit_the_last_valid_write_after_lamport_exhaustion() {
    let mut mutable = MutableDatatype::new(
        new_attribute!(DataType::List),
        Default::default(),
        Default::default(),
    );
    mutable.op_id.lamport = u64::MAX - 1;
    let insert = || Operation::new_list_insert(None, vec![b"1".as_slice().try_into().unwrap()]);
    mutable.execute_local_operation(insert()).unwrap();
    let last_id = mutable.op_id.clone();
    let pending = mutable.tx_record.pending.clone();
    let state_bytes = mutable.crdt.logical_state_bytes();

    let error = mutable.execute_local_operation(insert()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "[E202] internal error: execute operation: Lamport clock exhausted"
    );
    assert_eq!(mutable.op_id, last_id);
    assert_eq!(mutable.crdt.logical_state_bytes(), state_bytes);
    assert_eq!(mutable.tx_record.pending, pending);
    assert_eq!(mutable.tx_record.rollback_action_count(), 1);
    assert!(mutable.end_transaction(None, true).unwrap());
    let tx = mutable.push_buffer.iter().next().unwrap();
    assert_eq!(tx.operations.len(), 1);
    assert_eq!(tx.operations[0].lamport, u64::MAX);
}

#[test]
fn can_leave_no_trace_for_missing_map_removes() {
    let mut mutable = MutableDatatype::new(
        new_attribute!(DataType::Map),
        Default::default(),
        Default::default(),
    );
    let initial_id = mutable.op_id.clone();
    mutable
        .execute_local_operation(Operation::new_map_remove("missing".into()))
        .unwrap();
    assert_eq!(mutable.op_id, initial_id);
    assert!(mutable.tx_record.pending.is_none());
    assert_eq!(mutable.tx_record.rollback_action_count(), 0);
    assert!(!mutable.end_transaction(None, true).unwrap());
    assert_eq!(mutable.push_buffer.iter().count(), 0);

    mutable
        .execute_local_operation(Operation::new_map_put(
            "key".into(),
            b"null".as_slice().try_into().unwrap(),
        ))
        .unwrap();
    let pending = mutable.tx_record.pending.clone();
    let id = mutable.op_id.clone();
    mutable
        .execute_local_operation(Operation::new_map_remove("missing".into()))
        .unwrap();
    assert_eq!(mutable.op_id, id);
    assert_eq!(mutable.tx_record.pending, pending);
    assert_eq!(mutable.tx_record.rollback_action_count(), 1);
    assert!(mutable.end_transaction(None, true).unwrap());
    assert_eq!(mutable.push_buffer.iter().count(), 1);

    mutable
        .execute_local_operation(Operation::new_map_remove("key".into()))
        .unwrap();
    mutable.end_transaction(None, true).unwrap();
    let tombstone = mutable
        .crdt
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    let id = mutable.op_id.clone();
    mutable
        .execute_local_operation(Operation::new_map_remove("key".into()))
        .unwrap();
    assert_eq!(mutable.op_id, id);
    assert_eq!(
        mutable
            .crdt
            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap(),
        tombstone
    );
    assert!(!mutable.end_transaction(None, true).unwrap());
}

#[test]
fn can_preserve_pending_map_work_when_an_operation_is_unsupported() {
    let mut mutable = MutableDatatype::new(
        new_attribute!(DataType::Map),
        Default::default(),
        Default::default(),
    );
    mutable
        .execute_local_operation(Operation::new_map_put(
            "key".into(),
            b"1".as_slice().try_into().unwrap(),
        ))
        .unwrap();
    let snapshot = mutable
        .crdt
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    let pending = mutable.tx_record.pending.clone();
    let id = mutable.op_id.clone();
    assert!(
        mutable
            .execute_local_operation(Operation::new_counter_increase(1))
            .is_err()
    );
    assert_eq!(
        mutable
            .crdt
            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap(),
        snapshot
    );
    assert_eq!(mutable.op_id, id);
    assert_eq!(mutable.tx_record.pending, pending);
    assert_eq!(mutable.tx_record.rollback_action_count(), 1);
    assert!(mutable.end_transaction(None, true).unwrap());
    assert_eq!(
        mutable.push_buffer.iter().next().unwrap().operations.len(),
        1
    );
}

#[test]
fn can_observe_map_timestamps_only_after_successful_execution() {
    let mut mutable = MutableDatatype::new(
        new_attribute!(DataType::Map),
        Default::default(),
        Default::default(),
    );
    let cuid = Cuid::new();
    for (lamport, mut op, accepted) in [
        (
            10,
            Operation::new_map_put("key".into(), b"1".as_slice().try_into().unwrap()),
            true,
        ),
        (
            5,
            Operation::new_map_put("key".into(), b"2".as_slice().try_into().unwrap()),
            true,
        ),
        (
            10,
            Operation::new_map_put("key".into(), b"3".as_slice().try_into().unwrap()),
            false,
        ),
        (20, Operation::new_counter_increase(1), false),
    ] {
        op.set_lamport(lamport);
        let mut tx = Transaction::new(&cuid, 1);
        tx.push_operation(op);
        let result = mutable.execute_remote_transaction(&tx);
        if accepted {
            result.unwrap();
        } else {
            assert!(matches!(result, Err(DatatypeError::Internal(..))));
        }
        assert_eq!(mutable.op_id.lamport, 10);
        assert_eq!(
            mutable
                .crdt
                .as_map()
                .unwrap()
                .shared_value("key")
                .unwrap()
                .as_ref(),
            b"1"
        );
    }
}

#[test]
fn can_share_generations_across_datatypes_and_recovery() {
    use std::sync::Arc;

    use crate::{datatypes::common::Attribute, errors::datatypes::RecoveryAction};

    let first_attr = new_attribute!(DataType::Counter);
    let second_attr = Arc::new(Attribute::new(
        "another".into(),
        DataType::Counter,
        first_attr.client_common.clone(),
        Default::default(),
        false,
    ));
    let mut first =
        MutableDatatype::new(first_attr.clone(), Default::default(), Default::default());
    let first_generation = first.sub_gen;
    let second = MutableDatatype::new(second_attr, Default::default(), Default::default());
    assert!(first_generation < second.sub_gen);
    first.apply_action(RecoveryAction::RetryWithBackOff);
    assert_eq!(first.sub_gen, first_generation);
    first.apply_action(RecoveryAction::Resubscribe);
    assert!(second.sub_gen < first.sub_gen);
    let replacement = MutableDatatype::new(first_attr, Default::default(), Default::default());
    assert!(first.sub_gen < replacement.sub_gen);
}

#[test]
#[instrument]
fn can_preserve_transaction_state_when_operation_execution_fails() {
    let attr = new_attribute!(DataType::Counter);
    let tx_dt =
        TransactionalDatatype::new_arc(attr, Default::default(), Default::default()).unwrap();
    {
        let mutable = tx_dt.core.mutable.write();
        assert_eq!(0, mutable.op_id.cseq);
        assert!(mutable.tx_record.pending.is_none());
        assert_eq!(mutable.tx_record.rollback_action_count(), 0);
        assert_eq!(mutable.op_id, mutable.tx_record.rollback_op_id);
    }

    let op1 = Operation::new_counter_increase(1);
    let result1 = tx_dt.execute_local_operation_as_tx(Default::default(), op1);
    assert!(result1.is_ok());
    {
        let mutable = tx_dt.core.mutable.write();
        let counter = mutable.crdt.as_counter().expect("expected a counter crdt");
        assert_eq!(counter.value(), 1);
        assert_eq!(1, mutable.op_id.cseq);
        assert!(mutable.tx_record.pending.is_none());
        assert_eq!(mutable.tx_record.rollback_action_count(), 0);
        assert_eq!(
            mutable.op_id.cseq,
            mutable.tx_record.rollback_op_id.cseq + 1
        );
    }

    let op2 = Operation::new_snapshot(Vec::new().into_boxed_slice());
    let result2 = tx_dt.execute_local_operation_as_tx(Default::default(), op2);
    assert!(result2.is_err());
    {
        let mutable = tx_dt.core.mutable.write();
        let counter = mutable.crdt.as_counter().expect("expected a counter crdt");
        assert_eq!(counter.value(), 1);
        assert_eq!(1, mutable.op_id.cseq);
        assert!(mutable.tx_record.pending.is_none());
        assert_eq!(mutable.tx_record.rollback_action_count(), 0);
    }
}

#[test]
#[instrument]
fn can_manage_rollback_action_lifetimes() {
    let attr = new_attribute!(DataType::Counter);
    let mut mutable = MutableDatatype::new(attr, Default::default(), Default::default());

    mutable
        .execute_local_operation(Operation::new_counter_increase(3))
        .unwrap();
    assert_eq!(mutable.tx_record.rollback_action_count(), 1);
    assert!(mutable.end_transaction(None, true).unwrap());
    assert_eq!(mutable.tx_record.rollback_action_count(), 0);

    mutable
        .execute_local_operation(Operation::new_counter_increase(5))
        .unwrap();
    assert_eq!(mutable.tx_record.rollback_action_count(), 1);
    assert!(!mutable.end_transaction(None, false).unwrap());
    assert_eq!(mutable.tx_record.rollback_action_count(), 0);
    let counter = mutable.crdt.as_counter().expect("expected a counter crdt");
    assert_eq!(counter.value(), 3);

    mutable
        .execute_local_operation(Operation::new_counter_increase(7))
        .unwrap();
    assert_eq!(mutable.tx_record.rollback_action_count(), 1);
    mutable.reset();
    assert!(mutable.tx_record.pending.is_none());
    assert_eq!(mutable.tx_record.rollback_action_count(), 0);
}

#[test]
#[instrument]
fn can_reject_a_remote_counter_operation_with_zero_lamport() {
    let attr = new_attribute!(DataType::Counter);
    let mut mutable = MutableDatatype::new(attr, Default::default(), Default::default());
    let cuid = Cuid::try_from("0000000000000001").unwrap();
    let mut transaction = Transaction::new(&cuid, 1);
    let mut valid = Operation::new_counter_increase(3);
    valid.set_lamport(5);
    transaction.push_operation(valid);
    transaction.push_operation(Operation::new_counter_increase(1));

    let error = mutable
        .execute_remote_transaction(&transaction)
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("modification operation must use a positive Lamport timestamp")
    );
    let counter = mutable.crdt.as_counter().expect("expected a counter crdt");
    assert_eq!(counter.value(), 3);
    assert_eq!(mutable.op_id.lamport, 5);
}

#[test]
fn can_preserve_pending_work_until_failed_snapshot_recovery_disables_it() {
    let mut mutable = MutableDatatype::new(
        new_attribute!(DataType::Counter),
        Default::default(),
        Default::default(),
    );
    mutable
        .execute_local_operation(Operation::new_counter_increase(3))
        .unwrap();
    mutable.end_transaction(None, true).unwrap();
    mutable
        .execute_local_operation(Operation::new_counter_increase(2))
        .unwrap();
    let previous_id = mutable.op_id.clone();
    let previous_checkpoint = mutable.checkpoint;
    let mut snapshot = Transaction::new(&Cuid::new_nil(), 0);
    let mut operation = Operation::new_snapshot(Box::from(b"invalid".as_slice()));
    operation.set_lamport(99);
    snapshot.push_operation(operation);
    let error = mutable
        .apply_snapshot_transaction(&snapshot, &previous_checkpoint)
        .unwrap_err();
    assert!(matches!(
        &error,
        DatatypeError::SnapshotDecode(SnapshotErrorReason::Invalid)
    ));
    assert_eq!(mutable.crdt.as_counter().unwrap().value(), 5);
    assert_eq!(mutable.op_id, previous_id);
    assert_eq!(mutable.checkpoint, previous_checkpoint);
    assert!(mutable.tx_record.pending.is_some());
    assert_eq!(mutable.tx_record.rollback_action_count(), 1);
    assert!(mutable.push_buffer.iter().next().is_some());
    mutable.apply_action(error.mapping().recovery);
    assert_eq!(mutable.get_state(), DatatypeState::Disabled);
    assert!(mutable.is_transaction_record_empty());
    assert!(mutable.push_buffer.iter().next().is_none());
    assert_eq!(mutable.crdt.as_counter().unwrap().value(), 5);
    assert_eq!(mutable.op_id, previous_id);
}
