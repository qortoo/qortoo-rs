use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    fmt::{Debug, Formatter},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crossbeam_channel::Sender;
use parking_lot::RwLock;

use crate::{
    ClientError, CollectionInfo, DataType, DatatypeState, SnapshotWriteOptions,
    connectivity::{
        Connectivity,
        local_collection_config::{LocalCollectionConfig, LocalCollectionOptions},
        local_datatype_server::{ClientRegistration, LocalDatatypeServer},
    },
    datatypes::{common::Attribute, event_loop::Event, wired::WiredDatatype},
    errors::{connectivity::ConnectivityError, messages::sync as msg, push_pull::PushPullError},
    types::{
        common::ResourceID,
        push_pull_pack::PushPullPack,
        uid::{Cuid, Duid},
    },
    utils::name_validator::is_valid_collection_name,
};

struct LocalCollection {
    config: Arc<LocalCollectionConfig>,
    clients: HashSet<Cuid>,
}

impl LocalCollection {
    fn new(config: LocalCollectionConfig) -> Self {
        Self {
            config: Arc::new(config),
            clients: HashSet::new(),
        }
    }
}

#[derive(Default)]
struct LocalDatatypeServers {
    active: HashMap<ResourceID, Arc<RwLock<LocalDatatypeServer>>>,
    retired_sub_gens: HashMap<ResourceID, HashMap<Cuid, u64>>,
    // A registration retired by deletion can carry a provisional DUID. Only the
    // actual deleted resource has a receipt that can acknowledge a retry.
    deleted: HashMap<ResourceID, HashMap<Duid, Option<DestroyReceipt>>>,
}

struct DestroyReceipt {
    r#type: DataType,
    cuid: Cuid,
    sub_gen: u64,
}

impl LocalDatatypeServers {
    fn check_deleted_duid(&self, resource_id: &str, duid: &Duid) -> Result<(), ConnectivityError> {
        if self
            .deleted
            .get(resource_id)
            .is_some_and(|deleted| deleted.contains_key(duid))
        {
            return Err(ConnectivityError::ResourceDeleted);
        }
        Ok(())
    }

    fn get_or_create_server(
        &mut self,
        resource_id: ResourceID,
        attr: &Attribute,
        config: Arc<LocalCollectionConfig>,
    ) -> &RwLock<LocalDatatypeServer> {
        self.active.entry(resource_id.clone()).or_insert_with(|| {
            let max_sub_gens = self
                .retired_sub_gens
                .remove(&resource_id)
                .unwrap_or_default();
            Arc::new(RwLock::new(LocalDatatypeServer::new(
                attr,
                max_sub_gens,
                config,
            )))
        })
    }

    fn response_if_duid_deleted(
        &self,
        resource_id: &str,
        pushed: &PushPullPack,
    ) -> Option<PushPullPack> {
        let receipt = self.deleted.get(resource_id)?.get(&pushed.duid)?;
        let mut pulled = pushed.get_pulled_stub();
        pulled.state = DatatypeState::Disabled;
        let is_retry = pushed.state == DatatypeState::Destroying
            && !pushed.is_readonly
            && pushed.error.is_none()
            && !pushed.has_sync_data()
            && receipt.as_ref().is_some_and(|receipt| {
                receipt.r#type == pushed.r#type
                    && receipt.cuid == pushed.cuid
                    && receipt.sub_gen == pushed.sub_gen
            });
        if !is_retry {
            pulled.error = Some(PushPullError::ResourceDeleted);
        }
        Some(pulled)
    }

    fn response_for_missing_server(
        &self,
        resource_id: &str,
        pushed: &PushPullPack,
    ) -> PushPullPack {
        let retired = self
            .retired_sub_gens
            .get(resource_id)
            .and_then(|generations| generations.get(&pushed.cuid))
            .is_some_and(|generation| pushed.sub_gen <= *generation);

        let mut pulled = pushed.get_pulled_stub();
        pulled.error = match (retired, pushed.state) {
            (true, DatatypeState::Unsubscribing) => None,
            (true, _) => Some(PushPullError::MissingSubscription(
                msg::RETIRED_SUBSCRIPTION.into(),
            )),
            (false, _) => Some(PushPullError::ResourceNotFound(resource_id.to_owned())),
        };
        pulled.state = DatatypeState::Disabled;
        pulled
    }

