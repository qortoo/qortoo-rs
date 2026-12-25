use std::{
    fmt::{Debug, Display, Formatter},
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use once_cell::sync::OnceCell;
use parking_lot::RwLock;
use tokio::runtime::Handle;

use crate::{
    CollectionInfo, SnapshotLimits,
    clients::datatype_manager::DatatypeManager,
    connectivity::Connectivity,
    types::{common::ArcStr, uid::Cuid},
    utils::runtime::{get_or_init_runtime_handle, reserve_to_shutdown_runtime},
};

pub struct ClientCommon {
    pub collection: ArcStr,
    pub cuid: Cuid,
    pub alias: ArcStr,
    pub handle: Handle,
    pub connectivity: Arc<dyn Connectivity>,
    pub(super) collection_info: OnceCell<Arc<CollectionInfo>>,
    pub snapshot_decode_limits: SnapshotLimits,
    datatype_manager: RwLock<Weak<RwLock<DatatypeManager>>>,
    last_sub_gen: AtomicU64,
}

impl ClientCommon {
    pub fn new_arc(
        collection: ArcStr,
        alias: ArcStr,
        connectivity: Arc<dyn Connectivity>,
        snapshot_decode_limits: SnapshotLimits,
    ) -> Arc<Self> {
        let cuid = Cuid::new();
        let thread_name = format!("{collection}/{alias}/{cuid}");
        Arc::new(Self {
            handle: get_or_init_runtime_handle(thread_name.as_str()),
            collection,
            alias,
            cuid,
            connectivity,
            collection_info: OnceCell::new(),
            snapshot_decode_limits,
            datatype_manager: RwLock::new(Weak::new()),
            last_sub_gen: AtomicU64::new(0),
        })
    }

    #[allow(deprecated, reason = "AtomicU64::try_update is unstable on Rust 1.92")]
    pub(crate) fn next_sub_gen(&self) -> u64 {
        self.last_sub_gen
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .expect("subscription generation exhausted")
            + 1
    }

    pub(crate) fn get_collection_info(&self) -> Option<&CollectionInfo> {
        self.collection_info.get().map(Arc::as_ref)
    }

    pub(crate) fn set_datatype_manager(&self, manager: Weak<RwLock<DatatypeManager>>) {
        *self.datatype_manager.write() = manager;
    }

    pub(crate) fn detach_datatype_if_same_instance(&self, key: &str, instance_addr: usize) {
        if let Some(manager) = self.datatype_manager.read().upgrade() {
            manager.write().remove_if_same_instance(key, instance_addr);
        }
    }

    #[cfg(test)]
    pub fn new_for_test(mut paths: std::collections::VecDeque<String>) -> Arc<Self> {
        use crate::connectivity::null_connectivity::NullConnectivity;

        paths.pop_back();
        let alias = paths.pop_back().unwrap_or("collection".into()).into();
        let collection = paths.pop_back().unwrap_or("client".into()).into();
        Self::new_arc(
            collection,
            alias,
            Arc::new(NullConnectivity::new()),
            Default::default(),
        )
    }
}

impl Display for ClientCommon {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.collection, self.alias)
    }
}

impl Debug for ClientCommon {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("collection", &self.collection)
            .field("cuid", &self.cuid.to_string())
            .field("alias", &self.alias)
            .finish()
    }
}

impl Drop for ClientCommon {
    fn drop(&mut self) {
        let thread_name = format!("{}/{}/{}", self.collection, self.alias, self.cuid);
        reserve_to_shutdown_runtime(thread_name.as_str());
    }
}

#[cfg(test)]
macro_rules! new_client_common {
    () => {{
        let paths = crate::utils::test_utils::caller_path!();
        crate::clients::common::ClientCommon::new_for_test(paths)
    }};
}
#[cfg(test)]
pub(crate) use new_client_common;
