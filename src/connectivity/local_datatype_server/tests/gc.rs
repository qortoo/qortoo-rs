use super::*;
use crate::{connectivity::Connectivity, datatypes::Crdt};

#[test]
fn can_hold_gc_acknowledgements_until_the_entire_push_buffer_is_drained() {
    let f = TestFixture::new(get_test_ids!());
    let client = f.client("writer");
    let writer = f.create_counter(&client);
    writer.increase_by(10).unwrap();
    writer.sync().unwrap();
    let peer_client = f.client("peer");
    let peer = f.subscribe_counter(&peer_client);
    peer.sync().unwrap();
    peer.increase_by(10).unwrap();
    peer.sync().unwrap();
    // Each transaction exceeds half the transport budget, so each request sends one.
    for _ in 0..3 {
        writer
            .transaction(
                "x".repeat(crate::defaults::DEFAULT_MAX_TRANSMISSION_BYTES as usize / 2 + 1),
                |counter| {
                    counter.increase()?;
                    Ok(())
                },
            )
            .unwrap();
    }
    let reports = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let observed = reports.clone();
    f.interceptor(&client).set_before_push(move |push| {
        observed.lock().push((
            push.sseq_gc_safe,
            push.checkpoint.sseq,
            push.transactions.len(),
        ));
    });
    writer.sync().unwrap();
    assert_eq!(*reports.lock(), vec![(1, 1, 1), (1, 3, 1), (1, 4, 1)]);
    assert_eq!(writer.get_value(), 23);
    assert_eq!(
        f.server().read().synced.checkpoints[&client.get_cuid()].sseq_gc_for_client,
        1
    );
    writer.sync().unwrap();
    assert_eq!(reports.lock()[3], (5, 5, 0));
    assert_eq!(
        f.server().read().synced.checkpoints[&client.get_cuid()].sseq_gc_for_client,
        5
    );
    peer.sync().unwrap();
    // Each follow-up reports the preceding page. The final page (5) is still unacknowledged.
    assert_eq!(f.server().read().synced.sseq_gc_safe, 4);
    assert_eq!(f.server().read().synced.sseq_history_pruned, 4);
}

#[test]
fn can_preserve_the_bootstrap_floor_without_acknowledging_a_lost_snapshot() {
    let f = TestFixture::new(get_test_ids!());
    let creator = f.client("creator");
    let source = f.create_counter(&creator);
    source.increase_by(10).unwrap();
    source.sync().unwrap();
    source.sync().unwrap();
    assert_eq!(f.server().read().synced.sseq_gc_safe, 1);
    source.increase_by(2).unwrap();
    source.sync().unwrap();
    let client = f.client("reader");
    let reader = f.subscribe_counter(&client);
    let interceptor = f.interceptor(&client);
    interceptor.set_after_pull(|_| {
        Err(ConnectivityError::TimedOut("lost snapshot".into())
            .to_datatype_error()
            .mapping())
    });
    assert!(reader.sync().is_err());
    source.sync().unwrap();
    assert_eq!(f.server().read().synced.sseq_gc_safe, 1);
    assert_eq!(
        f.server().read().synced.checkpoints[&client.get_cuid()].sseq_gc_for_client,
        1
    );
    interceptor.set_before_push(|push| assert_eq!(push.sseq_gc_safe, 0));
    interceptor.set_after_pull(|_| Ok(()));
    reader.sync().unwrap();
    assert_eq!(reader.get_value(), 12);
    assert_eq!(f.server().read().synced.sseq_gc_safe, 1);
    interceptor.set_before_push(|push| assert_eq!(push.sseq_gc_safe, 2));
    reader.sync().unwrap();
    assert_eq!(f.server().read().synced.sseq_gc_safe, 2);
}

