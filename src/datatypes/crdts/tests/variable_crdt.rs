use crate::{
    DatatypeError, SnapshotLimits,
    datatypes::{
        common::ReturnType,
        crdts::{
            RollbackAction,
            snapshot::SnapshotCodec,
            variable_crdt::{VariableCrdt, VariableRollbackAction, VariableSetOutcome},
        },
    },
    operations::Operation,
    types::{operation_context::OperationContext, timestamp::Timestamp, uid::Cuid},
    utils::test_utils::snapshot_write_options,
};

fn timestamp(lamport: u64, cuid: &str) -> Timestamp {
    Timestamp::new(lamport, &Cuid::try_from(cuid).unwrap())
}

fn variable_set_operation(value: &[u8], lamport: u64) -> Operation {
    let mut operation = Operation::new_variable_set(value.into());
    operation.set_lamport(lamport);
    operation
}

fn apply_set(
    variable: &mut VariableCrdt,
    value: &[u8],
    timestamp: &Timestamp,
) -> Result<VariableSetOutcome, DatatypeError> {
    let operation = variable_set_operation(value, timestamp.lamport());
    let context = OperationContext::try_new(&operation, timestamp.cuid(), None)?;
    variable.apply_set(value, &context)
}

#[test]
fn can_start_a_variable_with_the_initial_null_state() {
    let variable = VariableCrdt::default();

    assert_eq!(variable.value(), b"null");
    assert!(variable.timestamp().is_initial());
}

#[test]
fn can_apply_the_first_variable_set() {
    let mut variable = VariableCrdt::default();
    let timestamp = timestamp(1, "0000000000000001");

    let outcome = apply_set(&mut variable, b"first", &timestamp).unwrap();

    let VariableSetOutcome::Applied { previous } = outcome else {
        panic!("expected an applied variable set");
    };
    assert_eq!(previous.value(), b"null");
    assert!(previous.timestamp().is_initial());
    assert_eq!(variable.value(), b"first");
    assert_eq!(variable.timestamp(), &timestamp);
}

#[test]
fn can_apply_an_explicit_null_over_the_initial_null_value() {
    let mut variable = VariableCrdt::default();
    let timestamp = timestamp(1, "0000000000000001");

    let outcome = apply_set(&mut variable, b"null", &timestamp).unwrap();

    let VariableSetOutcome::Applied { previous } = outcome else {
        panic!("expected an applied variable set");
    };
    assert_eq!(previous.value(), b"null");
    assert!(previous.timestamp().is_initial());
    assert_eq!(variable.value(), b"null");
    assert_eq!(variable.timestamp(), &timestamp);
}

#[test]
fn can_apply_a_newer_variable_set_and_return_the_previous_state() {
    let mut variable = VariableCrdt::default();
    let previous_timestamp = timestamp(1, "0000000000000001");
    let winning_timestamp = timestamp(2, "0000000000000001");
    apply_set(&mut variable, b"previous", &previous_timestamp).unwrap();

    let outcome = apply_set(&mut variable, b"winning", &winning_timestamp).unwrap();

    let VariableSetOutcome::Applied { previous } = outcome else {
        panic!("expected the previous variable state");
    };
    assert_eq!(previous.value(), b"previous");
    assert_eq!(previous.timestamp(), &previous_timestamp);
    assert_eq!(variable.value(), b"winning");
    assert_eq!(variable.timestamp(), &winning_timestamp);
}

#[test]
fn can_ignore_a_stale_variable_set() {
    let mut variable = VariableCrdt::default();
    let winning_timestamp = timestamp(2, "0000000000000001");
    let stale_timestamp = timestamp(1, "0000000000000002");
    apply_set(&mut variable, b"winning", &winning_timestamp).unwrap();

    let outcome = apply_set(&mut variable, b"stale", &stale_timestamp).unwrap();

    assert_eq!(outcome, VariableSetOutcome::Unchanged);
    assert_eq!(variable.value(), b"winning");
    assert_eq!(variable.timestamp(), &winning_timestamp);
}

