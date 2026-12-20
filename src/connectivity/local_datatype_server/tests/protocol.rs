use super::*;
use crate::SnapshotLimits;

fn push_no_change(_push: &mut PushPullPack) {}

#[rstest]
#[case::uncreated(false)]
#[case::created(true)]
fn can_reject_deletion_with_transactions_without_changing_backend_state(#[case] created: bool) {
    use crate::datatypes::{wired::WiredDatatype, wired_interceptor::WiredInterceptor};

    let attr = new_attribute!(DataType::Counter);
    let wired = WiredDatatype::new_arc_for_test(
        attr.clone(),
        DatatypeState::Creating,
        WiredInterceptor::new_arc(),
    );
    let mut server = test_server(&attr);
    let (sender, receiver) = crossbeam_channel::unbounded();
    server
        .registrations
        .insert(wired.cuid(), ClientRegistration::new(&wired, sender));
    let mut pushed = PushPullPack::with_sub_gen(
        &attr,
        DatatypeState::Creating,
        wired.subscription_identity().1,
    );
    if created {
        pushed.transactions = vec![transaction(
            &pushed.cuid,
            1,
            Operation::new_counter_increase(7),
        )];
        assert!(server.process(&pushed, false).unwrap().error.is_none());
        pushed.state = DatatypeState::Subscribed;
        pushed.checkpoint.sseq = 1;
        pushed.transactions.clear();
        assert!(server.process(&pushed, false).unwrap().error.is_none());
    }
    let duid = server.duid.clone();
    let crdt = server
        .synced
        .crdt
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    let lamport = server.synced.lamport;
    let sseq = server.synced.sseq_at_server;
    let history = server.synced.history.clone();
    let checkpoints = server.synced.checkpoints.clone();
    let sseq_history_prunable = server.synced.sseq_history_prunable();
    let sseq_history_pruned = server.synced.sseq_history_pruned;

    pushed.state = DatatypeState::Destroying;
    pushed.checkpoint = CheckPoint::default();
    pushed.transactions = vec![transaction(
        &pushed.cuid,
        if created { 2 } else { 1 },
        Operation::new_counter_increase(10),
    )];
    let pulled = server.process(&pushed, false).unwrap();
    if created {
        let Some(PushPullError::ProtocolViolation(message)) = pulled.error else {
            panic!("expected deletion payload rejection");
        };
        assert_eq!(
            message,
            "deletion must not include transactions, a snapshot, or more pages"
        );
        assert_eq!(pulled.state, DatatypeState::Subscribed);
    } else {
        assert!(matches!(
            pulled.error,
            Some(PushPullError::ResourceNotFound(_))
        ));
        assert_eq!(pulled.state, DatatypeState::Disabled);
    }
    assert!(pulled.transactions.is_empty());
    assert!(pulled.snapshot_transaction.is_none());
    assert_eq!(server.synced.sseq_history_prunable(), sseq_history_prunable);
    assert_eq!(server.duid, duid);
    assert_eq!(server.is_created(), created);
    assert_eq!(
        server
            .synced
            .crdt
            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap(),
        crdt
    );
    assert_eq!(server.synced.lamport, lamport);
    assert_eq!(server.synced.sseq_at_server, sseq);
    assert_eq!(server.synced.history, history);
    assert_eq!(server.synced.sseq_history_pruned, sseq_history_pruned);
    assert_eq!(server.synced.checkpoints, checkpoints);
    assert_eq!(server.registrations.len(), 1);
    assert!(Arc::ptr_eq(
        &server.get_wired_datatype(&pushed.cuid).unwrap(),
        &wired
    ));
    assert!(receiver.is_empty());
}

#[rstest]
#[case::duplicate(&[2, 3, 3, 4])]
#[case::backward_sequence(&[2, 3, 2, 4])]
fn can_reject_nonsequential_new_transactions_without_publishing_batch(#[case] sequences: &[u64]) {
    let attr = new_attribute!(DataType::Counter);
    let mut server = test_server(&attr);
    let mut pushed = PushPullPack::new(&attr, DatatypeState::Creating);
    let accepted = transaction(&pushed.cuid, 1, Operation::new_counter_increase(7));
    pushed.transactions = vec![accepted.clone()];
    assert!(server.process(&pushed, false).unwrap().error.is_none());
    let before = server
        .synced
        .crdt
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    let history = server.synced.history.clone();
    let checkpoints = server.synced.checkpoints.clone();

    pushed.state = DatatypeState::Subscribed;
    pushed.checkpoint.sseq = 1;
    pushed.transactions = sequences
        .iter()
        .enumerate()
        .map(|(index, &cseq)| {
            transaction(
                &pushed.cuid,
                cseq,
                Operation::new_counter_increase(index as i64 + 10),
            )
        })
        .collect();
    let failed = server.process(&pushed, false).unwrap();
    assert!(matches!(
        failed.error,
        Some(PushPullError::ProtocolViolation(_))
    ));
    assert_eq!(
        server
            .synced
            .crdt
            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap(),
        before
    );
    assert_eq!(server.synced.history, history);
    assert_eq!(server.synced.sseq_history_pruned, 0);
    assert_eq!(server.synced.checkpoints, checkpoints);
    assert_eq!(server.synced.sseq_at_server, 1);
    assert_eq!(server.synced.lamport, 1);

    // A retry may still include transactions accepted by an earlier request.
    pushed.transactions = vec![
        accepted,
        transaction(&pushed.cuid, 2, Operation::new_counter_increase(10)),
        transaction(&pushed.cuid, 3, Operation::new_counter_increase(20)),
    ];
    assert!(server.process(&pushed, false).unwrap().error.is_none());
    assert_eq!(server.synced.crdt.as_counter().unwrap().value(), 37);
    assert_eq!(server.synced.history.len(), 2);
    assert_eq!(server.synced.sseq_history_pruned, 1);
    assert_eq!(server.synced.sseq_at_server, 3);
    assert_eq!(
        server.synced.checkpoints[&pushed.cuid].checkpoint(),
        CheckPoint::new(1, 3)
    );
}