#[test]
fn can_include_readonly_gc_reports_and_ignore_delayed_confirmations() {
    let attr = new_attribute!(DataType::Counter);
    let mut server = test_server(&attr);
    let mut writer = PushPullPack::new(&attr, DatatypeState::Creating);
    writer.transactions = (1..=3)
        .map(|seq| transaction(&writer.cuid, seq, Operation::new_counter_increase(1)))
        .collect();
    assert!(server.process(&writer, false).unwrap().error.is_none());
    let mut reader = PushPullPack::new(&attr, DatatypeState::Subscribing);
    reader.cuid = Cuid::new();
    reader.is_readonly = true;
    server.process(&reader, false).unwrap();
    writer.state = DatatypeState::Subscribed;
    writer.transactions.clear();
    writer.checkpoint = CheckPoint::new(3, 3);
    writer.sseq_gc_safe = 3;
    assert_eq!(server.process(&writer, false).unwrap().sseq_gc_safe, 0);
    reader.state = DatatypeState::Subscribed;
    reader.checkpoint.sseq = 3;
    reader.sseq_gc_safe = 2;
    assert_eq!(server.process(&reader, false).unwrap().sseq_gc_safe, 2);
    reader.sseq_gc_safe = 1;
    assert_eq!(server.process(&reader, false).unwrap().sseq_gc_safe, 2);
    reader.sseq_gc_safe = 2;
    assert_eq!(server.process(&reader, false).unwrap().sseq_gc_safe, 2);
    reader.state = DatatypeState::Unsubscribing;
    assert_eq!(server.process(&reader, false).unwrap().sseq_gc_safe, 3);
    writer.state = DatatypeState::Unsubscribing;
    assert_eq!(server.process(&writer, false).unwrap().sseq_gc_safe, 3);
    assert!(server.synced.checkpoints.is_empty());
}

#[test]
fn can_reset_gc_confirmation_before_automatic_resubscription() {
    let f = TestFixture::new(get_test_ids!());
    let client = f.client("client");
    let counter = f.create_counter(&client);
    counter.increase_by(10).unwrap();
    counter.sync().unwrap();
    counter.sync().unwrap();
    let interceptor = f.interceptor(&client);
    let reports = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let observed = reports.clone();
    let ids = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let observed_ids = ids.clone();
    interceptor.set_before_push(move |push| {
        observed.lock().push((push.state, push.sseq_gc_safe));
        observed_ids.lock().push(push.sub_gen);
    });
    counter.increase_by(5).unwrap();
    f.remove_client_subscription(&client);
    counter.sync().unwrap();
    assert_eq!(
        *reports.lock(),
        vec![
            (DatatypeState::Subscribed, 1),
            (DatatypeState::Subscribing, 0)
        ]
    );
    assert_eq!(counter.get_value(), 10);
    counter.sync().unwrap();
    assert_eq!(reports.lock()[2], (DatatypeState::Subscribed, 1));
    let ids = ids.lock();
    assert_ne!(ids[0], ids[1]);
    assert_eq!(ids[1], ids[2]);
}

#[rstest]
#[case::above_checkpoint(true)]
#[case::invalid_batch(false)]
fn can_reject_gc_reports_without_publishing_progress(#[case] above_checkpoint: bool) {
    let attr = new_attribute!(DataType::Counter);
    let mut server = test_server(&attr);
    let mut pushed = PushPullPack::new(&attr, DatatypeState::Creating);
    pushed.transactions = vec![transaction(
        &pushed.cuid,
        1,
        Operation::new_counter_increase(1),
    )];
    server.process(&pushed, false).unwrap();
    pushed.state = DatatypeState::Subscribed;
    pushed.checkpoint = CheckPoint::new(1, 1);
    pushed.sseq_gc_safe = if above_checkpoint { 2 } else { 1 };
    pushed.transactions = vec![transaction(
        &pushed.cuid,
        if above_checkpoint { 2 } else { 3 },
        Operation::new_counter_increase(10),
    )];
    let before = server.synced.checkpoints.clone();
    let pulled = server.process(&pushed, false).unwrap();
    assert!(matches!(
        pulled.error,
        Some(PushPullError::ProtocolViolation(_))
    ));
    assert_eq!(server.synced.checkpoints, before);
    assert_eq!(server.synced.sseq_at_server, 1);
    assert_eq!(server.synced.sseq_gc_safe, 0);
}