#[test]
fn can_ignore_a_duplicate_variable_set() {
    let mut variable = VariableCrdt::default();
    let timestamp = timestamp(1, "0000000000000001");
    apply_set(&mut variable, b"same", &timestamp).unwrap();

    let outcome = apply_set(&mut variable, b"same", &timestamp).unwrap();

    assert_eq!(outcome, VariableSetOutcome::Unchanged);
    assert_eq!(variable.value(), b"same");
    assert_eq!(variable.timestamp(), &timestamp);
}

#[test]
fn can_break_variable_set_ties_by_cuid() {
    let mut variable = VariableCrdt::default();
    let lower_timestamp = timestamp(1, "0000000000000001");
    let higher_timestamp = timestamp(1, "0000000000000002");
    apply_set(&mut variable, b"lower", &lower_timestamp).unwrap();

    let outcome = apply_set(&mut variable, b"higher", &higher_timestamp).unwrap();

    assert!(matches!(outcome, VariableSetOutcome::Applied { .. }));
    assert_eq!(variable.value(), b"higher");
    assert_eq!(variable.timestamp(), &higher_timestamp);
}

#[test]
fn can_reject_different_values_for_the_same_variable_timestamp() {
    let mut variable = VariableCrdt::default();
    let timestamp = timestamp(1, "0000000000000001");
    apply_set(&mut variable, b"winning-secret", &timestamp).unwrap();

    let error = apply_set(&mut variable, b"conflicting-secret", &timestamp).unwrap_err();

    assert!(matches!(&error, DatatypeError::Internal(_)));
    assert!(error.to_string().contains("different values for timestamp"));
    assert!(!error.to_string().contains("secret"));
    assert_eq!(variable.value(), b"winning-secret");
    assert_eq!(variable.timestamp(), &timestamp);
}

#[test]
fn can_execute_and_rollback_local_variable_sets_in_reverse_order() {
    let mut variable = VariableCrdt::default();
    let cuid = Cuid::try_from("0000000000000001").unwrap();
    let first_operation = variable_set_operation(b"first", 1);
    let first_context = OperationContext::try_new(&first_operation, &cuid, None).unwrap();

    let first_outcome = variable.execute_local_operation(&first_context).unwrap();
    let (first_return, first_action) = first_outcome.into_parts();
    let RollbackAction::Variable(first_action) = first_action else {
        panic!("expected a variable rollback action");
    };
    let ReturnType::Variable(first_previous_value) = first_return else {
        panic!("expected the initial variable value");
    };
    let VariableRollbackAction::Restore {
        previous: first_previous_state,
    } = &first_action;
    assert_eq!(first_previous_value.as_ref(), b"null");
    assert!(std::ptr::eq(
        first_previous_value.as_ref(),
        first_previous_state.value()
    ));
    assert!(first_previous_state.timestamp().is_initial());

    let second_operation = variable_set_operation(b"second", 2);
    let second_context = OperationContext::try_new(&second_operation, &cuid, None).unwrap();
    let second_outcome = variable.execute_local_operation(&second_context).unwrap();
    let (second_return, second_action) = second_outcome.into_parts();
    let RollbackAction::Variable(second_action) = second_action else {
        panic!("expected a variable rollback action");
    };
    let ReturnType::Variable(previous_value) = second_return else {
        panic!("expected the previous variable value");
    };
    let VariableRollbackAction::Restore {
        previous: previous_state,
    } = &second_action;
    assert_eq!(previous_value.as_ref(), b"first");
    assert!(std::ptr::eq(
        previous_value.as_ref(),
        previous_state.value()
    ));
    assert_eq!(variable.value(), b"second");
    assert_eq!(variable.timestamp(), second_context.timestamp());

    variable.apply_rollback_action(second_action).unwrap();
    assert_eq!(variable.value(), b"first");
    assert_eq!(variable.timestamp(), first_context.timestamp());

    variable.apply_rollback_action(first_action).unwrap();
    assert_eq!(variable.value(), b"null");
    assert!(variable.timestamp().is_initial());
}