#[rstest]
#[case(DataType::Counter)]
#[case(DataType::Variable)]
#[case(DataType::Map)]
#[case(DataType::List)]
fn can_reject_a_late_batch_failure_without_advancing_backend_state(#[case] data_type: DataType) {
    let attr = new_attribute!(data_type);
    let mut server = test_server(&attr);
    let operation = |value: i64| match data_type {
        DataType::Counter => Operation::new_counter_increase(value),
        DataType::Variable => {
            Operation::new_variable_set(value.to_string().as_bytes().try_into().unwrap())
        }
        DataType::List => {
            Operation::new_list_insert(None, vec![value.to_string().as_bytes().try_into().unwrap()])
        }
        DataType::Map if value == 10 => Operation::new_map_remove("key".into()),
        DataType::Map => Operation::new_map_put(
            "key".into(),
            value.to_string().as_bytes().try_into().unwrap(),
        ),
    };
    let mut pushed = PushPullPack::new(&attr, DatatypeState::Creating);
    // Start Map with an approved tombstone that both new transactions overwrite.
    let (initial, next) = if data_type == DataType::Map {
        (10, 7)
    } else {
        (7, 10)
    };
    pushed.transactions = vec![transaction(&pushed.cuid, 1, operation(initial))];
    assert!(server.process(&pushed, false).unwrap().error.is_none());
    if let Some(map) = server.synced.crdt.as_map() {
        assert_eq!(map.tombstone_sseq("key"), Some(1));
    }
    let state_bytes = server.synced.crdt.logical_state_bytes();
    let before = server
        .synced
        .crdt
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    let history = server.synced.history.clone();
    let checkpoints = server.synced.checkpoints.clone();
    pushed.state = DatatypeState::Subscribed;
    pushed.transactions = vec![
        transaction(&pushed.cuid, 2, operation(next)),
        transaction(&pushed.cuid, 3, operation(20)),
    ];
    let mut invalid = Operation::new_snapshot(Vec::new().into_boxed_slice());
    invalid.set_lamport(50);
    Arc::make_mut(&mut pushed.transactions[1]).push_operation(invalid);
    let failed = server.process(&pushed, false).unwrap();
    assert!(matches!(
        failed.error,
        Some(PushPullError::ProtocolViolation(_))
    ));
    assert_eq!(
        server
            .synced
            .crdt
            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap(),
        before
    );
    assert_eq!(server.synced.crdt.logical_state_bytes(), state_bytes);
    assert_eq!(server.synced.history, history);
    assert_eq!(server.synced.sseq_history_pruned, 0);
    assert_eq!(server.synced.checkpoints, checkpoints);
    assert_eq!(server.synced.sseq_at_server, 1);
    assert_eq!(server.synced.lamport, 1);

    Arc::make_mut(&mut pushed.transactions[1]).operations.pop();
    assert!(server.process(&pushed, false).unwrap().error.is_none());
    assert_eq!(server.synced.sseq_at_server, 3);
    assert_eq!(server.synced.lamport, 3);
    let after = server
        .synced
        .crdt
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    assert!(server.process(&pushed, false).unwrap().error.is_none());
    pushed.transactions.clear();
    assert!(server.process(&pushed, false).unwrap().error.is_none());
    assert_eq!(
        server
            .synced
            .crdt
            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap(),
        after
    );
    assert_eq!(server.synced.history.len(), 3);
    assert_eq!(server.synced.sseq_at_server, 3);
}

#[derive(Clone, Copy, Debug)]
enum CreationMutation {
    WrongOperation,
    WrongOrigin,
    SequenceGap,
    ZeroLamport,
    NilDuid,
}

#[rstest]
#[case::wrong_operation(CreationMutation::WrongOperation, DatatypeState::Creating)]
#[case::wrong_origin(CreationMutation::WrongOrigin, DatatypeState::Creating)]
#[case::sequence_gap(CreationMutation::SequenceGap, DatatypeState::Creating)]
#[case::zero_lamport(CreationMutation::ZeroLamport, DatatypeState::Creating)]
#[case::nil_duid(CreationMutation::NilDuid, DatatypeState::Creating)]
#[case::nil_duid_subscribe_or_create(
    CreationMutation::NilDuid,
    DatatypeState::SubscribingOrCreating
)]
fn can_keep_a_failed_creation_unpublished(
    #[case] mutation: CreationMutation,
    #[case] state: DatatypeState,
) {
    let attr = new_attribute!(DataType::Counter);
    let mut server = test_server(&attr);
    let mut pushed = PushPullPack::new(&attr, state);
    let mut tx = (*transaction(&pushed.cuid, 1, Operation::new_counter_increase(7))).clone();
    match mutation {
        CreationMutation::WrongOperation => {
            let mut invalid = Operation::new_variable_set(b"7".as_slice().try_into().unwrap());
            invalid.set_lamport(2);
            tx.push_operation(invalid);
        }
        CreationMutation::WrongOrigin => tx.cuid = crate::types::uid::Cuid::new(),
        CreationMutation::SequenceGap => tx.cseq = 2,
        CreationMutation::ZeroLamport => tx.operations[0].set_lamport(0),
        CreationMutation::NilDuid => pushed.duid = Duid::new_nil(),
    }
    pushed.transactions.push(Arc::new(tx));
    let duid = server.duid.clone();
    assert!(server.process(&pushed, false).unwrap().error.is_some());
    assert!(!server.is_created());
    assert_eq!(server.duid, duid);
    assert!(server.synced.history.is_empty());
    assert!(server.synced.checkpoints.is_empty());
    assert_eq!(server.synced.crdt.as_counter().unwrap().value(), 0);
    assert_eq!(server.synced.lamport, 0);
    assert_eq!(server.synced.sseq_at_server, 0);
    pushed.duid = attr.get_duid();
    pushed.transactions = vec![transaction(
        &pushed.cuid,
        1,
        Operation::new_counter_increase(7),
    )];
    assert!(server.process(&pushed, false).unwrap().error.is_none());
    assert_eq!(server.synced.crdt.as_counter().unwrap().value(), 7);
    assert!(server.is_created());
}

