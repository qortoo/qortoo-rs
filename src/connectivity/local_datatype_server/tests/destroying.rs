use super::*;
use crate::{
    ServerRejectReason, connectivity::Connectivity, datatypes::event_loop::Event,
    types::notification::Notification,
};

#[test]
fn can_retry_a_committed_deletion_without_affecting_the_recreated_datatype() {
    let f = TestFixture::new(get_test_ids!());
    let owner = f.client("owner");
    let a = f.create_counter(&owner);
    a.increase_by(10).unwrap();
    assert_eq!(
        a.destroy().unwrap_err().to_string(),
        "[E206] not writable: destroy is only allowed in Subscribed state, current state is Creating"
    );
    assert_eq!(a.get_state(), DatatypeState::Creating);
    a.sync().unwrap();
    a.increase().unwrap();
    let owner_wired = f
        .server()
        .read()
        .get_wired_datatype(&owner.get_cuid())
        .unwrap();
    assert!(!owner_wired.core.mutable.read().push_buffer.is_empty());

    let other = f.client("other");
    let peer = f.subscribe_counter(&other);
    peer.sync().unwrap();
    peer.increase().unwrap();
    let peer_wired = f
        .server()
        .read()
        .get_wired_datatype(&other.get_cuid())
        .unwrap();

    let pending_client = f.client("pending");
    let pending = f.create_counter(&pending_client);
    pending.increase().unwrap();
    let pending_wired = f
        .server()
        .read()
        .get_wired_datatype(&pending_client.get_cuid())
        .unwrap();
    let mut delayed_creation = PushPullPack::with_sub_gen(
        &pending_wired.core.attr,
        DatatypeState::Creating,
        pending_wired.subscription_identity().1,
    );

    delayed_creation.transactions.push(transaction(
        &pending_client.get_cuid(),
        1,
        Operation::new_counter_increase(50),
    ));

    let interceptor = f.interceptor(&owner);
    let request = Arc::new(parking_lot::Mutex::new(None));
    let observed = request.clone();
    interceptor.set_before_push(move |push| {
        assert_eq!(push.state, DatatypeState::Destroying);
        assert!(!push.has_sync_data());
        *observed.lock() = Some(push.get_pulled_stub());
    });
    interceptor.set_after_pull(|pull| {
        assert_eq!(pull.state, DatatypeState::Disabled);
        assert!(pull.error.is_none());
        Err(ConnectivityError::TimedOut("lost deletion reply".into())
            .to_datatype_error()
            .mapping())
    });

    owner.destroy_datatype(&f.key).unwrap();
    assert_eq!(a.get_state(), DatatypeState::Destroying);
    a.destroy().unwrap();
    assert!(a.increase().is_err());
    assert!(matches!(a.sync(), Err(DatatypeError::SyncFailed(_))));
    assert_eq!(a.get_state(), DatatypeState::Destroying);
    assert!(!owner_wired.core.mutable.read().push_buffer.is_empty());
    assert!(owner.get_datatype(&f.key).is_some());
    assert!(
        f.connectivity
            .get_local_datatype_server(&f.resource_id)
            .is_none()
    );

    awaitility::at_most(Duration::from_secs(2)).until(|| {
        peer.get_state() == DatatypeState::Disabled
            && pending.get_state() == DatatypeState::Disabled
    });
    assert!(peer_wired.core.mutable.read().push_buffer.is_empty());

    let destroy_request = request.lock().take().unwrap();
    let replay = f.connectivity.push_pull(&destroy_request).unwrap();
    assert_eq!(replay.state, DatatypeState::Disabled);
    assert!(replay.error.is_none());
    assert!(matches!(
        f.connectivity.push_pull(&delayed_creation).unwrap().error,
        Some(PushPullError::ResourceDeleted)
    ));

    let replacement_client = f.client("replacement");
    let b = f.create_counter(&replacement_client);
    let mut stale = destroy_request.get_pulled_stub();
    for state in [
        DatatypeState::Creating,
        DatatypeState::SubscribingOrCreating,
    ] {
        stale.state = state;
        assert!(matches!(
            f.connectivity.push_pull(&stale).unwrap().error,
            Some(PushPullError::ResourceDeleted)
        ));
    }
    assert!(matches!(
        f.connectivity.push_pull(&delayed_creation).unwrap().error,
        Some(PushPullError::ResourceDeleted)
    ));

    b.increase_by(22).unwrap();
    b.sync().unwrap();
    for state in [
        DatatypeState::Subscribed,
        DatatypeState::Subscribing,
        DatatypeState::Creating,
        DatatypeState::SubscribingOrCreating,
        DatatypeState::Unsubscribing,
        DatatypeState::Destroying,
    ] {
        stale.state = state;
        stale.sub_gen = destroy_request.sub_gen + 1;
        stale.transactions.clear();
        if matches!(state, DatatypeState::Subscribed | DatatypeState::Creating) {
            stale.transactions.push(transaction(
                &destroy_request.cuid,
                3,
                Operation::new_counter_increase(100),
            ));
        }
        assert!(matches!(
            f.connectivity.push_pull(&stale).unwrap().error,
            Some(PushPullError::ResourceDeleted)
        ));
    }

    // A malformed copy of the confirmation cannot end the original handle.
    interceptor.set_after_pull(|pull| {
        pull.duid = Duid::new();
        Ok(())
    });
    assert!(matches!(a.sync(), Err(DatatypeError::SyncFailed(_))));
    assert_eq!(a.get_state(), DatatypeState::Destroying);

    // An error from the wrong generation also cannot end the pending deletion.
    interceptor.set_after_pull(|pull| {
        pull.sub_gen += 1;
        pull.error = Some(PushPullError::MissingSubscription(
            "stale deletion reply".into(),
        ));
        Ok(())
    });
    assert!(matches!(a.sync(), Err(DatatypeError::SyncFailed(_))));
    assert_eq!(a.get_state(), DatatypeState::Destroying);
    interceptor.set_after_pull(|_| Ok(()));
    a.sync().unwrap();
    assert_eq!(a.get_state(), DatatypeState::Disabled);
    assert_eq!(a.get_value(), 11);
    assert!(owner_wired.core.mutable.read().push_buffer.is_empty());
    assert!(owner.get_datatype(&f.key).is_none());

    let subscriber = f.subscribe_counter(&owner);
    subscriber.sync().unwrap();
    assert_eq!(subscriber.get_value(), 22);
    b.destroy().unwrap();
    b.sync().unwrap();
    assert!(
        f.connectivity
            .push_pull(&destroy_request)
            .unwrap()
            .error
            .is_none()
    );
}