#[test]
fn can_execute_remote_variable_sets_with_lww_precedence() {
    let mut variable = VariableCrdt::default();
    let cuid = Cuid::try_from("0000000000000001").unwrap();
    let winning_operation = variable_set_operation(b"winning", 2);
    let winning_context = OperationContext::try_new(&winning_operation, &cuid, None).unwrap();
    variable.execute_remote_operation(&winning_context).unwrap();

    let stale_operation = variable_set_operation(b"stale", 1);
    let stale_context = OperationContext::try_new(&stale_operation, &cuid, None).unwrap();
    variable.execute_remote_operation(&stale_context).unwrap();

    assert_eq!(variable.value(), b"winning");
    assert_eq!(variable.timestamp(), winning_context.timestamp());
}

#[test]
fn can_reject_a_local_variable_set_without_a_newer_timestamp() {
    let mut variable = VariableCrdt::default();
    let cuid = Cuid::try_from("0000000000000001").unwrap();
    let winning_timestamp = Timestamp::new(2, &cuid);
    apply_set(&mut variable, b"winning", &winning_timestamp).unwrap();
    let stale_operation = variable_set_operation(b"winning", 1);
    let stale_context = OperationContext::try_new(&stale_operation, &cuid, None).unwrap();

    let error = variable
        .execute_local_operation(&stale_context)
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("did not advance the winning timestamp")
    );
    assert_eq!(variable.value(), b"winning");
    assert_eq!(variable.timestamp(), &winning_timestamp);
}

#[test]
fn can_reject_non_variable_operations() {
    let mut variable = VariableCrdt::default();
    let mut operation = Operation::new_counter_increase(1);
    operation.set_lamport(1);
    let context = OperationContext::try_new(&operation, &Cuid::default(), None).unwrap();

    assert!(variable.execute_local_operation(&context).is_err());
    assert!(variable.execute_remote_operation(&context).is_err());
    assert_eq!(variable.value(), b"null");
    assert!(variable.timestamp().is_initial());
}

#[test]
fn can_round_trip_an_initial_null_variable_snapshot() {
    let variable = VariableCrdt::default();

    let serialized = variable
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    let decoded = VariableCrdt::decode_snapshot(&serialized, Default::default(), None).unwrap();

    assert_eq!(&serialized[..4], b"QTSN");
    assert_eq!(decoded, variable);
}

#[test]
fn can_round_trip_a_variable_snapshot_with_its_winning_timestamp() {
    let mut variable = VariableCrdt::default();
    let timestamp = timestamp(7, "0000000000000001");
    for value in [
        br#"{ "name": "qortoo", "number": 1e400 }"#.as_slice(),
        b"18446744073709551616",
        format!("{}null{}", "[".repeat(130), "]".repeat(130)).as_bytes(),
    ] {
        apply_set(&mut variable, value, &timestamp).unwrap();

        let serialized = variable
            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap();
        let decoded = VariableCrdt::decode_snapshot(&serialized, Default::default(), None).unwrap();

        assert_eq!(decoded.value(), value);
        assert_eq!(decoded, variable);
        variable = VariableCrdt::default();
    }
}

#[test]
fn can_preserve_the_real_timestamp_of_an_explicit_null_set() {
    let explicit_timestamp = timestamp(7, "0000000000000001");
    let mut source = VariableCrdt::default();
    apply_set(&mut source, b"null", &explicit_timestamp).unwrap();
    let serialized = source
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    let variable = VariableCrdt::decode_snapshot(&serialized, Default::default(), None).unwrap();

    assert_eq!(variable.value(), b"null");
    assert_eq!(variable.timestamp(), &explicit_timestamp);
    assert!(!variable.timestamp().is_initial());
}

#[test]
fn can_reject_truncated_variable_snapshots() {
    let bytes = VariableCrdt::default()
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    for end in 0..bytes.len() {
        assert!(VariableCrdt::decode_snapshot(&bytes[..end], Default::default(), None).is_err());
    }
}