#[test]
fn can_publish_map_delete_approvals_only_with_the_accepted_batch() {
    let attr = new_attribute!(DataType::Map);
    let mut server = test_server(&attr);
    let mut push = PushPullPack::new(&attr, DatatypeState::Creating);
    let delete = || Operation::new_map_remove("k".into());
    let approval =
        |server: &LocalDatatypeServer| server.synced.crdt.as_map().unwrap().tombstone_sseq("k");

    let mut first = transaction(&push.cuid, 1, delete());
    Arc::make_mut(&mut first).sseq = 100;
    push.transactions = vec![first];
    assert!(server.process(&push, false).unwrap().error.is_none());
    assert_eq!(approval(&server), Some(1));

    push.state = DatatypeState::Subscribed;
    let replacement = transaction(&push.cuid, 2, delete());
    push.transactions = vec![
        replacement.clone(),
        transaction(&push.cuid, 3, Operation::new_counter_increase(1)),
    ];
    assert!(server.process(&push, false).unwrap().error.is_some());
    assert_eq!(server.synced.sseq_at_server, 1);
    assert_eq!(approval(&server), Some(1));

    // The second transaction repeats the same deletion under a fresh cseq.
    let mut repeated = (*replacement).clone();
    repeated.cseq = 3;
    push.transactions[1] = Arc::new(repeated);
    for _ in 0..2 {
        assert!(server.process(&push, false).unwrap().error.is_none());
        assert_eq!(server.synced.sseq_at_server, 3);
        assert_eq!(approval(&server), Some(2));
    }
}

#[test]
fn can_preserve_backend_state_when_the_server_sequence_is_exhausted() {
    let attr = new_attribute!(DataType::Map);
    let mut server = test_server(&attr);
    server.synced.sseq_at_server = u64::MAX - 1;
    let mut push = PushPullPack::new(&attr, DatatypeState::Creating);
    push.transactions = (1..=2)
        .map(|cseq| transaction(&push.cuid, cseq, Operation::new_map_remove("k".into())))
        .collect();

    let error = server.synced.push_transactions(&push).unwrap_err();
    assert_eq!(
        error.to_string(),
        "[E306] server internal error: server sequence exhausted"
    );
    assert_eq!(server.synced.sseq_at_server, u64::MAX - 1);
    assert_eq!(
        server.synced.crdt.as_map().unwrap().tombstone_sseq("k"),
        None
    );
    assert!(server.synced.history.is_empty());
    assert!(server.synced.checkpoints.is_empty());
}

