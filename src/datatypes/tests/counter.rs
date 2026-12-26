use std::{sync::Arc, time::Duration};

use parking_lot::Mutex;
use tracing::{Span, info_span, instrument};
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::{
    Client, DataType, DatatypeError, DatatypeHandler, DatatypeState,
    datatypes::{counter::Counter, datatype::Datatype, option::DatatypeOption},
    utils::test_utils::{get_test_collection_name, get_test_func_name, local_connectivity},
};

#[rstest::rstest]
#[case(false)]
#[case(true)]
#[instrument]
fn can_notify_on_error_when_enqueue_fails(#[case] explicit: bool) {
    let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
        .build_and_open()
        .unwrap();
    let counter = client
        .create_datatype(get_test_func_name!())
        .build_counter()
        .unwrap();
    counter.increase_by(3).unwrap();

    let received = Arc::new(Mutex::new(Vec::new()));
    let received_in_handler = received.clone();
    counter.set_handler(
        1,
        DatatypeHandler::new().set_on_error(move |_ds, err| {
            received_in_handler.lock().push(err);
        }),
    );

    let reject_enqueue = |c: &Counter| {
        // Bypass the clamp in DatatypeOption::new to inject a capacity rejection.
        c.datatype.core.mutable.write().push_buffer.option = Arc::new(DatatypeOption {
            max_mem_size_of_push_buffer: 0,
        });
    };
    let result = if explicit {
        counter.transaction("oversize", move |c| {
            c.increase_by(100).unwrap();
            reject_enqueue(&c);
            Ok(())
        })
    } else {
        reject_enqueue(&counter);
        counter.increase_by(100).map(|_| ())
    };
    assert_eq!(result, Err(DatatypeError::PushBufferExceededMaxMemSize));

    // The failed transaction was rolled back and the datatype stays alive.
    assert_eq!(counter.get_value(), 3);
    assert_ne!(counter.get_state(), DatatypeState::Disabled);

    awaitility::at_most(Duration::from_secs(1))
        .poll_interval(Duration::from_millis(1))
        .until(|| !received.lock().is_empty());
    assert_eq!(
        *received.lock(),
        vec![DatatypeError::PushBufferExceededMaxMemSize]
    );
    counter.datatype.core.mutable.write().push_buffer.option = Default::default();
    assert_eq!(counter.increase_by(1).unwrap(), 4);
}

#[test]
fn can_assert_send_and_sync_traits() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Counter>();
}

#[test]
fn can_continue_writing_after_sync_reclaims_a_small_buffer() {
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
    counter.increase_by(1).unwrap();
    let capacity = {
        let mut mutable = counter.datatype.core.mutable.write();
        let capacity = mutable.push_buffer.mem_size;
        mutable.push_buffer.option = Arc::new(DatatypeOption {
            max_mem_size_of_push_buffer: capacity,
        });
        capacity
    };
    assert_eq!(
        counter.increase_by(100),
        Err(DatatypeError::PushBufferExceededMaxMemSize)
    );
    assert_eq!(counter.get_value(), 1);
    for expected in 1..=20 {
        counter.sync().unwrap();
        {
            let mutable = counter.datatype.core.mutable.read();
            assert_eq!(mutable.push_buffer.mem_size, 0);
            assert_eq!(mutable.push_buffer.iter().count(), 0);
            assert_eq!(mutable.push_buffer.first_cseq, 0);
            assert_eq!(mutable.push_buffer.last_cseq, expected);
        }
        assert_eq!(counter.get_value(), expected as i64);
        assert_eq!(counter.get_client_version(), expected);
        assert_eq!(counter.get_synced_client_version(), expected);
        assert_eq!(counter.get_server_version(), expected);
        counter.sync().unwrap();
        assert_eq!(counter.get_server_version(), expected);
        if expected < 20 {
            assert_eq!(counter.increase_by(1).unwrap(), (expected + 1) as i64);
            assert_eq!(
                counter.datatype.core.mutable.read().push_buffer.mem_size,
                capacity
            );
        }
    }
}

#[test]
#[instrument]
fn can_call_public_blanket_trait_methods() {
    let counter = Counter::new_for_test(DatatypeState::Subscribed);
    assert_eq!(counter.get_type(), DataType::Counter);
    assert_eq!(counter.get_key(), get_test_func_name!());
    assert_eq!(counter.get_state(), DatatypeState::Subscribed);
}

#[test]
#[instrument]
fn can_use_counter_operations() {
    let counter = Counter::new_for_test(DatatypeState::Creating);
    assert_eq!(1, counter.increase().unwrap());
    assert_eq!(11, counter.increase_by(10).unwrap());
    assert_eq!(11, counter.get_value());
}

#[test]
#[instrument]
fn can_use_transaction() {
    let counter = Counter::new_for_test(Default::default());
    let result1 = counter.transaction("success", |c| {
        c.increase_by(1).unwrap();
        c.increase_by(2).unwrap();
        Ok(())
    });
    assert!(result1.is_ok());
    assert_eq!(3, counter.get_value());

    let result2 = counter.transaction("failure", |c| {
        c.increase_by(11).unwrap();
        c.increase_by(22).unwrap();
        Err("failed".into())
    });
    assert!(result2.is_err());
    assert_eq!(3, counter.get_value());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 10)]
#[instrument]
async fn can_run_transactions_concurrently() {
    let counter = Counter::new_for_test(DatatypeState::Creating);
    let mut join_handles = vec![];
    let parent_span = Span::current();

    for i in 0..5 {
        let counter = counter.clone();
        let parent_span = parent_span.clone();
        join_handles.push(tokio::spawn(async move {
            let thread_span = info_span!("run_transaction", i = i);
            // Only set parent if the span is enabled to avoid SpanDisabled error
            if !parent_span.is_disabled() {
                let _ = thread_span.set_parent(parent_span.context());
            }
            let _g1 = thread_span.enter();
            let tag = format!("tag:{i}");
            counter.transaction(tag, move |c| {
                c.increase_by(i).unwrap();
                Ok(())
            })
        }));
    }

    for jh in join_handles {
        let _ = jh.await.unwrap();
    }
    assert_eq!(1 + 2 + 3 + 4, counter.get_value());
}
