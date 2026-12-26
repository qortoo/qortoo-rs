use std::time::Duration;

use tracing::instrument;

use crate::{
    Client, DataType, DatatypeError, DatatypeState,
    datatypes::{
        datatype::Datatype, tests::manual_attribute, transactional::TransactionalDatatype,
    },
    utils::test_utils::{
        get_test_collection_name, get_test_func_name, get_test_ids, local_connectivity,
    },
};

#[test]
#[instrument]
fn can_call_datatype_trait_methods() {
    let attr = manual_attribute(DataType::Counter);
    let key = attr.key.as_ref();
    let data =
        TransactionalDatatype::new_arc(attr.clone(), DatatypeState::Creating, Default::default())
            .unwrap();
    assert_eq!(data.get_key(), key);
    assert_eq!(data.get_type(), DataType::Counter);
    assert_eq!(data.get_state(), DatatypeState::Creating);
    assert_eq!(data.get_state_bytes(), 8);
    assert_eq!(data.get_server_version(), 0);
    assert_eq!(data.get_client_version(), 0);
    assert_eq!(data.get_synced_client_version(), 0);
}

#[test]
fn can_read_counter_and_variable_logical_state_sizes() {
    let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
        .build_and_open()
        .unwrap();
    let counter = client.create_datatype("counter").build_counter().unwrap();
    let variable = client.create_datatype("variable").build_variable().unwrap();
    assert_eq!(variable.get_state_bytes(), 4);
    counter.increase().unwrap();
    variable.set(crate::QJson(b" [1, 2, 3] ")).unwrap();
    assert_eq!(counter.get_state_bytes(), 8);
    assert_eq!(variable.get_state_bytes(), 11);
    assert_eq!(
        client.get_datatype("variable").unwrap().get_state_bytes(),
        11
    );
}

#[test]
#[instrument]
fn can_use_sync_method() {
    let connectivity = local_connectivity();
    connectivity.set_realtime(false);
    let (collection, key, resource_id) = get_test_ids!();

    let client1 = Client::builder(collection, key.clone())
        .with_connectivity(connectivity.clone())
        .build_and_open()
        .unwrap();
    let counter1 = client1.create_datatype(key).build_counter().unwrap();

    let interceptor1 = connectivity
        .get_wired_interceptor(&resource_id, &client1.get_cuid())
        .unwrap();

    // produce push_pull error
    interceptor1
        .set_after_pull(|_pull| Err(DatatypeError::SyncFailed("injected".into()).mapping()));

    assert!(matches!(
        counter1.sync().unwrap_err(),
        DatatypeError::SyncFailed(_)
    ));
    assert_eq!(counter1.get_state(), DatatypeState::Creating);

    // make a success case
    interceptor1.set_after_pull(|_pull| Ok(()));
    assert!(counter1.sync().is_ok());
    assert_eq!(counter1.get_state(), DatatypeState::Subscribed);
}

#[test]
#[instrument]
fn can_reject_unsubscribe_before_subscribed() {
    let connectivity = local_connectivity();
    connectivity.set_realtime(false);
    let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
        .with_connectivity(connectivity)
        .build_and_open()
        .unwrap();
    let counter = client
        .create_datatype(get_test_func_name!())
        .build_counter()
        .unwrap();

    assert!(matches!(
        counter.unsubscribe().unwrap_err(),
        DatatypeError::NotWritable(_)
    ));
    assert_eq!(counter.get_state(), DatatypeState::Creating);
}

#[test]
#[instrument]
fn can_mark_unsubscribing() {
    let connectivity = local_connectivity();
    connectivity.set_realtime(false);
    let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
        .with_connectivity(connectivity)
        .build_and_open()
        .unwrap();
    let counter = client
        .create_datatype(get_test_func_name!())
        .build_counter()
        .unwrap();
    counter.sync().unwrap();
    assert_eq!(counter.get_state(), DatatypeState::Subscribed);

    counter.unsubscribe().unwrap();

    assert_eq!(counter.get_state(), DatatypeState::Unsubscribing);
}