#[test]
fn can_acknowledge_local_map_removes_across_lost_and_paginated_pulls() {
    let f = TestFixture::new(get_test_ids!());
    let client = f.client("writer");
    let map = client.create_datatype(f.key.clone()).build_map().unwrap();
    map.transaction("seed", |map| {
        for key in ["x", "y", "z", "w"] {
            map.put(key, 1)?;
        }
        Ok(())
    })
    .unwrap();
    map.sync().unwrap(); // sseq 1
    let reader = f.client("peer");
    let peer = reader
        .subscribe_datatype(f.key.clone())
        .build_map()
        .unwrap();
    peer.sync().unwrap();
    // These two peer writes cannot share a Pull page.
    let tag = "p".repeat(crate::defaults::DEFAULT_MAX_TRANSMISSION_BYTES as usize / 2 + 1);
    let write_peer = || {
        peer.transaction(tag.clone(), |map| {
            map.put("peer", 1)?;
            Ok(())
        })
        .unwrap();
        peer.sync().unwrap();
    };
    write_peer(); // sseq 2
    map.transaction("remove", |map| {
        for key in ["x", "y", "z", "w"] {
            map.remove(key)?;
        }
        Ok(())
    })
    .unwrap();

    let wired = f
        .server()
        .read()
        .get_wired_datatype(&client.get_cuid())
        .unwrap();
    let approval = |key: &str| {
        wired
            .core
            .mutable
            .read()
            .crdt
            .as_map()
            .unwrap()
            .tombstone_sseq(key)
    };
    let interceptor = f.interceptor(&client);
    interceptor.set_after_pull(|pull| {
        assert_eq!(pull.checkpoint, CheckPoint::new(3, 2));
        Err(ConnectivityError::TimedOut("lost response".into())
            .to_datatype_error()
            .mapping())
    });
    assert!(map.sync().is_err());
    assert_eq!(approval("x"), None);
    write_peer(); // sseq 4, between the two local transactions
    map.transaction("replace", |map| {
        map.put("y", 2)?;
        map.put("z", 2)?;
        map.remove("z")?;
        Ok(())
    })
    .unwrap();

    // Let the retry apply the first page, then lose the second.
    interceptor.set_after_pull(|pull| {
        if pull.has_more {
            assert_eq!(pull.checkpoint, CheckPoint::new(3, 2));
            Ok(())
        } else {
            assert_eq!(pull.checkpoint, CheckPoint::new(5, 3));
            Err(ConnectivityError::TimedOut("lost second page".into())
                .to_datatype_error()
                .mapping())
        }
    });
    assert!(map.sync().is_err());
    assert_eq!(approval("x"), Some(3));
    assert_eq!(approval("w"), Some(3));
    assert!(map.contains_key("y"));
    assert_eq!(approval("y"), None);
    assert_eq!(approval("z"), None);

    // The retry now covers remote 4, local 5, and remote 6 on the same page.
    peer.put("tail", 1).unwrap();
    peer.sync().unwrap();
    interceptor.set_after_pull(|pull| {
        assert_eq!(pull.checkpoint, CheckPoint::new(6, 3));
        Ok(())
    });
    map.sync().unwrap();
    assert_eq!(approval("z"), Some(5));
    assert_eq!(approval("x"), Some(3));
}

