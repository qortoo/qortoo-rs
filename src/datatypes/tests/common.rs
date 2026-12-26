use tracing::info;

use crate::{DataType, types::uid::Duid, utils::test_utils::caller_path};

#[test]
fn can_new_attribute_for_test() {
    let attr = new_attribute!(DataType::Counter);
    info!("{:?}", attr);
    let mut caller_path = caller_path!();
    assert_eq!(attr.r#type, DataType::Counter);
    assert_eq!(attr.key.as_ref(), caller_path.pop_back().unwrap());
    assert_ne!(
        attr.client_common.alias.to_string(),
        caller_path.pop_back().unwrap()
    );
    assert_eq!(
        attr.client_common.collection.to_string(),
        caller_path.pop_back().unwrap()
    );
    assert_eq!(
        format!("{}/{}", attr.client_common.collection, attr.key),
        attr.resource_id()
    );
}

#[test]
fn can_use_get_and_set_duid() {
    let attr = new_attribute!(DataType::Counter);
    let new_duid = Duid::new();
    attr.set_duid(new_duid.clone());
    let got_duid = attr.get_duid();
    assert_eq!(new_duid, got_duid);
    assert_eq!(new_duid.as_ptr(), got_duid.as_ptr());
    info!("{}: {}", new_duid, new_duid.as_ptr() as u64);
    info!("{}: {}", got_duid, got_duid.as_ptr() as u64);
}

#[test]
fn can_debug_return_type() {
    assert_eq!(format!("{:?}", super::ReturnType::None), "None");
    assert_eq!(
        format!("{:?}", super::ReturnType::Counter(42)),
        "Counter(42)"
    );
    let value = crate::QValue::try_from(br#""do-not-log""#.as_slice()).unwrap();
    let debug = format!("{:?}", super::ReturnType::Variable(value.clone()));
    assert_eq!(debug, "Variable { value_size: 12 }");
    assert!(!debug.contains("do-not-log"));
    let debug_map = format!("{:?}", super::ReturnType::Map(Some(value)));
    assert_eq!(debug_map, "Map { value_size: Some(12) }");
    assert!(!debug_map.contains("do-not-log"));
    assert_eq!(
        format!("{:?}", super::ReturnType::Map(None)),
        "Map { value_size: None }"
    );
}