#[test]
fn can_reject_a_readonly_deletion_even_if_the_wire_flag_is_cleared() {
    let f = TestFixture::new(get_test_ids!());
    let owner = f.client("owner");
    let a = f.create_counter(&owner);
    a.increase().unwrap();
    a.sync().unwrap();
    let reader_client = f.client("reader");
    let reader = f.subscribe_counter_readonly(&reader_client);
    reader.sync().unwrap();
    assert!(matches!(
        reader.destroy(),
        Err(DatatypeError::ReadonlyViolation)
    ));

    let wired = f
        .server()
        .read()
        .get_wired_datatype(&reader_client.get_cuid())
        .unwrap();
    let mut pushed = PushPullPack::with_sub_gen(
        &wired.core.attr,
        DatatypeState::Destroying,
        wired.subscription_identity().1,
    );
    pushed.is_readonly = false;
    let pulled = f.connectivity.push_pull(&pushed).unwrap();
    assert!(matches!(
        pulled.error,
        Some(PushPullError::ReadonlyViolation)
    ));
    assert_eq!(pulled.state, DatatypeState::Subscribed);
    assert_eq!(reader.get_state(), DatatypeState::Subscribed);

    a.increase().unwrap();
    f.interceptor(&owner).set_before_push(|push| {
        if push.state == DatatypeState::Destroying {
            push.is_readonly = true;
        }
    });
    a.destroy().unwrap();
    assert!(matches!(a.sync(), Err(DatatypeError::ReadonlyViolation)));
    assert_eq!(a.get_state(), DatatypeState::Subscribed);
    a.sync().unwrap();
    reader.sync().unwrap();
    assert_eq!(reader.get_value(), 2);
}

