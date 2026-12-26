use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use tracing::instrument;

use crate::{
    Client, DatatypeError, DatatypeState, ServerRejectReason,
    datatypes::datatype::Datatype,
    errors::datatypes::DatatypeErrorWithAction,
    utils::test_utils::{
        get_test_collection_name, get_test_func_name, get_test_ids, local_connectivity,
    },
};

fn make_backoff_error() -> DatatypeErrorWithAction {
    DatatypeError::SyncFailed("injected".to_string()).mapping()
}

fn make_pause_sync_error() -> DatatypeErrorWithAction {
    DatatypeError::ServerRejected(ServerRejectReason::ProtocolViolation(
        "injected".to_string(),
    ))
    .mapping()
}

/// Test that an explicit sync() call bypasses the BackOff wait via the unbounded channel.
/// After a SyncFailed error sets BackOff on the event loop, the next sync()
/// is still processed immediately (not after the 500ms delay).
#[test]
#[instrument]
fn can_manually_retry_after_backoff_error() {
    let connectivity = local_connectivity();
    connectivity.set_realtime(false);
    let (collection, key, resource_id) = get_test_ids!();
    let client = Client::builder(collection, "client")
        .with_connectivity(connectivity.clone())
        .build_and_open()
        .unwrap();
    let counter = client.create_datatype(key).build_counter().unwrap();

    let interceptor = connectivity
        .get_wired_interceptor(&resource_id, &client.get_cuid())
        .unwrap();

    // inject SyncFailed → maps to RecoveryAction::RetryWithBackOff
    interceptor.set_after_pull(|_| Err(make_backoff_error()));

    let err = counter.sync().unwrap_err();
    assert!(matches!(err, DatatypeError::SyncFailed(_)));
    // RetryWithBackOff leaves the datatype untouched → no state change
    assert_eq!(counter.get_state(), DatatypeState::Creating);

    // explicit sync() sends to unbounded channel → bypasses 500ms BackOff wait
    interceptor.set_after_pull(|_| Ok(()));
    assert!(counter.sync().is_ok());
    assert_eq!(counter.get_state(), DatatypeState::Subscribed);
}

/// Test that the event loop auto-retries after the BackOff timeout expires (~500ms).
/// Without any manual sync() call, the event loop's select! default(500ms) fires
/// and triggers a retry push_pull().
#[test]
#[instrument]
fn can_auto_retry_after_backoff_timeout() {
    let connectivity = local_connectivity();
    connectivity.set_realtime(false);
    let (collection, key, resource_id) = get_test_ids!();

    let client = Client::builder(collection, "client")
        .with_connectivity(connectivity.clone())
        .build_and_open()
        .unwrap();
    let counter = client.create_datatype(key).build_counter().unwrap();

    let interceptor = connectivity
        .get_wired_interceptor(&resource_id, &client.get_cuid())
        .unwrap();

    let pull_count = Arc::new(AtomicUsize::new(0));
    let pull_count_for_after_pull = pull_count.clone();
    interceptor.set_after_pull(move |_| {
        let count = pull_count_for_after_pull.fetch_add(1, Ordering::SeqCst) + 1;
        if count >= 3 {
            Ok(())
        } else {
            Err(make_backoff_error())
        }
    });

    // Enter BackOff deterministically. Leaving realtime enabled while installing the
    // interceptor races the initial push against this assertion and can complete all
    // retries before the test observes the Creating state.
    let err = counter.sync().unwrap_err();
    assert!(matches!(err, DatatypeError::SyncFailed(_)));
    assert_eq!(counter.get_state(), DatatypeState::Creating);
    connectivity.set_realtime(true);

    awaitility::at_most(Duration::from_secs(10))
        .poll_interval(Duration::from_millis(100))
        .until(|| counter.get_state() == DatatypeState::Subscribed);
}

/// Test that a successful manual retry exits BackOff immediately.
/// If BackOff is not cleared on success, the loop can fire one more timed retry.
#[test]
#[instrument]
fn can_block_extra_retry_after_successful_manual_retry() {
    let connectivity = local_connectivity();
    connectivity.set_realtime(false);
    let (collection, key, resource_id) = get_test_ids!();

    let client = Client::builder(collection, "client")
        .with_connectivity(connectivity.clone())
        .build_and_open()
        .unwrap();
    let counter = client.create_datatype(key).build_counter().unwrap();

    let interceptor = connectivity
        .get_wired_interceptor(&resource_id, &client.get_cuid())
        .unwrap();

    let should_fail = Arc::new(AtomicBool::new(true));
    let should_fail_for_after_pull = should_fail.clone();
    let pull_count = Arc::new(AtomicUsize::new(0));
    let pull_count_for_after_pull = pull_count.clone();
    interceptor.set_after_pull(move |_| {
        pull_count_for_after_pull.fetch_add(1, Ordering::SeqCst);
        if should_fail_for_after_pull.load(Ordering::SeqCst) {
            Err(make_backoff_error())
        } else {
            Ok(())
        }
    });

    // First, sync fails
    assert!(counter.sync().is_err());
    assert_eq!(pull_count.load(Ordering::SeqCst), 1);

    // Then, make sync not fail
    should_fail.store(false, Ordering::SeqCst);

    assert!(counter.sync().is_ok());
    assert_eq!(pull_count.load(Ordering::SeqCst), 2);

    // Check if no sync happens
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(pull_count.load(Ordering::SeqCst), 2);
}

/// Test that StopSync + Disable transitions datatype to Disabled and
/// does not keep retrying automatically afterward.
#[test]
#[instrument]
fn can_handle_pause_sync_error_without_auto_retry_loop() {
    let connectivity = local_connectivity();
    let (collection, key, resource_id) = get_test_ids!();

    let client = Client::builder(collection, "client")
        .with_connectivity(connectivity.clone())
        .build_and_open()
        .unwrap();
    let counter = client.create_datatype(key).build_counter().unwrap();

    let interceptor = connectivity
        .get_wired_interceptor(&resource_id, &client.get_cuid())
        .unwrap();

    let pull_count = Arc::new(AtomicUsize::new(0));
    let pull_count_for_after_pull = pull_count.clone();
    interceptor.set_after_pull(move |_| {
        pull_count_for_after_pull.fetch_add(1, Ordering::SeqCst);
        Err(make_pause_sync_error())
    });

    assert!(counter.sync().is_err());
    assert_eq!(pull_count.load(Ordering::SeqCst), 1);
    assert_eq!(counter.get_state(), DatatypeState::Disabled);

    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(counter.get_state(), DatatypeState::Disabled);
    assert_eq!(pull_count.load(Ordering::SeqCst), 1);
}
