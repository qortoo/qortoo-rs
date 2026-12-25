use std::sync::{Arc, mpsc};

use qortoo::{
    Client, CollectionInfo, Datatype, DatatypeError, DatatypeHandler, DatatypeSet, DatatypeState,
    LocalConnectivity, Map, QJson, SnapshotCodecKind, SnapshotCompression, SnapshotWriteOptions,
};
use serde_json::{Value, json};

fn manual_connectivity() -> Arc<LocalConnectivity> {
    #[cfg(feature = "snapshot-bitcode")]
    let codec = SnapshotCodecKind::Bitcode;
    #[cfg(not(feature = "snapshot-bitcode"))]
    let codec = SnapshotCodecKind::Postcard;
    let connectivity = LocalConnectivity::new_arc_with_snapshot_options(SnapshotWriteOptions {
        codec,
        compression: SnapshotCompression::None,
    });
    connectivity.set_realtime(false);
    connectivity
}

#[test]
fn can_use_map_crud_and_distinguish_null_from_absence() {
    let client = Client::builder("test-map", "crud")
        .build_and_open()
        .unwrap();
    let map = client.create_datatype("settings").build_map().unwrap();
    assert!(map.is_empty());
    assert_eq!(map.get(""), None);

    let raw = b" { \"number\": 9007199254740993 } ";
    assert_eq!(map.put("other", QJson(raw)).unwrap(), None);
    assert_eq!(map.get("other").as_deref(), Some(raw.as_slice()));
    assert_eq!(map.put("", &Value::Null).unwrap(), None);
    assert_eq!(
        map.get("")
            .map(|v| v.deserialize::<Option<String>>().unwrap()),
        Some(None)
    );
    assert!(map.contains_key(""));
    assert_eq!(map.len(), 2);
    assert_eq!(
        map.to_json().unwrap(),
        json!({"": null, "other": {"number": 9007199254740993_u64}})
    );
    assert_eq!(
        map.put("", "dark").unwrap().unwrap().to_value().unwrap(),
        Value::Null
    );
    assert_eq!(
        map.remove("").unwrap().unwrap().to_value().unwrap(),
        json!("dark")
    );
    assert_eq!(map.remove("").unwrap(), None);
    assert_eq!(
        map.remove("other").unwrap().as_deref(),
        Some(raw.as_slice())
    );
    assert!(!map.contains_key(""));
    assert!(map.is_empty());
}

