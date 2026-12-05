use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use qortoo::{Client, Datatype, DatatypeError};
use serde_json::{Value, json};
use serial_test::serial;
use tracing::{Id, Subscriber, span::Attributes};
use tracing_subscriber::{Layer, layer::Context, prelude::*};

#[test]
#[serial]
fn can_read_local_json_through_the_datatype_trait() {
    let client = Client::builder("datatype-json", "reader")
        .build_and_open()
        .unwrap();
    let counter = client.create_datatype("counter").build_counter().unwrap();
    let variable = client.create_datatype("variable").build_variable().unwrap();
    let map = client.create_datatype("map").build_map().unwrap();
    let values: [&dyn Datatype; 3] = [&counter, &variable, &map];
    assert_eq!(
        values.map(|datatype| datatype.to_json().unwrap()),
        [json!(0), Value::Null, json!({})]
    );

    counter.increase_by(i64::MIN).unwrap();
    let stored = json!([true, "ready", {"theme": "dark"}]);
    variable.set(&stored).unwrap();
    map.put_raw("null", b"null").unwrap();
    map.put_raw("deleted", b"true").unwrap();
    map.remove_raw("deleted").unwrap();

    assert_eq!(
        values.map(|datatype| datatype.to_json().unwrap()),
        [json!(i64::MIN), stored, json!({"null": null})]
    );
    for value in [json!(true), json!("ready"), json!({"theme": "dark"})] {
        variable.set(&value).unwrap();
        assert_eq!(variable.to_json().unwrap(), value);
    }
    variable.set_raw(b"1e400").unwrap();
    assert!(matches!(
        variable.to_json(),
        Err(DatatypeError::ValueConversion(_))
    ));
    assert_eq!(&*variable.get_raw(), b"1e400");
}

#[test]
#[serial]
fn can_trace_each_json_read_once() {
    struct JsonSpans(Arc<AtomicUsize>);

    impl<S: Subscriber> Layer<S> for JsonSpans {
        fn on_new_span(&self, attrs: &Attributes<'_>, _: &Id, _: Context<'_, S>) {
            if attrs.metadata().name() == "to_json" {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    let count = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(JsonSpans(count.clone()));
    tracing::subscriber::with_default(subscriber, || {
        let client = Client::builder("datatype-json", "trace-reader")
            .build_and_open()
            .unwrap();
        let counter = client.create_datatype("counter").build_counter().unwrap();
        let map = client.create_datatype("map").build_map().unwrap();
        let variable = client.create_datatype("variable").build_variable().unwrap();

        map.to_json().unwrap();
        assert_eq!(count.load(Ordering::Relaxed), 1);
        (&variable as &dyn Datatype).to_json().unwrap();
        assert_eq!(count.load(Ordering::Relaxed), 2);
        counter.to_json().unwrap();
        assert_eq!(count.load(Ordering::Relaxed), 3);
    });
}
