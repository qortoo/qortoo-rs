use rstest::rstest;
use tracing::instrument;

use crate::{
    Client, ClientError, Datatype, DatatypeError, DatatypeState,
    utils::test_utils::{get_test_collection_name, get_test_func_name, local_connectivity},
};

#[test]
#[instrument]
fn can_show_how_to_use_datatype_builder() {
    let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
        .build_and_open()
        .unwrap();
    let _counter = client
        .subscribe_datatype(get_test_func_name!())
        .with_max_memory_size_of_push_buffer(20_000_000)
        .build_counter()
        .unwrap();
}

#[test]
#[instrument]
fn can_create_readonly_counter() {
    let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
        .build_and_open()
        .unwrap();
    let counter = client
        .subscribe_datatype(get_test_func_name!())
        .with_readonly()
        .build_counter()
        .unwrap();

    // Read operations should work
    assert_eq!(counter.get_value(), 0);

    // Write operations should fail
    assert!(matches!(
        counter.increase().unwrap_err(),
        DatatypeError::NotWritable(_)
    ));

    // Transaction should fail — either NotWritable (state not yet synced) or
    // ReadonlyViolation (state already synced to Subscribed by the time this runs)
    let tx_result = counter.transaction("test-tx", |c| {
        c.increase().unwrap();
        Ok(())
    });
    assert!(matches!(
        tx_result.unwrap_err(),
        DatatypeError::NotWritable(_) | DatatypeError::ReadonlyViolation
    ));
    assert_eq!(counter.get_value(), 0);
}

#[test]
#[instrument]
fn can_check_read_only_state() {
    // Inspect builder states before synchronization can advance them.
    let connectivity = local_connectivity();
    connectivity.set_realtime(false);
    let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
        .with_connectivity(connectivity)
        .build_and_open()
        .unwrap();

    let counter = client.create_datatype("create_dt").build_counter().unwrap();

    assert!(counter.increase().is_ok());

    let counter = client
        .subscribe_datatype("subscribe_dt")
        .build_counter()
        .unwrap();
    assert_eq!(counter.get_state(), DatatypeState::Subscribing);
    assert!(matches!(
        counter.increase().unwrap_err(),
        DatatypeError::NotWritable(_)
    ));

    let counter = client
        .subscribe_or_create_datatype("subscribe_or_create_dt")
        .build_counter()
        .unwrap();
    assert_eq!(counter.get_state(), DatatypeState::SubscribingOrCreating);
    assert!(counter.increase().is_ok());
}

#[rstest]
#[case::success("hello", true)]
#[case::fail("", false)]
#[case::fail("hello\0world", false)]
#[instrument]
fn can_fail_with_invalid_datatype_keys(#[case] key: &str, #[case] success_expected: bool) {
    let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
        .build_and_open()
        .unwrap();
    let ret = client.create_datatype(key).build_counter();
    assert_eq!(ret.is_ok(), success_expected);
    if !success_expected {
        let error = ret.err().unwrap();
        assert_eq!(
            error,
            ClientError::FailedToSubscribeOrCreateDatatype("".to_string())
        );
        assert_eq!(
            error.to_string(),
            format!(
                "[E101] cannot subscribe or create datatype: invalid datatype key '{key}': must be 1-255 bytes, must not contain null characters (\\0), and must not start with '$'"
            )
        );
    }
}

#[test]
#[instrument]
fn can_build_a_variable_via_datatype_builder() {
    let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
        .build_and_open()
        .unwrap();
    let variable = client
        .create_datatype(get_test_func_name!())
        .build_variable()
        .unwrap();
    assert_eq!(variable.get_type(), crate::DataType::Variable);
    assert_eq!(variable.get().to_value().unwrap(), serde_json::Value::Null);
}