#[rstest]
#[case::create(false)]
#[case::subscribe_or_create(true)]
fn can_subscribe_before_the_creator_applies_its_accepted_response(
    #[case] create_or_subscribe: bool,
) {
    let f = TestFixture::new(get_test_ids!());
    let creator = f.client("creator");
    let subscriber = f.client("subscriber");
    let builder = if create_or_subscribe {
        creator.subscribe_or_create_datatype(f.key.clone())
    } else {
        creator.create_datatype(f.key.clone())
    };
    let source = builder.build_counter().unwrap();
    source.increase_by(7).unwrap();
    let interceptor = f.interceptor(&creator);
    interceptor
        .set_after_pull(|_| Err(DatatypeError::SyncFailed("response lost".into()).mapping()));
    assert!(source.sync().is_err());
    assert_eq!(source.get_server_version(), 0);
    let replica = f.subscribe_counter(&subscriber);
    replica.sync().unwrap();
    assert_eq!(replica.get_value(), 7);
    assert_eq!(replica.get_server_version(), 1);
    replica.increase_by(3).unwrap();
    replica.sync().unwrap();
    interceptor.set_after_pull(|_| Ok(()));
    source.sync().unwrap();
    replica.sync().unwrap();
    assert_eq!(source.get_value(), 10);
    assert_eq!(replica.get_value(), 10);
    assert_eq!(source.get_server_version(), 2);
}

fn push_set_readonly(push: &mut PushPullPack) {
    push.is_readonly = true;
}
fn push_set_new_duid(push: &mut PushPullPack) {
    push.duid = Duid::new();
}
fn push_set_variable_type(push: &mut PushPullPack) {
    push.r#type = DataType::Variable;
}
fn push_set_disabled_state(push: &mut PushPullPack) {
    push.state = DatatypeState::Disabled;
}
fn push_add_transaction(push: &mut PushPullPack) {
    push.transactions.push(Arc::new(Transaction::default()));
}

fn assert_push_pull_pack(
    pulled: &PushPullPack,
    is_readonly: bool,
    cp: CheckPoint,
    error: Option<PushPullError>,
    tx_len: usize,
) {
    assert_eq!(pulled.is_readonly, is_readonly);
    assert_eq!(pulled.checkpoint, cp);
    if error.is_some() {
        assert_eq!(pulled.state, DatatypeState::Disabled);
    } else {
        assert_eq!(pulled.state, DatatypeState::Subscribed);
    }

    assert_eq!(pulled.error, error);
    assert_eq!(pulled.transactions.len(), tx_len);
}

#[derive(Clone, Copy, Debug)]
enum CreatingScenario {
    Readonly,
    Normal,
    DuplicateRetry,
    AlreadyCreatedDifferentDuid,
}

struct CreatingExpectation {
    pre_create: bool,
    modify_push: fn(&mut PushPullPack),
    is_readonly: bool,
    error: Option<PushPullError>,
    checkpoint: CheckPoint,
    is_created: bool,
    history_len: usize,
}

impl CreatingScenario {
    fn expectation(self) -> CreatingExpectation {
        match self {
            Self::Readonly => CreatingExpectation {
                pre_create: false,
                modify_push: push_set_readonly,
                is_readonly: true,
                error: Some(PushPullError::ReadonlyViolation),
                checkpoint: CheckPoint::new(0, 0),
                is_created: false,
                history_len: 0,
            },
            Self::Normal => CreatingExpectation {
                pre_create: false,
                modify_push: push_no_change,
                is_readonly: false,
                error: None,
                checkpoint: CheckPoint::new(10, 10),
                is_created: true,
                history_len: 10,
            },
            Self::DuplicateRetry => CreatingExpectation {
                pre_create: true,
                modify_push: push_no_change,
                is_readonly: false,
                error: None,
                checkpoint: CheckPoint::new(10, 10),
                is_created: true,
                history_len: 10,
            },
            Self::AlreadyCreatedDifferentDuid => CreatingExpectation {
                pre_create: true,
                modify_push: push_set_new_duid,
                is_readonly: false,
                error: Some(PushPullError::CreateFailed(
                    "datatype already exists".to_string(),
                )),
                checkpoint: CheckPoint::new(0, 0),
                is_created: true,
                history_len: 10,
            },
        }
    }
}

