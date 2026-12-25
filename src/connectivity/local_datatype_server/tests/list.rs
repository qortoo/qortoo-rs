use serde_json::json;

use super::*;
use crate::{List, connectivity::Connectivity};

fn subscribe(f: &TestFixture, client: &Client) -> List {
    let list = client.subscribe_datatype(&f.key).build_list().unwrap();
    list.sync().unwrap();
    list
}

// List equality includes ordered IDs, values, timestamps, approvals and counters.
fn assert_replicas(f: &TestFixture, clients: &[&Client]) {
    let server = f.server();
    let server = server.read();
    for client in clients {
        let wired = server.get_wired_datatype(&client.get_cuid()).unwrap();
        assert_eq!(
            wired.core.mutable.read().crdt.as_list().unwrap(),
            server.synced.crdt.as_list().unwrap()
        );
    }
}

#[test]
fn can_keep_a_deleted_predecessor_through_history_pruning_and_snapshot_bootstrap() {
    let f = TestFixture::new(get_test_ids!());
    let a = f.client("owner");
    let b = f.client("peer");
    let c = f.client("late");
    let owner = a.create_datatype(&f.key).build_list().unwrap();
    owner.insert_many(0, ["a", "b"]).unwrap();
    owner.sync().unwrap();
    let peer = subscribe(&f, &b);
    // Each request carries only one transaction. The last one still needs a.
    let tag = "p".repeat(crate::defaults::DEFAULT_MAX_TRANSMISSION_BYTES as usize / 2 + 1);
    for value in ["B", "b"] {
        peer.transaction(tag.clone(), move |tx| {
            tx.update(1, value)?;
            Ok(())
        })
        .unwrap();
    }
    peer.transaction(tag, |tx| {
        tx.insert(1, "x")?;
        Ok(())
    })
    .unwrap();
    owner.delete(0).unwrap();
    owner.sync().unwrap();
    owner.sync().unwrap();
    let late = subscribe(&f, &c);
    late.sync().unwrap();
    assert_replicas(&f, &[&a, &c]);
    assert_eq!(late.get_state_bytes(), 2 * 62 + 3);
    peer.sync().unwrap();
    let server = f.server();
    {
        let state = server.read();
        assert!(state.synced.sseq_history_pruned >= 2);
        assert_eq!(state.synced.sseq_gc_safe, 1);
        assert_eq!(state.synced.crdt.logical_state_bytes(), 3 * 62 + 6);
    }
    assert_eq!(peer.to_json().unwrap(), json!(["x", "b"]));
    peer.sync().unwrap();
    assert_eq!(server.read().synced.sseq_gc_safe, 2);
    owner.sync().unwrap();
    late.sync().unwrap();
    assert_replicas(&f, &[&a, &b, &c]);
    assert_eq!(late.get_state_bytes(), 2 * 62 + 6);
    late.insert(1, "y").unwrap();
    late.sync().unwrap();
    owner.sync().unwrap();
    peer.sync().unwrap();
    assert_eq!(owner.to_json().unwrap(), json!(["x", "y", "b"]));
    assert_replicas(&f, &[&a, &b, &c]);
}

#[test]
fn can_retry_a_concurrent_delete_and_wait_for_the_later_acceptance() {
    let f = TestFixture::new(get_test_ids!());
    let a = f.client("owner");
    let b = f.client("peer");
    let owner = a.create_datatype(&f.key).build_list().unwrap();
    owner.insert_many(0, [1, 2]).unwrap();
    owner.sync().unwrap();
    let peer = subscribe(&f, &b);
    peer.delete(0).unwrap();
    // The higher Lamport deletion is accepted first, at sseq 2.
    owner
        .transaction("edit", |tx| {
            tx.update(0, 3)?;
            tx.delete_many(0, 2)?;
            Ok(())
        })
        .unwrap();
    owner.sync().unwrap();
    let interceptor = f.interceptor(&b);
    interceptor.set_after_pull(|pull| {
        assert_eq!(pull.checkpoint, CheckPoint::new(3, 1));
        Err(ConnectivityError::TimedOut("lost response".into())
            .to_datatype_error()
            .mapping())
    });
    assert!(peer.sync().is_err());
    assert_eq!(peer.get_synced_client_version(), 0);
    assert_eq!(peer.get_state_bytes(), 2 * 62 + 1);
    interceptor.set_after_pull(|_| Ok(()));
    peer.sync().unwrap();
    owner.sync().unwrap();
    assert_replicas(&f, &[&a, &b]);
    assert_eq!(owner.get_server_version(), 3);
    assert!(owner.is_empty());
    peer.sync().unwrap();
    assert_eq!(f.server().read().synced.sseq_gc_safe, 2);
    assert_eq!(peer.get_state_bytes(), 62);
    owner.sync().unwrap();
    peer.sync().unwrap();
    assert_replicas(&f, &[&a, &b]);
    assert_eq!(owner.get_state_bytes(), 0);
}