#[test]
fn can_commit_or_rollback_map_writes_after_explicit_conversion_fails() {
    let client = Client::builder("test-map", "conversion")
        .build_and_open()
        .unwrap();
    let map = client.create_datatype("settings").build_map().unwrap();
    map.put("wide", QJson(b"1e400")).unwrap();
    assert!(matches!(
        map.to_json(),
        Err(DatatypeError::ValueConversion(_))
    ));

    map.transaction("commit valid writes", |map| {
        map.put("keep", true)?;
        let version = map.get_client_version();
        let previous = map.put("wide", 0)?.unwrap();
        assert_eq!(previous.as_str(), "1e400");
        assert!(matches!(
            previous.to_value(),
            Err(DatatypeError::ValueConversion(_))
        ));
        assert!(matches!(
            map.put("bad", QJson(b"\"\xff\"")),
            Err(DatatypeError::ValueConversion(_))
        ));
        assert_eq!(map.get_client_version(), version);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        map.get("keep").map(|v| v.deserialize::<bool>().unwrap()),
        Some(true)
    );
    assert_eq!(
        map.get("wide").map(|v| v.deserialize::<u32>().unwrap()),
        Some(0)
    );
    map.put("wide", QJson(b"1e400")).unwrap();
    assert!(!map.contains_key("bad"));
    assert_eq!(
        map.remove("wide").unwrap().as_deref(),
        Some(b"1e400".as_slice())
    );

    let result = map.transaction("rollback writes", |map| {
        map.remove("keep")?;
        map.put("new", 42)?;
        map.put("wide", QJson(b"1e400"))?;
        map.remove("wide")?.unwrap().to_value()?;
        Ok(())
    });
    assert!(matches!(result, Err(DatatypeError::TransactionFailed(_))));
    assert_eq!(map.to_json().unwrap(), json!({"keep": true}));
}

#[test]
fn can_read_map_logical_state_size_with_pending_writes_and_tombstones() {
    let client = Client::builder("test-map", "state-size")
        .with_connectivity(manual_connectivity())
        .build_and_open()
        .unwrap();
    let map = client.create_datatype("settings").build_map().unwrap();
    assert_eq!(map.get_state_bytes(), 0);

    map.put("한", QJson(b" null ")).unwrap();
    assert_eq!(map.get_state_bytes(), 51);
    assert_eq!(map.get_synced_client_version(), 0);

    let result = map.transaction("rollback size changes", |map| {
        map.remove("한")?;
        map.put("z", QJson(b"true"))?;
        assert_eq!(map.get_state_bytes(), 92);
        map.put("invalid", QJson(b"null true"))?;
        Ok(())
    });
    assert!(matches!(result, Err(DatatypeError::TransactionFailed(_))));
    assert_eq!(map.get_state_bytes(), 51);
    map.remove("한").unwrap();
    assert!(map.is_empty());
    assert_eq!(map.get_state_bytes(), 45);
    assert_eq!(
        client.get_datatype("settings").unwrap().get_state_bytes(),
        45
    );
}

#[test]
fn can_sync_map_through_all_builders_and_resolve_its_handler() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Map>();

    let connectivity = manual_connectivity();
    let client = |alias| {
        Client::builder("test-map", alias)
            .with_connectivity(connectivity.clone())
            .build_and_open()
            .unwrap()
    };

    let (send, receive) = mpsc::channel();
    let handler = DatatypeHandler::new().set_on_state_change(move |datatype, _, state| {
        if state == DatatypeState::Subscribed {
            send.send(matches!(datatype, DatatypeSet::Map(_))).unwrap();
        }
    });
    let creator = client("creator");
    let map = creator
        .create_datatype("settings")
        .with_handler(0, handler)
        .build_map()
        .unwrap();
    map.put("color", "blue").unwrap();
    map.sync().unwrap();
    assert!(
        receive
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
    );

    let subscriber = client("subscriber");
    let subscribed = subscriber
        .subscribe_datatype("settings")
        .build_map()
        .unwrap();
    subscribed.sync().unwrap();
    assert_eq!(
        subscribed
            .get("color")
            .map(|v| v.deserialize::<String>().unwrap())
            .as_deref(),
        Some("blue")
    );
    subscribed.remove("color").unwrap();
    subscribed.put("count", 42).unwrap();
    subscribed.sync().unwrap();

    let observer = client("observer");
    let observed = observer
        .subscribe_or_create_datatype("settings")
        .build_map()
        .unwrap();
    observed.sync().unwrap();
    map.sync().unwrap();
    assert_eq!(observed.to_json().unwrap(), json!({"count": 42}));
    assert_eq!(observed.to_json().unwrap(), map.to_json().unwrap());
}

#[test]
fn can_enforce_collection_map_key_and_value_limits() {
    let backend = manual_connectivity();
    backend
        .create_collection(
            "test-map",
            CollectionInfo {
                max_key_bytes: 10,
                max_value_bytes: 10,
                forbidden_keys: vec!["reserved".into()],
                ..Default::default()
            },
        )
        .unwrap();
    let client = Client::builder("test-map", "policy")
        .with_connectivity(backend)
        .build_and_open()
        .unwrap();
    let map = client.create_datatype("settings").build_map().unwrap();
    let key = "한한한a";
    let raw = b"   null   ";
    map.put(key, QJson(raw)).unwrap();
    map.put("reserved-a", 1).unwrap();
    let version = map.get_client_version();

    for result in [
        map.put("한한한ab", QJson(raw)),
        map.put(key, QJson(b"    null   ")),
        map.put("reserved", QJson(raw)),
    ] {
        assert!(matches!(
            result,
            Err(DatatypeError::CollectionPolicyViolation(_))
        ));
    }
    assert_eq!(map.get_client_version(), version);
    assert_eq!(map.get(key).as_deref(), Some(raw.as_slice()));
    assert_eq!(map.remove(key).unwrap().as_deref(), Some(raw.as_slice()));
    map.sync().unwrap();
}