#[rstest]
#[case::readonly(CreatingScenario::Readonly)]
#[case::normal(CreatingScenario::Normal)]
#[case::duplicate(CreatingScenario::DuplicateRetry)]
#[case::already_created(CreatingScenario::AlreadyCreatedDifferentDuid)]
#[instrument]
fn can_process_creating(#[case] scenario: CreatingScenario) {
    let exp = scenario.expectation();
    let f = TestFixture::new(get_test_ids!());
    let client1 = f.client(get_test_func_name!());
    let counter1 = f.create_counter(&client1);
    for i in 0..10 {
        counter1.increase_by(i).unwrap();
    }

    let server = f.server();
    let wired_interceptor1 = f.interceptor(&client1);

    if exp.pre_create {
        wired_interceptor1.set_after_pull(|_pull| {
            Err(ConnectivityError::TimedOut("".to_owned())
                .to_datatype_error()
                .mapping())
        });
        let _ = counter1.sync();
        assert!(server.read().is_created());
    }

    let expected_error_for_pull = exp.error.clone();
    let modify_push = exp.modify_push;

    wired_interceptor1
        .set_before_push(move |push| {
            modify_push(push);
        })
        .set_after_pull(move |pull| {
            assert_push_pull_pack(
                pull,
                exp.is_readonly,
                exp.checkpoint,
                expected_error_for_pull.clone(),
                0,
            );
            Ok(())
        });

    let sync_result = counter1.sync();
    if let Some(ref sppe) = exp.error {
        let err = sync_result.unwrap_err();
        if matches!(sppe, PushPullError::ReadonlyViolation) {
            assert!(matches!(err, DatatypeError::ReadonlyViolation));
        } else {
            assert!(matches!(err, DatatypeError::ServerRejected(_)));
        }
        assert_eq!(counter1.get_state(), DatatypeState::Disabled);
    } else {
        assert!(sync_result.is_ok());
        assert_eq!(counter1.get_state(), DatatypeState::Subscribed);
    }
    assert_eq!(server.read().is_created(), exp.is_created);
    assert_eq!(server.read().synced.history.len(), exp.history_len);
}

#[derive(Clone, Copy, Debug)]
enum SubscribingScenario {
    Success,
    NotCreated,
    TypeMismatch,
    WithTransactions,
}

struct SubscribingExpectation {
    creator_sync: bool,
    modify_push: fn(&mut PushPullPack),
    error: Option<PushPullError>,
    checkpoint: CheckPoint,
}

impl SubscribingScenario {
    fn expectation(self) -> SubscribingExpectation {
        match self {
            Self::Success => SubscribingExpectation {
                creator_sync: true,
                modify_push: push_no_change,
                error: None,
                checkpoint: CheckPoint::new(5, 0),
            },
            Self::NotCreated => SubscribingExpectation {
                creator_sync: false,
                modify_push: push_no_change,
                error: Some(PushPullError::ResourceNotFound("".to_string())),
                checkpoint: CheckPoint::new(0, 0),
            },
            Self::TypeMismatch => SubscribingExpectation {
                creator_sync: true,
                modify_push: push_set_variable_type,
                error: Some(PushPullError::ResourceNotFound("".to_string())),
                checkpoint: CheckPoint::new(0, 0),
            },
            Self::WithTransactions => SubscribingExpectation {
                creator_sync: true,
                modify_push: push_add_transaction,
                error: Some(PushPullError::ProtocolViolation("".to_string())),
                checkpoint: CheckPoint::new(0, 0),
            },
        }
    }
}

#[rstest]
#[case::success(SubscribingScenario::Success)]
#[case::not_created(SubscribingScenario::NotCreated)]
#[case::type_mismatch(SubscribingScenario::TypeMismatch)]
#[case::with_transactions(SubscribingScenario::WithTransactions)]
#[instrument]
fn can_process_subscribing(#[case] scenario: SubscribingScenario) {
    let exp = scenario.expectation();
    let f = TestFixture::new(get_test_ids!());

    let client1 = f.client(f.key.clone());
    let client2 = f.client(f.key.clone());

    let counter1 = f.create_counter(&client1);
    for i in 0..5 {
        counter1.increase_by(i).unwrap();
    }

    if exp.creator_sync {
        assert!(counter1.sync().is_ok());
        assert_eq!(counter1.get_state(), DatatypeState::Subscribed);
    }

    let counter2 = f.subscribe_counter(&client2);
    let interceptor2 = f.interceptor(&client2);

    let expected_error_for_pull = exp.error.clone();
    let modify_push = exp.modify_push;

    interceptor2
        .set_before_push(move |push| {
            modify_push(push);
        })
        .set_after_pull(move |pull| {
            assert_push_pull_pack(
                pull,
                false,
                exp.checkpoint,
                expected_error_for_pull.clone(),
                0,
            );
            Ok(())
        });

    let sync_result = counter2.sync();
    if exp.error.is_some() {
        let err = sync_result.unwrap_err();
        assert!(matches!(err, DatatypeError::ServerRejected(_)));
        assert_eq!(counter2.get_state(), DatatypeState::Disabled);
    } else {
        assert!(sync_result.is_ok());
        assert_eq!(counter1.get_value(), counter2.get_value());
        assert_eq!(counter2.get_state(), DatatypeState::Subscribed);
        assert_ne!(
            counter1.get_attr().get_cuid(),
            counter2.get_attr().get_cuid()
        );
        assert_eq!(
            counter1.get_attr().get_duid(),
            counter2.get_attr().get_duid()
        );
    }
}

#[test]
#[instrument]
fn can_reject_readonly_unsubscribing_with_transactions() {
    let f = TestFixture::new(get_test_ids!());

    let client = f.client("client");
    let counter = f.create_counter(&client);
    counter.sync().unwrap();
    counter.increase().unwrap();
    counter.unsubscribe().unwrap();

    let interceptor = f.interceptor(&client);
    interceptor
        .set_before_push(push_set_readonly)
        .set_after_pull(|pull| {
            assert_eq!(pull.state, DatatypeState::Disabled);
            assert_eq!(pull.error, Some(PushPullError::ReadonlyViolation));
            Ok(())
        });

    assert!(matches!(
        counter.sync().unwrap_err(),
        DatatypeError::ReadonlyViolation
    ));
    assert_eq!(counter.get_state(), DatatypeState::Disabled);
    assert!(
        f.connectivity
            .get_local_datatype_server(&f.resource_id)
            .is_none()
    );
    assert!(client.get_datatype(counter.get_key()).is_none());
}

#[derive(Clone, Copy, Debug)]
enum SubscribedPushScenario {
    Normal,
    ReadonlyWithTransactions,
    ReadonlyNoTransactions,
    PullFromAnotherClient,
}