#[rstest]
#[case::sync(false)]
#[case::pending_unsubscribe(true)]
fn can_end_a_deleted_subscription_without_snapshot_recovery(#[case] unsubscribe: bool) {
    let f = TestFixture::new(get_test_ids!());
    let owner = f.client("owner");
    let a = f.create_counter(&owner);
    a.sync().unwrap();

    // Do not deliver the peer's actual deletion notification. Its next sync must
    // still end the old handle and report deletion.
    let peer_client = f.client("peer");
    let peer = f.subscribe_counter(&peer_client);
    peer.sync().unwrap();
    peer.increase().unwrap();
    if unsubscribe {
        peer.unsubscribe().unwrap();
    }
    let peer_wired = f
        .server()
        .read()
        .get_wired_datatype(&peer_client.get_cuid())
        .unwrap();
    let (_, peer_sub_gen) = peer_wired.subscription_identity();
    let (intercept, peer_events) = crossbeam_channel::unbounded();
    f.connectivity
        .register(peer_wired.clone(), intercept)
        .unwrap();

    a.destroy().unwrap();
    a.sync().unwrap();
    assert!(matches!(
        peer_events.try_recv().unwrap(),
        Event::Notify(Notification::DatatypeDeleted { sub_gen }) if sub_gen == peer_sub_gen
    ));
    let b = f.create_counter(&owner);
    b.sync().unwrap();

    // A late registration must leave the replacement alone and send no event.
    let (sender, events) = crossbeam_channel::unbounded();
    assert_eq!(
        f.connectivity.register(peer_wired.clone(), sender),
        Err(ConnectivityError::ResourceDeleted)
    );
    assert!(events.try_recv().is_err());
    assert!(
        f.server()
            .read()
            .get_wired_datatype(&peer_client.get_cuid())
            .is_none()
    );

    assert!(matches!(
        peer.sync(),
        Err(DatatypeError::ServerRejected(
            ServerRejectReason::ResourceDeleted
        ))
    ));
    assert_eq!(peer.get_state(), DatatypeState::Disabled);
    assert!(peer_wired.core.mutable.read().push_buffer.is_empty());
    assert!(peer_client.get_datatype(&f.key).is_none());
    assert_eq!(b.get_value(), 0);
}

#[rstest]
#[case::wrong_duid(true)]
#[case::wrong_type(false)]
fn can_reject_deletion_of_a_different_resource_identity(#[case] wrong_duid: bool) {
    let f = TestFixture::new(get_test_ids!());
    let owner = f.client("owner");
    let counter = f.create_counter(&owner);
    counter.sync().unwrap();
    let wired = f
        .server()
        .read()
        .get_wired_datatype(&owner.get_cuid())
        .unwrap();
    let mut request = PushPullPack::with_sub_gen(
        &wired.core.attr,
        DatatypeState::Destroying,
        wired.subscription_identity().1,
    );
    if wrong_duid {
        request.duid = Duid::new();
    } else {
        request.r#type = DataType::Variable;
    }

    let response = f.connectivity.push_pull(&request).unwrap();
    assert!(matches!(
        response.error,
        Some(PushPullError::ResourceNotFound(_))
    ));
    assert_eq!(response.state, DatatypeState::Disabled);
    counter.sync().unwrap();
    assert_eq!(counter.get_state(), DatatypeState::Subscribed);
}

#[test]
fn can_ignore_a_deletion_notification_from_a_retired_subscription() {
    let f = TestFixture::new(get_test_ids!());
    let owner = f.client("owner");
    let counter = f.create_counter(&owner);
    counter.sync().unwrap();

    let client = f.client("subscriber");
    let replica = f.subscribe_counter(&client);
    replica.sync().unwrap();
    let (sender, old_sub_gen) = {
        let server = f.server();
        let server = server.read();
        let registration = &server.registrations[&client.get_cuid()];
        (registration.sender.clone(), registration.sub_gen)
    };

    f.remove_client_subscription(&client);
    replica.sync().unwrap();
    assert!(f.server().read().registrations[&client.get_cuid()].sub_gen > old_sub_gen);
    sender
        .send(Event::Notify(Notification::DatatypeDeleted {
            sub_gen: old_sub_gen,
        }))
        .unwrap();

    // The explicit sync is queued behind the notification on the same channel.
    replica.sync().unwrap();
    assert_eq!(replica.get_state(), DatatypeState::Subscribed);
    assert!(client.get_datatype(&f.key).is_some());
}

