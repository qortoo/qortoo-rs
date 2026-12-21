use std::sync::Arc;

use qortoo::{
    Client, CollectionInfo, DataType, Datatype, DatatypeError, DatatypeSet, DatatypeState, List,
    LocalConnectivity, QJson, ServerRejectReason, SnapshotCodecKind, SnapshotCompression,
    SnapshotWriteOptions,
};
use serde_json::{Value, json};

fn backend() -> Arc<LocalConnectivity> {
    #[cfg(feature = "snapshot-bitcode")]
    let codec = SnapshotCodecKind::Bitcode;
    #[cfg(not(feature = "snapshot-bitcode"))]
    let codec = SnapshotCodecKind::Postcard;
    let backend = LocalConnectivity::new_arc_with_snapshot_options(SnapshotWriteOptions {
        codec,
        compression: SnapshotCompression::None,
    });
    backend.set_realtime(false);
    backend
}

fn client(backend: &Arc<LocalConnectivity>, alias: &str) -> Client {
    Client::builder("test-list", alias)
        .with_connectivity(backend.clone())
        .build_and_open()
        .unwrap()
}

#[test]
fn can_mix_owned_and_borrowed_inputs_across_list_writes() {
    let owner = client(&backend(), "inputs");
    let list = owner.create_datatype("items").build_list().unwrap();
    let names = vec![String::from("first"), String::from("last")];
    list.insert_many(0, names.as_slice()).unwrap();
    let previous = list.update(0, 42).unwrap();
    assert_eq!(previous.deserialize::<String>().unwrap(), names[0]);
    let replaced = list.update_many(0, names).unwrap();
    assert_eq!(replaced[0].deserialize::<i32>().unwrap(), 42);
    assert_eq!(
        list.get_many(0, 2)
            .unwrap()
            .iter()
            .map(|v| v.deserialize::<String>().unwrap())
            .collect::<Vec<_>>(),
        ["first", "last"]
    );
}

#[test]
fn can_address_visible_elements_and_preserve_json_bytes() {
    let owner = client(&backend(), "owner");
    let list = owner.create_datatype("items").build_list().unwrap();
    assert!(list.is_empty());
    list.insert_many(0, &[Value::Null, json!(123)]).unwrap();
    assert_eq!(list.get_state_bytes(), 2 * 62 + 7);
    assert_eq!(
        list.get(0).unwrap().deserialize::<Option<i32>>().unwrap(),
        None
    );
    assert!(matches!(
        list.get(0).unwrap().deserialize::<i32>(),
        Err(DatatypeError::ValueConversion(_))
    ));
    assert_eq!(list.delete(0).unwrap().to_value().unwrap(), Value::Null);
    assert_eq!(list.get_state_bytes(), 2 * 62 + 3);
    let raw = br#" { "b": 1.0, "a": null } "#;
    list.insert(1, QJson(raw)).unwrap();
    list.insert_many(0, [QJson(b"1"), QJson(b"2")]).unwrap();
    assert_eq!(
        list.get_many(0, 3)
            .unwrap()
            .iter()
            .map(|v| v.deserialize::<u32>().unwrap())
            .collect::<Vec<_>>(),
        [1, 2, 123]
    );
    assert_eq!(
        list.update_many(1, [20, 30])
            .unwrap()
            .iter()
            .map(|v| v.to_value().unwrap())
            .collect::<Vec<_>>(),
        [json!(2), json!(123)]
    );
    assert_eq!(
        list.update(0, "first").unwrap().to_value().unwrap(),
        json!(1)
    );
    assert_eq!(&*list.update(3, QJson(b"[1,2]")).unwrap(), raw);
    assert_eq!(list.len(), 4);
    assert_eq!(
        list.delete_many(1, 2)
            .unwrap()
            .iter()
            .map(|v| v.to_value().unwrap())
            .collect::<Vec<_>>(),
        [json!(20), json!(30)]
    );
    assert_eq!(list.to_json().unwrap(), json!(["first", [1, 2]]));
    let previous = list
        .update_many(0, [QJson(raw.as_slice()), QJson(b" 1e0 ".as_slice())])
        .unwrap();
    assert_eq!(&*previous[1], b"[1,2]");
    assert_eq!(&*list.get(0).unwrap(), raw);
    let values = list.get_many(0, 2).unwrap();
    assert_eq!(values[1].as_str(), " 1e0 ");
    assert_eq!(list.delete_many(0, 2).unwrap(), values);
    assert!(list.is_empty());
}