struct SubscribedPushExpectation {
    extra_ops: i64,
    use_subscriber: bool,
    modify_push: fn(&mut PushPullPack),
    is_readonly: bool,
    error: Option<PushPullError>,
    checkpoint: CheckPoint,
    tx_len: usize,
}

impl SubscribedPushScenario {
    fn expectation(self) -> SubscribedPushExpectation {
        match self {
            Self::Normal => SubscribedPushExpectation {
                extra_ops: 5,
                use_subscriber: false,
                modify_push: push_no_change,
                is_readonly: false,
                error: None,
                checkpoint: CheckPoint::new(10, 10),
                tx_len: 0,
            },
            Self::ReadonlyWithTransactions => SubscribedPushExpectation {
                extra_ops: 5,
                use_subscriber: false,
                modify_push: push_set_readonly,
                is_readonly: true,
                error: Some(PushPullError::ReadonlyViolation),
                checkpoint: CheckPoint::new(0, 0),
                tx_len: 0,
            },
            Self::ReadonlyNoTransactions => SubscribedPushExpectation {
                extra_ops: 0,
                use_subscriber: false,
                modify_push: push_set_readonly,
                is_readonly: true,
                error: None,
                checkpoint: CheckPoint::new(5, 5),
                tx_len: 0,
            },
            Self::PullFromAnotherClient => SubscribedPushExpectation {
                extra_ops: 3,
                use_subscriber: true,
                modify_push: push_no_change,
                is_readonly: false,
                error: None,
                checkpoint: CheckPoint::new(8, 0),
                tx_len: 3,
            },
        }
    }
}

#[rstest]
#[case::normal(SubscribedPushScenario::Normal)]
#[case::readonly_with_transactions(SubscribedPushScenario::ReadonlyWithTransactions)]
#[case::readonly_no_transactions(SubscribedPushScenario::ReadonlyNoTransactions)]
#[case::pull_from_another_client(SubscribedPushScenario::PullFromAnotherClient)]
#[instrument]
fn can_process_subscribe(#[case] scenario: SubscribedPushScenario) {
    let exp = scenario.expectation();
    let f = TestFixture::new(get_test_ids!());

    let client1 = f.client("client1");
    let counter1 = client1
        .subscribe_or_create_datatype(f.key.clone())
        .build_counter()
        .unwrap();
    for i in 0..5 {
        counter1.increase_by(i).unwrap();
    }
    assert!(counter1.sync().is_ok());
    assert_eq!(counter1.get_state(), DatatypeState::Subscribed);

    let client2;
    let counter2;
    let (target_client, target_counter) = if exp.use_subscriber {
        client2 = f.client("client2");
        counter2 = f.subscribe_counter(&client2);
        assert!(counter2.sync().is_ok());
        assert_eq!(counter2.get_state(), DatatypeState::Subscribed);

        for i in 0..exp.extra_ops {
            counter1.increase_by(i).unwrap();
        }
        assert!(counter1.sync().is_ok());
        (&client2, &counter2)
    } else {
        for i in 0..exp.extra_ops {
            counter1.increase_by(i).unwrap();
        }
        (&client1, &counter1)
    };

    let interceptor = f.interceptor(target_client);
    let expected_error_for_pull = exp.error.clone();
    let modify_push = exp.modify_push;
    interceptor
        .set_before_push(move |push| {
            modify_push(push);
        })
        .set_after_pull(move |pull| {
            assert_push_pull_pack(
                pull,
                exp.is_readonly,
                exp.checkpoint,
                expected_error_for_pull.clone(),
                exp.tx_len,
            );
            Ok(())
        });

    check_error(exp.error.as_ref(), target_counter);
}

fn check_error(expected_error: Option<&PushPullError>, counter: &Counter) {
    let sync_result = counter.sync();
    if expected_error.is_some() {
        assert!(matches!(
            sync_result.unwrap_err(),
            DatatypeError::ReadonlyViolation
        ));
        assert_eq!(counter.get_state(), DatatypeState::Disabled);
    } else {
        assert!(sync_result.is_ok());
        assert_eq!(counter.get_state(), DatatypeState::Subscribed);
    }
}

#[test]
#[instrument]
fn can_reject_type_mismatch_in_subscribed_push() {
    let f = TestFixture::new(get_test_ids!());
    let client = f.client(get_test_func_name!());
    let counter = f.create_counter(&client);
    counter.sync().unwrap();
    assert_eq!(counter.get_state(), DatatypeState::Subscribed);

    // Simulate a client sending a push with a different DataType after subscription.
    let interceptor = f.interceptor(&client);
    interceptor.set_before_push(push_set_variable_type);

    let result = counter.sync();
    assert!(matches!(
        result.unwrap_err(),
        DatatypeError::ServerRejected(_)
    ));
    assert_eq!(counter.get_state(), DatatypeState::Disabled);
}

#[test]
#[instrument]
fn can_reject_push_from_disabled_client() {
    let f = TestFixture::new(get_test_ids!());
    let client = f.client(get_test_func_name!());
    let counter = f.create_counter(&client);
    counter.sync().unwrap();
    assert_eq!(counter.get_state(), DatatypeState::Subscribed);

    // Simulate a buggy or malicious client sending a push with Disabled state.
    let interceptor = f.interceptor(&client);
    interceptor.set_before_push(push_set_disabled_state);

    let result = counter.sync();
    assert!(matches!(
        result.unwrap_err(),
        DatatypeError::ServerRejected(_)
    ));
    assert_eq!(counter.get_state(), DatatypeState::Disabled);
}