    fn remove_empty_server(
        &mut self,
        resource_id: &str,
        expected_server: &Arc<RwLock<LocalDatatypeServer>>,
    ) {
        // The registry may have changed while switching from its read lock to its write lock.
        if !self
            .active
            .get(resource_id)
            .is_some_and(|server| Arc::ptr_eq(server, expected_server))
        {
            return;
        }

        let mut server = expected_server.write();
        if server.is_empty() {
            drop(self.retire_server(resource_id, &mut server));
        }
    }

    // The caller holds the write lock on the active server for this resource.
    fn retire_server(
        &mut self,
        resource_id: &str,
        server: &mut LocalDatatypeServer,
    ) -> Option<Arc<RwLock<LocalDatatypeServer>>> {
        let max_sub_gens = std::mem::take(&mut server.max_sub_gens);
        self.retired_sub_gens
            .insert(resource_id.to_owned(), max_sub_gens);
        self.active.remove(resource_id)
    }
}

/// An in-memory connectivity backend for local testing and development.
///
/// `LocalConnectivity` simulates a synchronization server entirely in-process,
/// allowing multiple clients to share and synchronize datatypes without any
/// network communication. This is useful for:
///
/// - **Unit testing**: Test CRDT synchronization behavior without external dependencies
/// - **Development**: Prototype applications before connecting to a real backend
/// - **Demonstrations**: Show synchronization concepts in a controlled environment
///
/// # Realtime Mode
///
/// By default, `LocalConnectivity` operates in realtime mode, where changes
/// are automatically synchronized. Use [`set_realtime(false)`](Self::set_realtime)
/// to switch to manual mode, requiring explicit [`sync()`](crate::Datatype::sync) calls.
///
/// The backend retains opened client identities per collection and maximum
/// subscription generations per resource for its lifetime.
///
/// # Examples
///
/// ```
/// # #[cfg(all(feature = "snapshot-bitcode", feature = "snapshot-zstd"))]
/// # {
/// use std::sync::Arc;
/// use qortoo::{Client, Datatype, DatatypeState, LocalConnectivity};
///
/// // Create a shared local connectivity backend
/// let connectivity = LocalConnectivity::new_arc();
/// connectivity.set_realtime(false); // Manual sync mode
///
/// // Create two clients sharing the same backend
/// let client1 = Client::builder("my-collection", "client-1")
///     .with_connectivity(connectivity.clone())
///     .build_and_open()
///     .unwrap();
///
/// let client2 = Client::builder("my-collection", "client-2")
///     .with_connectivity(connectivity)
///     .build_and_open()
///     .unwrap();
///
/// // Create a counter in client1
/// let counter1 = client1.create_datatype("shared-counter").build_counter().unwrap();
/// counter1.increase().unwrap();
/// counter1.sync().unwrap();
///
/// // Subscribe to the same counter in client2
/// let counter2 = client2.subscribe_datatype("shared-counter").build_counter().unwrap();
/// counter2.sync().unwrap();
///
/// // Both clients see the same value
/// assert_eq!(counter2.get_value(), 1);
/// # }
/// ```
#[allow(dead_code)]
pub struct LocalConnectivity {
    collections: RwLock<HashMap<String, LocalCollection>>,
    datatype_servers: RwLock<LocalDatatypeServers>,
    is_realtime: AtomicBool,
    default_snapshot_write_options: SnapshotWriteOptions,
}

impl LocalConnectivity {
    /// Creates a new `LocalConnectivity` instance wrapped in an `Arc`.
    ///
    /// The returned instance starts in realtime mode, meaning changes
    /// are automatically synchronized across clients.
    ///
    /// # Examples
    ///
    /// ```
    /// # #[cfg(all(feature = "snapshot-bitcode", feature = "snapshot-zstd"))]
    /// # {
    /// use qortoo::LocalConnectivity;
    ///
    /// let connectivity = LocalConnectivity::new_arc();
    /// # }
    /// ```
    #[cfg(all(feature = "snapshot-bitcode", feature = "snapshot-zstd"))]
    pub fn new_arc() -> Arc<Self> {
        Self::new_arc_with_snapshot_options(Default::default())
    }