#[test]
fn can_reject_invalid_ranges_and_malformed_batches_without_recording_writes() {
    let owner = client(&backend(), "owner");
    let list = owner.create_datatype("items").build_list().unwrap();
    list.insert(0, 1).unwrap();
    assert!(matches!(
        list.get(1),
        Err(DatatypeError::InvalidArgument(_))
    ));
    for (pos, count) in [(0, 0), (1, 1), (0, usize::MAX), (usize::MAX, 1)] {
        assert!(matches!(
            list.get_many(pos, count),
            Err(DatatypeError::InvalidArgument(_))
        ));
        assert!(matches!(
            list.delete_many(pos, count),
            Err(DatatypeError::InvalidArgument(_))
        ));
    }
    for result in [
        list.insert_many(0, &[] as &[i32]),
        list.insert(2, 2),
        list.update_many(0, &[] as &[i32]).map(drop),
        list.update_many(0, [2, 3]).map(drop),
    ] {
        assert!(matches!(result, Err(DatatypeError::InvalidArgument(_))));
    }
    assert!(matches!(
        list.insert_many(0, [QJson("1"), QJson("0 1")]),
        Err(DatatypeError::ValueConversion(_))
    ));
    assert!(matches!(
        list.update(0, QJson(b"\"\xff\"")),
        Err(DatatypeError::ValueConversion(_))
    ));
    assert_eq!(list.get_client_version(), 1);
    assert_eq!(list.to_json().unwrap(), json!([1]));
}

#[test]
fn can_register_subscribe_and_destroy_a_list() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<List>();
    let backend = backend();
    let owner = client(&backend, "owner");
    let list = owner.create_datatype("items").build_list().unwrap();
    assert_eq!(list.get_type(), DataType::List);
    assert!(matches!(
        owner.get_datatype("items"),
        Some(DatatypeSet::List(_))
    ));
    list.insert_many(0, [1, 2]).unwrap();
    list.sync().unwrap();

    let reader = client(&backend, "reader");
    let observed = reader
        .subscribe_datatype("items")
        .with_readonly()
        .build_list()
        .unwrap();
    observed.sync().unwrap();
    assert_eq!(observed.get(1).unwrap().deserialize::<i32>().unwrap(), 2);
    assert!(matches!(
        observed.delete(1),
        Err(DatatypeError::ReadonlyViolation)
    ));

    let other = client(&backend, "other");
    let wrong = other.subscribe_datatype("items").build_map().unwrap();
    assert!(matches!(
        wrong.sync(),
        Err(DatatypeError::ServerRejected(
            ServerRejectReason::ResourceNotFound(_)
        ))
    ));
    let editor = client(&backend, "editor");
    let replica = editor
        .subscribe_or_create_datatype("items")
        .build_list()
        .unwrap();
    replica.sync().unwrap();
    list.transaction("edit", |tx| {
        tx.delete(0)?;
        tx.insert(1, "new")?;
        tx.update(1, "updated")?;
        Ok(())
    })
    .unwrap();
    list.sync().unwrap();
    replica.sync().unwrap();
    assert_eq!(replica.to_json().unwrap(), json!([2, "updated"]));
    owner.destroy_datatype("items").unwrap();
    assert_eq!(list.get_state(), DatatypeState::Destroying);
    list.sync().unwrap();
    assert_eq!(list.get_state(), DatatypeState::Disabled);
    assert!(owner.get_datatype("items").is_none());
}

#[test]
fn can_apply_value_limits_per_element_and_state_limits_at_commit() {
    // Each encoded "reserved" value adds ten bytes to the element metadata.
    const COUNT: usize = 140;
    const LIMIT: u64 = COUNT as u64 * (62 + 10);

    let backend = backend();
    backend
        .create_collection(
            "test-list",
            CollectionInfo {
                max_value_bytes: 10,
                max_state_bytes: LIMIT,
                forbidden_keys: vec!["reserved".into()],
                ..Default::default()
            },
        )
        .unwrap();
    let owner = client(&backend, "owner");
    let list = owner.create_datatype("items").build_list().unwrap();
    list.insert_many(0, &["reserved"; COUNT]).unwrap();
    assert_eq!(list.get_state_bytes(), LIMIT);
    list.sync().unwrap();
    for result in [
        list.insert_many(0, &["ok", "123456789"]),
        list.update_many(0, &["ok", "123456789"]).map(drop),
    ] {
        assert!(
            matches!(result,Err(DatatypeError::CollectionPolicyViolation(detail)) if detail.contains("max_value_bytes"))
        );
    }
    let result = list.transaction("overflow", |tx| {
        tx.delete(0)?;
        tx.insert(1, 1)?;
        Ok(())
    });
    assert!(
        matches!(result,Err(DatatypeError::CollectionPolicyViolation(detail)) if detail.contains("max_state_bytes"))
    );
    assert_eq!(list.get_state_bytes(), LIMIT);
    assert_eq!(
        list.get_many(0, COUNT)
            .unwrap()
            .iter()
            .map(|v| v.deserialize::<String>().unwrap())
            .collect::<Vec<_>>(),
        ["reserved"; COUNT]
    );
    assert_eq!(list.get_client_version(), list.get_synced_client_version());
}