#[test]
fn can_fence_previous_subscription_and_retry_without_reapplying_transactions() {
    let attr = new_attribute!(DataType::Counter);
    let mut server = test_server(&attr);
    let mut push = PushPullPack::new(&attr, DatatypeState::Creating);
    push.transactions = vec![transaction(
        &push.cuid,
        1,
        Operation::new_counter_increase(1),
    )];
    assert!(server.process(&push, false).unwrap().error.is_none());
    let mut retry = PushPullPack::with_sub_gen(&attr, DatatypeState::Subscribing, push.sub_gen);
    assert!(server.process(&retry, false).unwrap().error.is_none());

    push.state = DatatypeState::Subscribed;
    push.transactions.push(transaction(
        &push.cuid,
        2,
        Operation::new_counter_increase(2),
    ));
    assert!(server.process(&push, false).unwrap().error.is_none());
    assert_eq!(server.synced.sseq_at_server, 2);
    assert!(server.process(&push, false).unwrap().error.is_none());
    assert_eq!(server.synced.sseq_at_server, 2);
    let old_id = push.sub_gen;
    push.transactions.clear();
    push.state = DatatypeState::Unsubscribing;
    push.checkpoint.sseq = 2;
    assert!(server.process(&push, false).unwrap().error.is_none());
    retry.sub_gen = attr.client_common.next_sub_gen();
    retry.checkpoint = CheckPoint::default();
    assert!(server.process(&retry, false).unwrap().error.is_none());
    push.sub_gen = old_id;
    push.state = DatatypeState::Subscribed;
    assert!(server.process(&push, false).unwrap().error.is_some());
    push.state = DatatypeState::Unsubscribing;
    assert!(server.process(&push, false).unwrap().error.is_some());
    assert!(server.synced.has_active_subscription(&push.cuid));
    assert!(server.process(&retry, false).unwrap().error.is_none());
}

#[rstest]
#[case::subscribe(DatatypeState::Subscribing)]
#[case::subscribe_or_create(DatatypeState::SubscribingOrCreating)]
fn can_replace_only_with_a_valid_new_subscription_generation(#[case] state: DatatypeState) {
    let attr = new_attribute!(DataType::Counter);
    let mut server = test_server(&attr);
    let mut old = PushPullPack::new(&attr, DatatypeState::Creating);
    old.transactions = vec![transaction(
        &old.cuid,
        1,
        Operation::new_counter_increase(7),
    )];
    assert!(server.process(&old, false).unwrap().error.is_none());
    old.state = DatatypeState::Subscribed;
    old.checkpoint = CheckPoint::new(1, 1);
    old.sseq_gc_safe = 1;
    old.transactions.clear();
    assert!(server.process(&old, false).unwrap().error.is_none());
    let previous = server.synced.checkpoints.clone();
    let mut new = PushPullPack::new(&attr, DatatypeState::Subscribed);
    assert!(matches!(
        server.process(&new, false).unwrap().error,
        Some(PushPullError::MissingSubscription(_))
    ));
    assert_eq!(server.synced.checkpoints, previous);
    assert_eq!(
        server.max_sub_gens.get(&old.cuid).copied(),
        Some(old.sub_gen)
    );

    new.state = state;
    if state == DatatypeState::SubscribingOrCreating {
        new.duid = Duid::new();
    }
    new.checkpoint.sseq = 2;
    assert!(matches!(
        server.process(&new, false).unwrap().error,
        Some(PushPullError::ProtocolViolation(_))
    ));
    assert_eq!(server.synced.checkpoints, previous);
    assert_eq!(
        server.max_sub_gens.get(&old.cuid).copied(),
        Some(old.sub_gen)
    );
    new.checkpoint = CheckPoint::default();
    new.transactions = vec![transaction(
        &new.cuid,
        2,
        Operation::new_counter_increase(10),
    )];
    assert!(matches!(
        server.process(&new, false).unwrap().error,
        Some(PushPullError::ProtocolViolation(_))
    ));
    assert_eq!(server.synced.checkpoints, previous);
    assert_eq!(
        server.max_sub_gens.get(&old.cuid).copied(),
        Some(old.sub_gen)
    );
    assert_eq!(server.synced.crdt.as_counter().unwrap().value(), 7);

    new.transactions.clear();
    let snapshot = server.process(&new, false).unwrap();
    assert!(snapshot.error.is_none());
    assert!(snapshot.snapshot_transaction.is_some());
    new.duid = snapshot.duid;
    let checkpoint = &server.synced.checkpoints[&new.cuid];
    assert_eq!(
        server.max_sub_gens.get(&new.cuid).copied(),
        Some(new.sub_gen)
    );
    assert_eq!(checkpoint.cseq_at_server, 0);
    assert_eq!(server.synced.crdt.as_counter().unwrap().value(), 7);
    for state in [
        DatatypeState::Creating,
        DatatypeState::Subscribing,
        DatatypeState::SubscribingOrCreating,
        DatatypeState::Subscribed,
        DatatypeState::Unsubscribing,
    ] {
        old.state = state;
        let checkpoints = server.synced.checkpoints.clone();
        assert!(matches!(
            server.process(&old, false).unwrap().error,
            Some(PushPullError::MissingSubscription(_))
        ));
        assert_eq!(server.synced.checkpoints, checkpoints);
    }
    new.state = DatatypeState::Subscribed;
    new.checkpoint.sseq = 1;
    new.transactions = vec![transaction(
        &new.cuid,
        1,
        Operation::new_counter_increase(3),
    )];
    assert!(server.process(&new, false).unwrap().error.is_none());
    assert!(server.process(&new, false).unwrap().error.is_none());
    assert_eq!(server.synced.crdt.as_counter().unwrap().value(), 10);
    let progress = server.synced.checkpoints.clone();
    new.state = state;
    new.checkpoint.cseq = 1;
    new.transactions.clear();
    let retry = server.process(&new, false).unwrap();
    assert!(retry.error.is_none());
    assert_eq!(retry.checkpoint.cseq, 1);
    assert_eq!(server.synced.checkpoints, progress);
}