#[test]
fn can_collect_a_map_delete_after_a_pending_older_put_is_drained() {
    let f = TestFixture::new(get_test_ids!());
    let writer = f.client("writer");
    let map = writer.create_datatype(f.key.clone()).build_map().unwrap();
    map.transaction("seed", |map| {
        map.put("k", 1)?;
        map.put("live", true)?;
        Ok(())
    })
    .unwrap();
    map.sync().unwrap();
    let server = f.server();
    let mut history = vec![server.read().synced.history.back().unwrap().clone()];
    let live_bytes = 42 + "live".len() as u64 + b"true".len() as u64;
    let reader = f.client("peer");
    let peer = reader
        .subscribe_datatype(f.key.clone())
        .build_map()
        .unwrap();
    peer.sync().unwrap();
    peer.put("k", 2).unwrap();

    map.transaction("delete", |map| {
        map.put("k", 3)?;
        map.remove("k")?;
        Ok(())
    })
    .unwrap();
    map.sync().unwrap();
    map.sync().unwrap();
    history.push(server.read().synced.history.back().unwrap().clone());
    let retained_bytes = map.get_state_bytes();
    assert_eq!(retained_bytes, live_bytes + 42 + 1);
    assert_eq!(
        server
            .read()
            .synced
            .crdt
            .as_map()
            .unwrap()
            .tombstone_sseq("k"),
        Some(2)
    );

    peer.sync().unwrap();
    assert!(!peer.contains_key("k"));
    assert_eq!(peer.get_state_bytes(), retained_bytes);
    history.push(server.read().synced.history.back().unwrap().clone());
    assert!(server.read().synced.sseq_gc_safe < 2);
    peer.sync().unwrap();
    assert_eq!(server.read().synced.sseq_gc_safe, 2);
    assert_eq!(server.read().synced.crdt.logical_state_bytes(), live_bytes);
    assert_eq!(peer.get_state_bytes(), live_bytes);
    map.sync().unwrap();
    assert_eq!(map.get_state_bytes(), live_bytes);

    let newcomer = f.client("newcomer");
    let fresh = newcomer
        .subscribe_datatype(f.key.clone())
        .build_map()
        .unwrap();
    fresh.sync().unwrap();
    assert_eq!(fresh.get_state_bytes(), live_bytes);
    assert_eq!(fresh.to_json().unwrap(), serde_json::json!({"live": true}));

    let before_recreation = server.read().synced.lamport;
    map.put("k", 4).unwrap();
    map.sync().unwrap();
    let recreation = server.read().synced.history.back().unwrap().clone();
    assert!(recreation.operations[0].lamport > before_recreation);
    history.push(recreation);
    peer.sync().unwrap();
    fresh.sync().unwrap();

    let mut replay = Crdt::new(DataType::Map);
    let mut clock = 0;
    assert_eq!(
        history.iter().map(|tx| tx.sseq).collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
    for tx in history {
        replay.apply_remote_transaction(&tx, &mut clock).unwrap();
    }
    let expected = serde_json::json!({"k": 4, "live": true});
    let replay = replay.as_map().unwrap();
    let backend = server.read();
    assert_eq!(backend.synced.lamport, clock);
    let backend = backend.synced.crdt.as_map().unwrap();
    for replica in [replay, backend] {
        assert_eq!(replica.len(), 2);
        assert_eq!(replica.shared_value("k").as_deref(), Some(b"4".as_slice()));
        assert_eq!(
            replica.shared_value("live").as_deref(),
            Some(b"true".as_slice())
        );
    }
    for replica in [&map, &peer, &fresh] {
        assert_eq!(replica.to_json().unwrap(), expected);
        assert_eq!(replica.len(), replay.len());
    }
}

#[test]
fn can_fence_a_retired_map_writer_after_collection_and_recover_from_a_snapshot() {
    let f = TestFixture::new(get_test_ids!());
    let client = f.client("writer");
    let map = client.create_datatype(&f.key).build_map().unwrap();
    map.put("k", 1).unwrap();
    map.sync().unwrap();

    let peer_client = f.client("retired");
    let peer = peer_client.subscribe_datatype(&f.key).build_map().unwrap();
    peer.sync().unwrap();
    peer.put("k", 2).unwrap();
    let server = f.server();
    let wired = server
        .read()
        .get_wired_datatype(&peer_client.get_cuid())
        .unwrap();
    map.transaction("delete", |map| {
        map.put("k", 3)?;
        map.remove("k")?;
        Ok(())
    })
    .unwrap();
    map.sync().unwrap();
    map.sync().unwrap();
    assert!(map.get_state_bytes() > 0);
    f.remove_client_subscription(&peer_client);
    map.sync().unwrap();
    assert_eq!(map.get_state_bytes(), 0);
    let (head, clock) = {
        let backend = server.read();
        assert_eq!(backend.synced.sseq_gc_safe, 2);
        assert_eq!(backend.synced.crdt.logical_state_bytes(), 0);
        (backend.synced.sseq_at_server, backend.synced.lamport)
    };
    let delayed = Arc::new(parking_lot::Mutex::new(None));
    let captured = delayed.clone();
    let interceptor = wired.get_wired_interceptor();
    interceptor
        .set_before_push(move |push| {
            if push.state == DatatypeState::Subscribed {
                assert_eq!(push.transactions.len(), 1);
                assert!(push.transactions[0].operations[0].lamport < clock);
                let request = PushPullPack {
                    transactions: push.transactions.clone(),
                    checkpoint: push.checkpoint,
                    sseq_gc_safe: push.sseq_gc_safe,
                    has_more: push.has_more,
                    ..push.get_pulled_stub()
                };
                assert!(captured.lock().replace(request).is_none());
            } else {
                assert_eq!(push.state, DatatypeState::Subscribing);
                assert!(push.transactions.is_empty());
                assert_eq!(push.checkpoint, CheckPoint::default());
            }
        })
        .set_after_pull(|pull| {
            if pull.has_snapshot() {
                assert!(pull.error.is_none());
            } else {
                assert!(matches!(
                    pull.error,
                    Some(PushPullError::MissingSubscription(_))
                ));
            }
            Ok(())
        });

    let result = peer.sync();
    interceptor
        .set_before_push(|_| {})
        .set_after_pull(|_| Ok(()));
    result.unwrap();
    let delayed = delayed.lock().take().unwrap();
    assert!(server.read().max_sub_gens[&peer_client.get_cuid()] > delayed.sub_gen);
    {
        let recovered = wired.core.mutable.read();
        assert_eq!(recovered.checkpoint, CheckPoint::new(head, 0));
        assert_eq!(recovered.op_id.lamport, clock);
        assert!(recovered.push_buffer.is_empty());
    }
    assert_eq!(peer.get_state(), DatatypeState::Subscribed);
    assert_eq!(peer.get_state_bytes(), 0);

    let replay = f.connectivity.push_pull(&delayed).unwrap();
    assert!(matches!(
        replay.error,
        Some(PushPullError::MissingSubscription(_))
    ));
    {
        let backend = server.read();
        assert_eq!(backend.synced.sseq_at_server, head);
        assert_eq!(backend.synced.lamport, clock);
        assert_eq!(backend.synced.crdt.logical_state_bytes(), 0);
    }

    peer.put("k", 4).unwrap();
    peer.sync().unwrap();
    assert!(server.read().synced.lamport > clock);
    map.sync().unwrap();
    assert_eq!(
        map.get("k").map(|v| v.deserialize::<i32>().unwrap()),
        Some(4)
    );
}

#[test]
fn can_collect_only_map_deletes_acknowledged_by_a_readonly_peer() {
    let f = TestFixture::new(get_test_ids!());
    let client = f.client("writer");
    let map = client.create_datatype(&f.key).build_map().unwrap();
    map.transaction("seed", |map| {
        for key in ["a", "b", "keep"] {
            map.put(key, 1)?;
        }
        Ok(())
    })
    .unwrap();
    map.sync().unwrap();
    let reader_client = f.client("reader");
    let reader = reader_client
        .subscribe_datatype(&f.key)
        .with_readonly()
        .build_map()
        .unwrap();
    reader.sync().unwrap();

    map.remove("a").unwrap();
    map.sync().unwrap();
    reader.sync().unwrap(); // Applies deletion 2, still reports progress at 1.
    map.remove("b").unwrap();
    map.sync().unwrap();
    map.sync().unwrap();
    let server = f.server();
    let live_bytes = 42 + "keep".len() as u64 + 1;
    let deleted_bytes = 42 + 1;
    assert_eq!(server.read().synced.sseq_gc_safe, 1);
    assert_eq!(map.get_state_bytes(), live_bytes + 2 * deleted_bytes);

    reader.sync().unwrap(); // Reports 2, applies deletion 3.
    map.sync().unwrap();
    assert_eq!(server.read().synced.sseq_gc_safe, 2);
    {
        let backend = server.read();
        let state = backend.synced.crdt.as_map().unwrap();
        assert_eq!(state.tombstone_sseq("a"), None);
        assert_eq!(state.tombstone_sseq("b"), Some(3));
        assert_eq!(
            backend.synced.crdt.logical_state_bytes(),
            live_bytes + deleted_bytes
        );
    }
    for replica in [&map, &reader] {
        assert_eq!(replica.to_json().unwrap(), serde_json::json!({"keep": 1}));
        assert_eq!(replica.get_state_bytes(), live_bytes + deleted_bytes);
    }

    reader.unsubscribe().unwrap();
    reader.sync().unwrap();
    map.sync().unwrap();
    assert_eq!(server.read().synced.sseq_gc_safe, 3);
    assert_eq!(map.get_state_bytes(), live_bytes);
    assert_eq!(
        map.get("keep").map(|v| v.deserialize::<i32>().unwrap()),
        Some(1)
    );
}
