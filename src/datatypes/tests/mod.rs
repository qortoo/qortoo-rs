use std::sync::Arc;

use super::common::Attribute;
use crate::{
    DataType,
    clients::common::ClientCommon,
    utils::test_utils::{get_test_collection_name, get_test_func_name, local_connectivity},
};

// Keep initial states and pending writes observable until the test explicitly syncs.
pub(super) fn manual_client_common() -> Arc<ClientCommon> {
    let connectivity = local_connectivity();
    connectivity.set_realtime(false);
    let common = ClientCommon::new_arc(
        get_test_collection_name!().into(),
        get_test_func_name!().into(),
        connectivity,
        Default::default(),
    );
    common
        .connectivity
        .open_client(&common.collection, &common.cuid)
        .unwrap();
    common
}

pub(super) fn manual_attribute(datatype: DataType) -> Arc<Attribute> {
    Arc::new(Attribute::new(
        get_test_func_name!().into(),
        datatype,
        manual_client_common(),
        Default::default(),
        false,
    ))
}