#[test]
fn can_fence_retired_generations_and_accept_a_fresh_subscription() {
    let attr = new_attribute!(DataType::Counter);
    let mut server = test_server(&attr);
    let mut old = PushPullPack::new(&attr, DatatypeState::Creating);
    assert!(server.process(&old, false).unwrap().error.is_none());
    let mut new = PushPullPack::new(&attr, DatatypeState::Subscribing);
    assert!(server.process(&new, false).unwrap().error.is_none());
    new.state = DatatypeState::Unsubscribing;
    assert!(server.process(&new, false).unwrap().error.is_none());
    let crdt = server
        .synced
        .crdt
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    let head = server.synced.sseq_at_server;
    let gc = server.synced.sseq_gc_safe;
    for generation in [old.sub_gen, new.sub_gen] {
        old.sub_gen = generation;
        old.transactions = vec![transaction(
            &old.cuid,
            1,
            Operation::new_counter_increase(9),
        )];
        for state in [
            DatatypeState::Creating,
            DatatypeState::Subscribing,
            DatatypeState::SubscribingOrCreating,
            DatatypeState::Subscribed,
        ] {
            old.state = state;
            assert!(matches!(
                server.process(&old, false).unwrap().error,
                Some(PushPullError::MissingSubscription(_))
            ));
        }
        old.state = DatatypeState::Unsubscribing;
        let response = server.process(&old, false).unwrap();
        assert!(response.error.is_none());
        assert_eq!(response.state, DatatypeState::Disabled);
    }
    assert!(server.synced.checkpoints.is_empty());
    assert_eq!(
        server
            .synced
            .crdt
            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap(),
        crdt
    );
    assert_eq!(server.synced.sseq_at_server, head);
    assert_eq!(server.synced.sseq_gc_safe, gc);
    assert!(server.synced.history.is_empty());
    let fresh = PushPullPack::new(&attr, DatatypeState::Subscribing);
    assert!(server.process(&fresh, false).unwrap().error.is_none());
    assert_eq!(
        server.max_sub_gens.get(&fresh.cuid).copied(),
        Some(fresh.sub_gen)
    );
    old.state = DatatypeState::Unsubscribing;
    assert!(matches!(
        server.process(&old, false).unwrap().error,
        Some(PushPullError::MissingSubscription(_))
    ));
    assert_eq!(
        server.max_sub_gens.get(&fresh.cuid).copied(),
        Some(fresh.sub_gen)
    );
}

#[rstest]
#[case::active(true, false)]
#[case::retired(false, false)]
#[case::unknown(false, true)]
fn can_require_a_snapshot_before_recreating_an_existing_resource(
    #[case] active: bool,
    #[case] unknown: bool,
    #[values(DatatypeState::Creating, DatatypeState::SubscribingOrCreating)] state: DatatypeState,
    #[values(false, true)] with_transactions: bool,
) {
    let attr = new_attribute!(DataType::Counter);
    let mut server = test_server(&attr);
    let mut push = PushPullPack::new(&attr, DatatypeState::Creating);
    push.transactions = vec![transaction(
        &push.cuid,
        1,
        Operation::new_counter_increase(7),
    )];
    assert!(server.process(&push, false).unwrap().error.is_none());
    push.state = DatatypeState::Subscribed;
    push.transactions.clear();
    push.checkpoint = CheckPoint::new(1, 1);
    push.sseq_gc_safe = 1;
    assert!(server.process(&push, false).unwrap().error.is_none());
    let mut peer = PushPullPack::new(&attr, DatatypeState::Subscribing);
    peer.cuid = Cuid::new();
    assert!(server.process(&peer, false).unwrap().error.is_none());
    if !active {
        push.state = DatatypeState::Unsubscribing;
        assert!(server.process(&push, false).unwrap().error.is_none());
    }
    let mut renewed = PushPullPack::new(&attr, state);
    if unknown {
        renewed.cuid = Cuid::new();
    }
    renewed.checkpoint.sseq = 1;
    if with_transactions {
        renewed.transactions = vec![transaction(
            &renewed.cuid,
            1,
            Operation::new_counter_increase(3),
        )];
    }
    let crdt = server
        .synced
        .crdt
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    let checkpoints = server.synced.checkpoints.clone();
    let generations = server.max_sub_gens.clone();
    let history = server.synced.history.clone();
    let head = server.synced.sseq_at_server;
    let lamport = server.synced.lamport;
    let pruned = server.synced.sseq_history_pruned;
    let gc = server.synced.sseq_gc_safe;
    for _ in 0..2 {
        let response = server.process(&renewed, false).unwrap();
        assert!(matches!(
            response.error,
            Some(PushPullError::MissingSubscription(_))
        ));
        assert!(response.transactions.is_empty());
        assert!(response.snapshot_transaction.is_none());
        assert_eq!(response.sseq_gc_safe, gc);
        assert_eq!(server.duid, attr.get_duid());
        assert_eq!(
            server
                .synced
                .crdt
                .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
                .unwrap(),
            crdt
        );
        assert_eq!(server.synced.checkpoints, checkpoints);
        assert_eq!(server.max_sub_gens, generations);
        assert_eq!(server.synced.history, history);
        assert_eq!(server.synced.sseq_at_server, head);
        assert_eq!(server.synced.lamport, lamport);
        assert_eq!(server.synced.sseq_history_pruned, pruned);
        assert_eq!(server.synced.sseq_gc_safe, gc);
    }
    renewed.state = DatatypeState::Subscribing;
    renewed.transactions.clear();
    renewed.checkpoint = CheckPoint::default();
    let snapshot = server.process(&renewed, false).unwrap();
    assert!(snapshot.error.is_none());
    assert!(snapshot.snapshot_transaction.is_some());
    assert_eq!(snapshot.checkpoint, CheckPoint::new(head, 0));
    assert_eq!(server.max_sub_gens[&renewed.cuid], renewed.sub_gen);
    renewed.state = DatatypeState::Subscribed;
    renewed.checkpoint = snapshot.checkpoint;
    renewed.transactions = vec![transaction(
        &renewed.cuid,
        1,
        Operation::new_counter_increase(4),
    )];
    assert!(server.process(&renewed, false).unwrap().error.is_none());
    assert_eq!(server.synced.crdt.as_counter().unwrap().value(), 11);
}

