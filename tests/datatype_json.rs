use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use qortoo::{Client, Datatype, DatatypeError, QJson, QValue};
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
    map.put("null", QJson(b"null")).unwrap();
    map.put("deleted", QJson(b"true")).unwrap();
    map.remove("deleted").unwrap();

    assert_eq!(
        values.map(|datatype| datatype.to_json().unwrap()),
        [json!(i64::MIN), stored, json!({"null": null})]
    );
    for value in [json!(true), json!("ready"), json!({"theme": "dark"})] {
        variable.set(&value).unwrap();
        assert_eq!(variable.to_json().unwrap(), value);
    }
    variable.set(QJson(b"1e400")).unwrap();
    assert!(matches!(
        variable.to_json(),
        Err(DatatypeError::ValueConversion(_))
    ));
    assert_eq!(&*variable.get(), b"1e400");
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

#[test]
#[serial]
fn can_trace_each_public_list_write_once_including_invalid_input() {
    use std::sync::mpsc;

    struct ListSpans(mpsc::Sender<&'static str>);

    impl<S: Subscriber> Layer<S> for ListSpans {
        fn on_new_span(&self, attrs: &Attributes<'_>, _: &Id, _: Context<'_, S>) {
            let metadata = attrs.metadata();
            if metadata.target() == "qortoo::datatypes::list" {
                self.0.send(metadata.name()).unwrap();
            }
        }
    }

    let owner = Client::builder("datatype-json", "trace-writer")
        .build_and_open()
        .unwrap();
    let list = owner.create_datatype("items").build_list().unwrap();
    let (send, receive) = mpsc::channel();
    let subscriber = tracing_subscriber::registry().with(ListSpans(send));
    tracing::subscriber::with_default(subscriber, || {
        list.insert(0, 1).unwrap();
        list.insert(0, QJson(b"2")).unwrap();
        list.insert_many(0, [3, 4]).unwrap();
        list.insert_many(0, [QJson(b"5"), QJson(b"6")]).unwrap();
        list.update(0, 7).unwrap();
        list.update(0, QJson(b"8")).unwrap();
        list.update_many(0, [9, 10]).unwrap();
        list.update_many(0, [QJson(b"11"), QJson(b"12")]).unwrap();
        list.delete(0).unwrap();
        list.delete_many(0, 2).unwrap();

        assert!(list.insert_many(0, &[] as &[i32]).is_err());
        assert!(list.insert(0, QJson(b"invalid")).is_err());
        assert!(list.update_many(0, [QJson(b"invalid")]).is_err());
    });
    assert_eq!(
        receive.try_iter().collect::<Vec<_>>(),
        [
            "insert",
            "insert",
            "insert_many",
            "insert_many",
            "update",
            "update",
            "update_many",
            "update_many",
            "delete",
            "delete_many",
            "insert_many",
            "insert",
            "update_many",
        ]
    );
}

#[test]
#[serial]
fn can_decode_previous_json_after_replacing_values_and_dropping_handles() {
    let original = br#"  { "score": 42, "name": "private" } "#;
    let previous: [QValue; 3] = {
        let client = Client::builder("datatype-json", "writer")
            .build_and_open()
            .unwrap();
        let variable = client.create_datatype("variable").build_variable().unwrap();
        let map = client.create_datatype("map").build_map().unwrap();
        let list = client.create_datatype("list").build_list().unwrap();
        variable.set(QJson(original)).unwrap();
        map.put("key", QJson(original)).unwrap();
        list.insert(0, QJson(original)).unwrap();
        [
            variable.set(false).unwrap(),
            map.put("key", QJson(b"1")).unwrap().unwrap(),
            list.delete(0).unwrap(),
        ]
    };
    for value in previous {
        assert_eq!(value.as_bytes(), original);
        assert_eq!(value.as_str().as_bytes(), original);
        let cloned = value.clone();
        assert_eq!(cloned.as_bytes().as_ptr(), value.as_bytes().as_ptr());
        assert!(!format!("{value:?}").contains("private"));
        assert!(matches!(
            value.deserialize::<u32>(),
            Err(DatatypeError::ValueConversion(_))
        ));
        assert_eq!(value.to_value().unwrap()["score"], 42);
    }
}

#[test]
#[serial]
fn can_replace_json_beyond_value_limits_without_decoding_it() {
    let client = Client::builder("datatype-json", "large")
        .build_and_open()
        .unwrap();
    let variable = client.create_datatype("variable").build_variable().unwrap();
    let map = client.create_datatype("map").build_map().unwrap();
    let list = client.create_datatype("list").build_list().unwrap();
    let deep = format!("{}0{}", "[".repeat(130), "]".repeat(130));
    for raw in ["1e400", deep.as_str()] {
        variable.set(QJson(raw.as_bytes())).unwrap();
        map.put("key", QJson(raw.as_bytes())).unwrap();
        list.insert(0, QJson(raw.as_bytes())).unwrap();
        let reads = [
            variable.get(),
            map.get("key").unwrap(),
            list.get(0).unwrap(),
        ];
        let batch = list.get_many(0, 1).unwrap();
        assert_eq!(batch[0].as_bytes().as_ptr(), reads[2].as_bytes().as_ptr());
        let replaced = [
            variable.set(1).unwrap(),
            map.remove("key").unwrap().unwrap(),
            list.update(0, 1).unwrap(),
        ];
        for (read, old) in reads.into_iter().zip(replaced) {
            assert_eq!(read.as_bytes().as_ptr(), old.as_bytes().as_ptr());
            assert_eq!(read.as_str(), raw);
            assert!(matches!(
                old.to_value(),
                Err(DatatypeError::ValueConversion(_))
            ));
        }
        assert_eq!(variable.get().deserialize::<u32>().unwrap(), 1);
        assert!(map.is_empty());
        assert_eq!(list.get(0).unwrap().deserialize::<u32>().unwrap(), 1);
    }
}

#[test]
#[serial]
fn can_distinguish_byte_slices_from_json_and_reuse_previous_values_across_writes() {
    let client = Client::builder("datatype-json", "reuse")
        .build_and_open()
        .unwrap();
    let variable = client.create_datatype("variable").build_variable().unwrap();
    let map = client.create_datatype("map").build_map().unwrap();
    let list = client.create_datatype("list").build_list().unwrap();
    let bytes = b"123".as_slice();
    variable.set(bytes).unwrap();
    let array = variable.set(QJson(bytes)).unwrap();
    assert_eq!(array.as_str(), "[49,50,51]");
    let number = variable.set(&array).unwrap();
    assert_eq!(number.as_str(), "123");

    map.put("key", &number).unwrap();
    let previous = map.put("key", array).unwrap().unwrap();
    assert_eq!(previous.as_bytes().as_ptr(), number.as_bytes().as_ptr());
    list.insert(0, previous).unwrap();
    let original = list.update(0, &number).unwrap();
    assert_eq!(original.as_bytes().as_ptr(), number.as_bytes().as_ptr());

    let raw = [QJson(b" null ".as_slice()), QJson(b"1e400".as_slice())];
    list.insert_many(1, raw.as_slice()).unwrap();
    let deleted = list.delete_many(1, 2).unwrap();
    list.insert_many(0, &deleted).unwrap();
    let replaced = list.update_many(0, deleted).unwrap();
    let current = list.delete_many(0, 2).unwrap();
    for ((before, after), expected) in replaced.iter().zip(current).zip(raw) {
        assert_eq!(after.as_bytes(), expected.0);
        assert_eq!(after.as_bytes().as_ptr(), before.as_bytes().as_ptr());
    }
}

#[test]
#[serial]
fn can_write_json_text_and_owned_buffers_without_reserializing() {
    let client = Client::builder("datatype-json", "inputs")
        .build_and_open()
        .unwrap();
    let variable = client.create_datatype("variable").build_variable().unwrap();
    let map = client.create_datatype("map").build_map().unwrap();
    let list = client.create_datatype("list").build_list().unwrap();

    variable.set("123").unwrap();
    let string = variable.set(QJson("123")).unwrap();
    assert_eq!(string.as_str(), r#""123""#);
    assert_eq!(&*variable.get(), b"123");

    let text = r#" { "n": 1.00 } "#;
    map.put("key", QJson(text.to_owned())).unwrap();
    let previous = map.put("key", QJson(b" null ".to_vec())).unwrap().unwrap();
    assert_eq!(previous.as_str(), text);
    assert_eq!(&*map.get("key").unwrap(), b" null ");

    let inputs = [QJson(String::from(" 1 ")), QJson(String::from("true"))];
    list.insert_many(0, &inputs).unwrap();
    assert!(matches!(
        list.update_many(0, [QJson("2"), QJson("invalid")]),
        Err(DatatypeError::ValueConversion(_))
    ));
    let previous = list.update_many(0, inputs).unwrap();
    assert_eq!(previous[0].as_str(), " 1 ");
    assert_eq!(previous[1].as_str(), "true");
}