    /// Creates a backend with explicit default snapshot writer options for its collections.
    /// Only capabilities enabled by Cargo features can be selected.
    pub fn new_arc_with_snapshot_options(options: SnapshotWriteOptions) -> Arc<Self> {
        Arc::new(Self {
            collections: RwLock::default(),
            datatype_servers: RwLock::default(),
            is_realtime: AtomicBool::new(true),
            default_snapshot_write_options: options,
        })
    }

    /// Creates a collection using the backend's default snapshot writer and server policy checks.
    ///
    /// Call this before opening the first client for the collection.
    ///
    /// # Errors
    ///
    /// Returns an error if the name or limits are invalid, or if the collection already exists.
    pub fn create_collection(&self, name: &str, info: CollectionInfo) -> Result<(), ClientError> {
        self.create_collection_with_options(
            name,
            info,
            LocalCollectionOptions::new(self.default_snapshot_write_options),
        )
    }

    /// Creates a collection with shared information and server-only options.
    ///
    /// Call this before opening the first client for the collection. Both settings
    /// are fixed at creation. The validation options apply only to the local backend.
    ///
    /// # Errors
    ///
    /// Returns an error if the name or limits are invalid, or if the collection already exists.
    pub fn create_collection_with_options(
        &self,
        name: &str,
        info: CollectionInfo,
        options: LocalCollectionOptions,
    ) -> Result<(), ClientError> {
        if !is_valid_collection_name(name) {
            return Err(ClientError::invalid_collection_name(name));
        }
        info.validate_limits()?;

        match self.collections.write().entry(name.to_owned()) {
            Entry::Vacant(entry) => {
                entry.insert(LocalCollection::new(LocalCollectionConfig::new(
                    info, options,
                )));
                Ok(())
            }
            Entry::Occupied(_) => Err(ClientError::CollectionAlreadyExists(name.to_owned())),
        }
    }

    fn destroy_datatype(
        &self,
        resource_id: &str,
        pushed: &PushPullPack,
    ) -> Result<PushPullPack, ConnectivityError> {
        let (pulled, retired, removed) = {
            // All requests and registrations hold the registry lock while reaching their server.
            let mut datatypes = self.datatype_servers.write();
            if let Some(pulled) = datatypes.response_if_duid_deleted(resource_id, pushed) {
                return Ok(pulled);
            }
            let Some(server) = datatypes.active.get(resource_id).cloned() else {
                return Ok(pushed
                    .get_pulled_stub()
                    .with_error(PushPullError::ResourceNotFound(resource_id.to_owned())));
            };
            let mut server = server.write();
            let pulled = server.process(pushed, self.is_realtime())?;
            if pulled.error.is_some() {
                return Ok(pulled);
            }

            let retired = server.retire_registrations();
            let deleted = datatypes.deleted.entry(resource_id.to_owned()).or_default();
            for duid in retired.duids() {
                deleted.entry(duid.clone()).or_insert(None);
            }
            deleted.insert(
                pushed.duid.clone(),
                Some(DestroyReceipt {
                    r#type: pushed.r#type,
                    cuid: pushed.cuid.clone(),
                    sub_gen: pushed.sub_gen,
                }),
            );
            let removed = datatypes.retire_server(resource_id, &mut server);

            (pulled, retired, removed)
        };
        drop(removed);
        retired.notify_deleted_except(&pushed.cuid);
        Ok(pulled)
    }

    /// Returns the local datatype server for a given resource ID, if it exists.
    pub(crate) fn get_local_datatype_server(
        &self,
        resource_id: &str,
    ) -> Option<Arc<RwLock<LocalDatatypeServer>>> {
        let datatypes = self.datatype_servers.read();
        datatypes.active.get(resource_id).cloned()
    }