#[test]
fn can_apply_collection_policy_to_server_transactions_against_existing_state() {
    let attr = new_attribute!(DataType::Map);
    let mut server = test_server(&attr);
    let put = |key: &str, bytes: usize| {
        let value = format!("\"{}\"", "x".repeat(bytes));
        Operation::new_map_put(key.into(), value.as_bytes().try_into().unwrap())
    };
    let mut pushed = PushPullPack::new(&attr, DatatypeState::Creating);
    pushed.transactions = vec![
        transaction(&pushed.cuid, 1, put("old", 11_000)),
        transaction(&pushed.cuid, 2, put("other", 100)),
    ];
    assert!(server.process(&pushed, false).unwrap().error.is_none());
    // Seed existing state before applying the policy under test.
    let config = Arc::get_mut(&mut server.synced.config).unwrap();
    let info = Arc::get_mut(&mut config.info).unwrap();
    info.max_state_bytes = 10_000;
    info.max_key_bytes = 10;
    info.max_value_bytes = 150;
    info.forbidden_keys = vec!["old".into()];
    let synced = &server.synced;
    let baseline = synced
        .crdt
        .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
        .unwrap();
    let state_bytes = synced.crdt.logical_state_bytes();
    let history = synced.history.clone();
    let checkpoints = synced.checkpoints.clone();
    let generations = server.max_sub_gens.clone();

    pushed.state = DatatypeState::Subscribed;
    for (op, expected_detail) in [
        (put("old", 1), "forbidden"),
        (put("한한한ab", 1), "max_key_bytes"),
        (put("other", 149), "max_value_bytes"),
        (put("other", 100), "max_state_bytes"),
        (put("new", 1), "max_state_bytes"),
    ] {
        pushed.transactions = vec![transaction(&pushed.cuid, 3, op)];
        let rejected = server.process(&pushed, false).unwrap().error.unwrap();
        assert!(matches!(
            &rejected,
            PushPullError::CollectionPolicyViolation(detail) if detail.contains(expected_detail)
        ));
    }
    // A later policy rejection also undoes earlier accepted changes in the same Push.
    pushed.transactions = vec![
        transaction(&pushed.cuid, 3, put("other", 90)),
        transaction(&pushed.cuid, 4, put("new", 1)),
    ];
    let rejected = server.process(&pushed, false).unwrap().error.unwrap();
    assert!(matches!(
        rejected,
        PushPullError::CollectionPolicyViolation(detail) if detail.contains("max_state_bytes")
    ));
    let synced = &server.synced;
    assert_eq!(
        synced
            .crdt
            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap(),
        baseline
    );
    assert_eq!(synced.crdt.logical_state_bytes(), state_bytes);
    assert_eq!(synced.sseq_at_server, 2);
    assert_eq!(synced.lamport, 2);
    assert_eq!(synced.history, history);
    assert_eq!(synced.checkpoints, checkpoints);
    assert_eq!(synced.sseq_history_pruned, 0);
    assert_eq!(synced.sseq_gc_safe, 0);
    assert_eq!(server.max_sub_gens, generations);

    pushed.transactions = vec![transaction(&pushed.cuid, 3, put("other", 90))];
    assert!(server.process(&pushed, false).unwrap().error.is_none());
    assert_eq!(server.synced.crdt.logical_state_bytes(), state_bytes - 10);
    assert!(server.synced.crdt.logical_state_bytes() > 10_000);

    let remove = Operation::new_map_remove("old".into());
    pushed.transactions = vec![transaction(&pushed.cuid, 4, remove)];
    assert!(server.process(&pushed, false).unwrap().error.is_none());
    assert_eq!(server.synced.crdt.logical_state_bytes(), 184);
}

#[test]
fn can_reject_a_list_batch_when_the_last_element_exceeds_the_server_limit() {
    let attr = new_attribute!(DataType::List);
    let mut server = test_server(&attr);
    let config = Arc::get_mut(&mut server.synced.config).unwrap();
    Arc::get_mut(&mut config.info).unwrap().max_value_bytes = 10;
    let insert = |last: &[u8]| {
        Operation::new_list_insert(
            None,
            vec![
                b"1".as_slice().try_into().unwrap(),
                last.try_into().unwrap(),
            ],
        )
    };
    let mut pack = PushPullPack::new(&attr, DatatypeState::Creating);
    pack.transactions = vec![transaction(&pack.cuid, 1, insert(b"1234567890"))];
    assert!(server.process(&pack, false).unwrap().error.is_none());
    let history = server.synced.history.clone();
    let checkpoints = server.synced.checkpoints.clone();
    pack.state = DatatypeState::Subscribed;
    pack.transactions = vec![
        transaction(&pack.cuid, 2, insert(b"2")),
        transaction(&pack.cuid, 3, insert(b"12345678901")),
    ];
    assert!(matches!(server.process(&pack, false).unwrap().error,
        Some(PushPullError::CollectionPolicyViolation(detail)) if detail.contains("max_value_bytes")));
    assert_eq!(server.synced.crdt.as_list().unwrap().len(), 2);
    assert_eq!(server.synced.history, history);
    assert_eq!(server.synced.checkpoints, checkpoints);
    assert_eq!(server.synced.sseq_at_server, 1);
    assert_eq!(server.synced.lamport, 1);
}