#[test]
fn can_release_a_deleted_server_while_a_readonly_subscription_response_is_in_flight() {
    let f = TestFixture::new(get_test_ids!());
    let owner = f.client("owner");
    let counter = f.create_counter(&owner);
    counter.increase_by(7).unwrap();
    counter.sync().unwrap();
    let server = Arc::downgrade(&f.server());

    let client = f.client("reader");
    let reader = f.subscribe_counter_readonly(&client);
    let (arrived, in_flight) = mpsc::channel();
    let (resume, pause) = mpsc::channel();
    let pause = parking_lot::Mutex::new(pause);
    f.interceptor(&client).set_after_pull(move |pull| {
        let snapshot = pull.snapshot_transaction.as_ref().unwrap();
        arrived.send(Arc::downgrade(snapshot)).unwrap();
        pause.lock().recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(())
    });

    thread::scope(|scope| {
        let subscribing = scope.spawn(|| reader.sync());
        let snapshot = in_flight.recv_timeout(Duration::from_secs(5)).unwrap();
        counter.destroy().unwrap();
        counter.sync().unwrap();
        assert!(server.upgrade().is_none());
        assert!(snapshot.upgrade().is_some());

        resume.send(()).unwrap();
        subscribing.join().unwrap().unwrap();
        assert!(snapshot.upgrade().is_none());
    });
    awaitility::at_most(Duration::from_secs(2)).until(|| {
        reader.get_state() == DatatypeState::Disabled && client.get_datatype(&f.key).is_none()
    });
    assert_eq!(reader.get_value(), 7);
}

#[test]
fn can_stop_snapshot_recovery_when_registration_finds_a_deleted_datatype() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let f = TestFixture::new(get_test_ids!());
    let owner = f.client("owner");
    let a = f.create_counter(&owner);
    a.sync().unwrap();

    let peer_client = f.client("peer");
    let peer = f.subscribe_counter(&peer_client);
    peer.sync().unwrap();
    let interceptor = f.interceptor(&peer_client);
    f.remove_client_subscription(&peer_client);

    let push_count = Arc::new(AtomicUsize::new(0));
    let observed = push_count.clone();
    interceptor.set_before_push(move |_| {
        observed.fetch_add(1, Ordering::Relaxed);
    });
    let (arrived, in_flight) = mpsc::channel();
    let (resume, pause) = mpsc::channel();
    let pause = parking_lot::Mutex::new(pause);
    interceptor.set_after_pull(move |pull| {
        if matches!(pull.error, Some(PushPullError::MissingSubscription(_))) {
            arrived.send(()).unwrap();
            pause.lock().recv_timeout(Duration::from_secs(5)).unwrap();
        }
        Ok(())
    });

    thread::scope(|scope| {
        let syncing = scope.spawn(|| peer.sync());
        in_flight.recv_timeout(Duration::from_secs(5)).unwrap();
        a.destroy().unwrap();
        a.sync().unwrap();
        resume.send(()).unwrap();
        assert!(matches!(
            syncing.join().unwrap(),
            Err(DatatypeError::ServerRejected(
                ServerRejectReason::ResourceDeleted
            ))
        ));
    });
    assert_eq!(push_count.load(Ordering::Relaxed), 1);
    assert_eq!(peer.get_state(), DatatypeState::Disabled);
    assert!(peer_client.get_datatype(&f.key).is_none());
}