#[test]
#[instrument]
fn can_reject_write_and_repeated_unsubscribe_while_unsubscribing() {
    let connectivity = local_connectivity();
    connectivity.set_realtime(false);
    let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
        .with_connectivity(connectivity)
        .build_and_open()
        .unwrap();
    let counter = client
        .create_datatype(get_test_func_name!())
        .build_counter()
        .unwrap();
    counter.sync().unwrap();

    counter.unsubscribe().unwrap();

    assert_eq!(counter.get_state(), DatatypeState::Unsubscribing);
    assert!(matches!(
        counter.increase().unwrap_err(),
        DatatypeError::NotWritable(_)
    ));
    assert!(matches!(
        counter.unsubscribe().unwrap_err(),
        DatatypeError::NotWritable(_)
    ));
}

#[test]
#[instrument]
fn can_sync_unsubscribe_to_disabled() {
    let connectivity = local_connectivity();
    connectivity.set_realtime(false);
    let (collection, key, resource_id) = get_test_ids!();
    let client = Client::builder(collection, get_test_func_name!())
        .with_connectivity(connectivity.clone())
        .build_and_open()
        .unwrap();
    let counter = client.create_datatype(key).build_counter().unwrap();
    counter.sync().unwrap();

    counter.unsubscribe().unwrap();
    assert_eq!(counter.get_state(), DatatypeState::Unsubscribing);
    counter.sync().unwrap();

    assert_eq!(counter.get_state(), DatatypeState::Disabled);
    assert!(
        connectivity
            .get_local_datatype_server(&resource_id)
            .is_none()
    );
}

#[test]
#[instrument]
fn can_disable_unsubscribing_on_protocol_violation() {
    let connectivity = local_connectivity();
    connectivity.set_realtime(false);
    let (collection, key, resource_id) = get_test_ids!();
    let client = Client::builder(collection, get_test_func_name!())
        .with_connectivity(connectivity.clone())
        .build_and_open()
        .unwrap();
    let counter = client.create_datatype(key).build_counter().unwrap();
    counter.sync().unwrap();
    counter.unsubscribe().unwrap();

    let interceptor = connectivity
        .get_wired_interceptor(&resource_id, &client.get_cuid())
        .unwrap();
    interceptor.set_after_pull(|pull| {
        pull.state = DatatypeState::Subscribed;
        Ok(())
    });

    assert!(matches!(
        counter.sync().unwrap_err(),
        DatatypeError::ServerRejected(_)
    ));
    assert_eq!(counter.get_state(), DatatypeState::Disabled);
    assert!(client.get_datatype(counter.get_key()).is_none());
}

#[test]
#[instrument]
fn can_unsubscribe_with_pending_transactions() {
    let connectivity = local_connectivity();
    connectivity.set_realtime(false);
    let (collection, key, _) = get_test_ids!();
    let client1 = Client::builder(collection.clone(), "client1")
        .with_connectivity(connectivity.clone())
        .build_and_open()
        .unwrap();
    let client2 = Client::builder(collection, "client2")
        .with_connectivity(connectivity)
        .build_and_open()
        .unwrap();

    let counter1 = client1
        .create_datatype(key.clone())
        .build_counter()
        .unwrap();
    counter1.sync().unwrap();

    let counter2 = client2.subscribe_datatype(key).build_counter().unwrap();
    counter2.sync().unwrap();
    assert_eq!(counter2.get_value(), 0);

    counter1.increase_by(7).unwrap();
    counter1.unsubscribe().unwrap();
    counter1.sync().unwrap();
    assert_eq!(counter1.get_state(), DatatypeState::Disabled);

    counter2.sync().unwrap();
    assert_eq!(counter2.get_value(), 7);
}

#[test]
#[instrument]
fn can_auto_sync_unsubscribe_in_realtime() {
    let connectivity = local_connectivity();
    let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
        .with_connectivity(connectivity)
        .build_and_open()
        .unwrap();
    let counter = client
        .create_datatype(get_test_func_name!())
        .build_counter()
        .unwrap();

    awaitility::at_most(Duration::from_secs(1))
        .poll_interval(Duration::from_micros(100))
        .until(|| counter.get_state() == DatatypeState::Subscribed);

    counter.unsubscribe().unwrap();

    awaitility::at_most(Duration::from_secs(1))
        .poll_interval(Duration::from_micros(100))
        .until(|| counter.get_state() == DatatypeState::Disabled);
}