    /// Sets whether this connectivity operates in realtime mode.
    ///
    /// - **Realtime mode (`true`)**: Changes are automatically synchronized
    ///   via the event loop. This is the default behavior.
    /// - **Manual mode (`false`)**: Changes require explicit [`sync()`](crate::Datatype::sync)
    ///   calls to synchronize. Useful for testing synchronization behavior.
    ///
    /// # Arguments
    ///
    /// * `tf` - `true` for realtime mode, `false` for manual mode
    ///
    /// # Examples
    ///
    /// ```
    /// # #[cfg(all(feature = "snapshot-bitcode", feature = "snapshot-zstd"))]
    /// # {
    /// use qortoo::LocalConnectivity;
    ///
    /// let connectivity = LocalConnectivity::new_arc();
    /// connectivity.set_realtime(false); // Switch to manual sync mode
    /// # }
    /// ```
    pub fn set_realtime(&self, tf: bool) {
        self.is_realtime.store(tf, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn get_wired_interceptor(
        &self,
        resource_id: &ResourceID,
        cuid: &crate::types::uid::Cuid,
    ) -> Option<Arc<crate::datatypes::wired_interceptor::WiredInterceptor>> {
        let server = self.get_local_datatype_server(resource_id)?;
        let wired_datatype = server.read().get_wired_datatype(cuid)?;
        Some(wired_datatype.get_wired_interceptor())
    }

    #[cfg(test)]
    pub fn remove_client_subscription(
        &self,
        resource_id: &ResourceID,
        cuid: &crate::types::uid::Cuid,
    ) {
        if let Some(server) = self.get_local_datatype_server(resource_id) {
            server.write().remove_client_subscription(cuid);
        }
    }
}

impl Debug for LocalConnectivity {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalConnectivity")
            // .field("datatype_servers", &self.datatype_servers)
            .finish()
    }
}

impl Connectivity for LocalConnectivity {
    fn open_client(
        &self,
        collection: &str,
        cuid: &Cuid,
    ) -> Result<Arc<CollectionInfo>, ConnectivityError> {
        let mut collections = self.collections.write();
        let collection = collections.entry(collection.to_owned()).or_insert_with(|| {
            LocalCollection::new(LocalCollectionConfig::new(
                CollectionInfo::default(),
                LocalCollectionOptions::new(self.default_snapshot_write_options),
            ))
        });
        collection.clients.insert(cuid.clone());
        Ok(collection.config.info.clone())
    }

    fn register(
        &self,
        wired: Arc<WiredDatatype>,
        sender: Sender<Event>,
    ) -> Result<(), ConnectivityError> {
        let attr = &wired.core.attr;
        let resource_id = attr.resource_id();
        let cuid = wired.cuid();
        let config = self
            .collections
            .read()
            .get(attr.client_common.collection.as_ref())
            .filter(|collection| collection.clients.contains(&cuid))
            .ok_or(ConnectivityError::ClientNotOpen)?
            .config
            .clone();

        let registration = ClientRegistration::new(&wired, sender);
        let mut datatypes = self.datatype_servers.write();
        datatypes.check_deleted_duid(&resource_id, &registration.duid)?;

        let server = datatypes.get_or_create_server(resource_id, attr, config);
        server.write().register_client(cuid, registration);
        Ok(())
    }

    #[tracing::instrument(name = "LocalConnectivity::push_pull", skip_all, fields(
        collection=%pushed.collection,
        cuid=%pushed.cuid,
        duid=%pushed.duid,
        key=%pushed.key,
    ))]
    fn push_pull(&self, pushed: &PushPullPack) -> Result<PushPullPack, ConnectivityError> {
        let resource_id = pushed.resource_id();

        if pushed.state == DatatypeState::Destroying {
            return self.destroy_datatype(&resource_id, pushed);
        }

        // Keep registration and removal from replacing the resource during processing.
        let datatypes = self.datatype_servers.read();
        if let Some(pulled) = datatypes.response_if_duid_deleted(&resource_id, pushed) {
            return Ok(pulled);
        }
        let Some(active_server) = datatypes.active.get(&resource_id).cloned() else {
            return Ok(datatypes.response_for_missing_server(&resource_id, pushed));
        };

        let (pulled, should_remove_server) = {
            let mut server = active_server.write();
            if datatypes.deleted.contains_key(&resource_id)
                && server.is_unregistered_creation(pushed)
            {
                return Ok(pushed
                    .get_pulled_stub()
                    .with_error(PushPullError::ResourceDeleted));
            }
            let pulled = server.process(pushed, self.is_realtime())?;
            (
                pulled,
                pushed.state == DatatypeState::Unsubscribing && server.is_empty(),
            )
        };

        drop(datatypes);
        if should_remove_server {
            self.datatype_servers
                .write()
                .remove_empty_server(&resource_id, &active_server);
        }

        Ok(pulled)
    }

    fn is_realtime(&self) -> bool {
        self.is_realtime.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests;