#[test]
fn can_continue_deletion_when_an_earlier_sync_requires_resubscription() {
    let f = TestFixture::new(get_test_ids!());
    let owner = f.client("owner");
    let counter = f.create_counter(&owner);
    counter.sync().unwrap();

    let client = f.client("subscriber");
    let replica = f.subscribe_counter(&client);
    replica.sync().unwrap();
    let interceptor = f.interceptor(&client);
    f.remove_client_subscription(&client);

    let push_states = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let observed = push_states.clone();
    interceptor.set_before_push(move |push| observed.lock().push(push.state));
    let destroying = parking_lot::Mutex::new(Some(replica.clone()));
    interceptor.set_after_push_pull(move || {
        if let Some(replica) = destroying.lock().take() {
            replica.destroy().unwrap();
            assert_eq!(replica.get_state(), DatatypeState::Destroying);
        }
    });

    let result = replica.sync();
    assert!(matches!(
        result,
        Err(DatatypeError::ServerRejected(
            ServerRejectReason::MissingSubscription(_)
        ))
    ));
    assert_eq!(
        *push_states.lock(),
        [DatatypeState::Subscribed, DatatypeState::Destroying]
    );
    assert_eq!(replica.get_state(), DatatypeState::Disabled);
    assert!(client.get_datatype(&f.key).is_none());
    counter.sync().unwrap();
}

#[test]
fn can_confirm_deletion_requested_during_an_earlier_sync() {
    let f = TestFixture::new(get_test_ids!());
    let owner = f.client("owner");
    let counter = f.create_counter(&owner);
    counter.sync().unwrap();
    let (arrived, in_flight) = mpsc::channel();
    let (resume, pause) = mpsc::channel();
    let pause = parking_lot::Mutex::new(pause);
    f.interceptor(&owner).set_after_pull(move |pull| {
        if pull.state == DatatypeState::Subscribed {
            arrived.send(()).unwrap();
            pause.lock().recv_timeout(Duration::from_secs(5)).unwrap();
            pull.sub_gen += 1;
        }
        Ok(())
    });
    thread::scope(|scope| {
        let syncing = scope.spawn(|| counter.sync());
        in_flight.recv_timeout(Duration::from_secs(5)).unwrap();
        counter.destroy().unwrap();
        assert_eq!(counter.get_state(), DatatypeState::Destroying);
        resume.send(()).unwrap();
        syncing.join().unwrap().unwrap();
    });
    assert_eq!(counter.get_state(), DatatypeState::Disabled);
    assert!(
        f.connectivity
            .get_local_datatype_server(&f.resource_id)
            .is_none()
    );
}

#[test]
fn can_complete_a_realtime_deletion_and_detach_the_handle() {
    let f = TestFixture::new(get_test_ids!());
    let owner = f.client("owner");
    let counter = f.create_counter(&owner);
    counter.sync().unwrap();
    counter
        .transaction("cannot-destroy-in-transaction", |transaction| {
            assert_eq!(
                transaction.destroy().unwrap_err().to_string(),
                "[E205] operation not allowed: cannot destroy a datatype from inside its transaction"
            );
            Ok(())
        })
        .unwrap();

    let peer_client = f.client("peer");
    let peer = f.subscribe_counter(&peer_client);
    peer.sync().unwrap();
    let (state_tx, state_rx) = mpsc::channel();
    let (error_tx, error_rx) = mpsc::channel();
    peer.set_handler(
        0,
        crate::DatatypeHandler::new()
            .set_on_state_change(move |datatype, _, state| {
                state_tx.send((datatype.instance_addr(), state)).unwrap();
            })
            .set_on_error(move |datatype, error| {
                error_tx.send((datatype.instance_addr(), error)).unwrap();
            }),
    );
    let peer_addr = peer_client.get_datatype(&f.key).unwrap().instance_addr();
    drop(peer);

    let (confirmed_tx, confirmed_rx) = mpsc::channel();
    counter.set_handler(
        0,
        crate::DatatypeHandler::new().set_on_state_change(move |_, old, new| {
            if new == DatatypeState::Disabled {
                confirmed_tx.send(old).unwrap();
            }
        }),
    );
    f.connectivity.set_realtime(true);
    counter.destroy().unwrap();
    assert_eq!(
        state_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        (peer_addr, DatatypeState::Disabled),
    );
    assert!(matches!(
        error_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        (addr, DatatypeError::ServerRejected(ServerRejectReason::ResourceDeleted)) if addr == peer_addr
    ));
    assert!(peer_client.get_datatype(&f.key).is_none());
    assert_eq!(
        confirmed_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        DatatypeState::Destroying
    );
    assert!(owner.get_datatype(&f.key).is_none());
    assert!(
        f.connectivity
            .get_local_datatype_server(&f.resource_id)
            .is_none()
    );
}