#[test]
fn can_reject_an_oversized_list_snapshot_until_tombstones_are_collected() {
    let f = TestFixture::new(get_test_ids!());
    let mut options = snapshot_write_options();
    options.compression = crate::SnapshotCompression::None;
    f.connectivity
        .create_collection_with_options(
            &f.collection,
            crate::CollectionInfo {
                max_snapshot_bytes: 1000,
                ..Default::default()
            },
            crate::LocalCollectionOptions::new(options),
        )
        .unwrap();
    let a = f.client("owner");
    let owner = a.create_datatype(&f.key).build_list().unwrap();
    owner.insert_many(0, vec![1; 512]).unwrap();
    owner.delete_many(0, 512).unwrap();
    owner.sync().unwrap();
    let b = f.client("reader");
    let reader = b.subscribe_datatype(&f.key).build_list().unwrap();
    assert!(matches!(
        reader.sync(),
        Err(DatatypeError::ServerRejected(
            crate::ServerRejectReason::SnapshotUnavailable(_)
        ))
    ));
    let server = f.server();
    assert!(!server.read().synced.checkpoints.contains_key(&b.get_cuid()));
    assert_eq!(reader.get_server_version(), 0);
    owner.sync().unwrap();
    assert_eq!(owner.get_state_bytes(), 0);
    let c = f.client("late");
    let late = subscribe(&f, &c);
    assert_eq!(late.get_server_version(), 2);
    assert_replicas(&f, &[&a, &c]);
}

#[test]
fn can_skip_replayed_inserts_and_update_only_the_original_targets() {
    let f = TestFixture::new(get_test_ids!());
    let a = f.client("owner");
    let b = f.client("peer");
    let owner = a.create_datatype(&f.key).build_list().unwrap();
    owner.sync().unwrap();
    let peer = subscribe(&f, &b);
    owner.insert_many(0, ["a", "b"]).unwrap();
    owner.insert(1, "c").unwrap();
    peer.insert_many(0, ["x", "y"]).unwrap();
    owner.sync().unwrap();
    let prefix = f
        .server()
        .read()
        .synced
        .history
        .iter()
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(prefix.len(), 2);
    peer.sync().unwrap();
    owner.sync().unwrap();
    let mut expected = if a.get_cuid() > b.get_cuid() {
        vec!["a", "c", "b", "x", "y"]
    } else {
        vec!["x", "y", "a", "c", "b"]
    };
    assert_eq!(owner.to_json().unwrap(), json!(expected));
    assert_replicas(&f, &[&a, &b]);
    owner.update_many(1, ["first", "second"]).unwrap();
    peer.insert(2, "between").unwrap();
    owner.sync().unwrap();
    f.interceptor(&b).set_after_pull(move |pull| {
        pull.transactions.splice(..0, prefix.clone());
        Ok(())
    });
    peer.sync().unwrap();
    owner.sync().unwrap();
    expected.splice(1..3, ["first", "between", "second"]);
    assert_eq!(peer.to_json().unwrap(), json!(expected));
    assert_replicas(&f, &[&a, &b]);
}

#[test]
fn can_fence_an_insert_after_predecessor_gc_and_list_recreation() {
    let f = TestFixture::new(get_test_ids!());
    let a = f.client("owner");
    let b = f.client("peer");
    let owner = a.create_datatype(&f.key).build_list().unwrap();
    owner.insert(0, 1).unwrap();
    owner.sync().unwrap();
    let peer = subscribe(&f, &b);
    peer.insert(1, 2).unwrap();
    owner.delete(0).unwrap();
    owner.sync().unwrap();
    let interceptor = f.interceptor(&b);
    f.remove_client_subscription(&b);
    owner.sync().unwrap();
    assert_eq!(owner.get_state_bytes(), 0);
    let delayed = Arc::new(parking_lot::Mutex::new(None));
    let captured = delayed.clone();
    interceptor.set_before_push(move |push| {
        if push.state == DatatypeState::Subscribed {
            assert_eq!(push.transactions.len(), 1);
            *captured.lock() = Some(PushPullPack {
                transactions: push.transactions.clone(),
                checkpoint: push.checkpoint,
                sseq_gc_safe: push.sseq_gc_safe,
                ..push.get_pulled_stub()
            });
        }
    });
    peer.sync().unwrap();
    interceptor.set_before_push(|_| {});
    let delayed = delayed.lock().take().unwrap();
    assert_eq!(peer.get_client_version(), 0);
    assert_eq!(peer.get_state_bytes(), 0);
    assert!(matches!(
        f.connectivity.push_pull(&delayed).unwrap().error,
        Some(PushPullError::MissingSubscription(_))
    ));
    let clock = f.server().read().synced.lamport;
    peer.insert(0, 3).unwrap();
    peer.sync().unwrap();
    assert!(f.server().read().synced.lamport > clock);
    owner.sync().unwrap();
    assert_eq!(owner.to_json().unwrap(), json!([3]));
    assert_replicas(&f, &[&a, &b]);
    peer.unsubscribe().unwrap();
    peer.sync().unwrap();
    owner.destroy().unwrap();
    owner.sync().unwrap();
    let replacement = a.create_datatype(&f.key).build_list().unwrap();
    replacement.insert(0, 4).unwrap();
    replacement.sync().unwrap();
    assert!(matches!(
        f.connectivity.push_pull(&delayed).unwrap().error,
        Some(PushPullError::ResourceDeleted)
    ));
    replacement.sync().unwrap();
    assert_eq!(replacement.to_json().unwrap(), json!([4]));
    assert_eq!(replacement.get_server_version(), 1);
}