#[test]
fn can_enforce_collection_state_limit_for_map_and_variable() {
    let backend = manual_connectivity();
    backend
        .create_collection(
            "test-map",
            CollectionInfo {
                max_state_bytes: 10_000,
                ..Default::default()
            },
        )
        .unwrap();
    let client = Client::builder("test-map", "policy")
        .with_connectivity(backend)
        .build_and_open()
        .unwrap();
    let map = client.create_datatype("settings").build_map().unwrap();
    let fits = "x".repeat(9_955);
    let replacement = fits.clone();
    map.transaction("replace a temporary large value", move |map| {
        map.put("a", "y".repeat(9_956))?;
        map.put("a", &replacement)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(map.get_state_bytes(), 10_000);
    map.sync().unwrap();
    let version = map.get_client_version();

    let replacement = fits.clone();
    let result = map.transaction("reject final size", move |map| {
        map.remove("a")?;
        map.put("b", &replacement)?;
        Ok(())
    });
    assert!(matches!(
        result,
        Err(DatatypeError::CollectionPolicyViolation(_))
    ));
    assert_eq!(map.get_state_bytes(), 10_000);
    assert_eq!(
        map.get("a").map(|v| v.deserialize::<String>().unwrap()),
        Some(fits)
    );
    assert!(!map.contains_key("b"));
    assert_eq!(map.get_client_version(), version);
    map.sync().unwrap();
    assert_eq!(map.get_synced_client_version(), version);

    let variable = client.create_datatype("payload").build_variable().unwrap();
    let fits = "x".repeat(9_998);
    variable.set(&fits).unwrap();
    assert_eq!(variable.get_state_bytes(), 10_000);
    let version = variable.get_client_version();
    assert!(matches!(
        variable.set("y".repeat(9_999)),
        Err(DatatypeError::CollectionPolicyViolation(_))
    ));
    assert_eq!(variable.get().deserialize::<String>().unwrap(), fits);
    assert_eq!(variable.get_client_version(), version);
    variable.sync().unwrap();
}

#[rstest::rstest]
#[case(false)]
#[case(true)]
fn can_keep_pending_writes_when_collection_state_limit_rejects_the_merge(
    #[case] unsubscribe: bool,
) {
    let backend = manual_connectivity();
    backend
        .create_collection(
            "test-map",
            CollectionInfo {
                max_state_bytes: 10_000,
                ..Default::default()
            },
        )
        .unwrap();
    let client = |alias| {
        Client::builder("test-map", alias)
            .with_connectivity(backend.clone())
            .build_and_open()
            .unwrap()
    };
    let creator = client("creator");
    let subscriber = client("subscriber");
    let first = creator.create_datatype("settings").build_map().unwrap();
    first.sync().unwrap();
    let second = subscriber
        .subscribe_datatype("settings")
        .build_map()
        .unwrap();
    second.sync().unwrap();

    let payload = "x".repeat(6_000);
    first.put("a", &payload).unwrap();
    second.put("earlier", true).unwrap();
    second.put("b", &payload).unwrap();
    first.sync().unwrap();
    let pending_state = if unsubscribe {
        second.unsubscribe().unwrap();
        DatatypeState::Unsubscribing
    } else {
        DatatypeState::Subscribed
    };
    let client_version = second.get_client_version();
    let synced_version = second.get_synced_client_version();
    for _ in 0..2 {
        assert!(matches!(
            second.sync(),
            Err(DatatypeError::CollectionPolicyViolation(_))
        ));
        assert_eq!(second.get_state(), pending_state);
        assert_eq!(second.get_client_version(), client_version);
        assert_eq!(second.get_synced_client_version(), synced_version);
        assert_eq!(
            second
                .get("b")
                .map(|v| v.deserialize::<String>().unwrap())
                .as_deref(),
            Some(payload.as_str())
        );
        assert!(!second.contains_key("a"));
    }

    first.sync().unwrap();
    assert!(!first.contains_key("earlier"));
    assert!(!first.contains_key("b"));
    first.remove("a").unwrap();
    first.sync().unwrap();
    second.sync().unwrap();
    assert_eq!(second.get_synced_client_version(), client_version);
    if unsubscribe {
        assert_eq!(second.get_state(), DatatypeState::Disabled);
    }
    first.sync().unwrap();
    assert!(!first.contains_key("a"));
    assert_eq!(
        first
            .get("earlier")
            .map(|v| v.deserialize::<bool>().unwrap()),
        Some(true)
    );
    assert_eq!(
        first.get("b").map(|v| v.deserialize::<String>().unwrap()),
        Some(payload)
    );
}

#[test]
fn can_keep_map_tombstones_after_syncing_without_gc_support() {
    let client = Client::builder("test-map", "null-connectivity")
        .build_and_open()
        .unwrap();
    let map = client.create_datatype("settings").build_map().unwrap();
    map.put("key", 1).unwrap();
    map.sync().unwrap();

    map.remove("key").unwrap();
    let tombstone_bytes = map.get_state_bytes();
    assert!(tombstone_bytes > 0);
    map.sync().unwrap();
    assert_eq!(map.get_synced_client_version(), map.get_client_version());
    assert_eq!(map.get_state_bytes(), tombstone_bytes);
    assert!(map.is_empty());
}
