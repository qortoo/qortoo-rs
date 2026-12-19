use std::{collections::BTreeMap, sync::Arc};

use parking_lot::RwLock;

use crate::{
    CollectionInfo, DataType, DatatypeBuilder, DatatypeError, DatatypeHandler, DatatypeState,
    IntoString, SnapshotLimits,
    clients::{common::ClientCommon, datatype_manager::DatatypeManager},
    connectivity::{Connectivity, null_connectivity::NullConnectivity},
    datatypes::{datatype_set::DatatypeSet, option::DatatypeOption},
    errors::{clients::ClientError, messages::client as msg},
    utils::name_validator::is_valid_collection_name,
};

/// A builder for constructing a [`Client`].
///
/// Use [`Client::builder`] to start, then call [`ClientBuilder::build`].
/// Open the returned client with [`Client::open`] before building datatypes.
/// Use [`ClientBuilder::build_and_open`] to perform both steps in one call.
///
/// # Examples
/// ```
/// use qortoo::Client;
/// let client = Client::builder("doc-example", "ClientBuilder-test").build().unwrap();
/// assert_eq!(client.get_collection(), "doc-example");
/// assert_eq!(client.get_alias(), "ClientBuilder-test");
/// ```
pub struct ClientBuilder {
    collection: String,
    alias: String,
    connectivity: Arc<dyn Connectivity>,
    snapshot_decode_limits: SnapshotLimits,
}

impl ClientBuilder {
    /// Builds a client for the configured collection without contacting the backend.
    ///
    /// # Errors
    /// Returns [`ClientError::InvalidCollectionName`] if the collection name is invalid.
    pub fn build(self) -> Result<Client, ClientError> {
        if !is_valid_collection_name(&self.collection) {
            return Err(ClientError::invalid_collection_name(&self.collection));
        }

        let common = ClientCommon::new_arc(
            self.collection.into(),
            self.alias.into(),
            self.connectivity,
            self.snapshot_decode_limits,
        );
        let datatype_manager = Arc::new(RwLock::new(DatatypeManager::new(common.clone())));
        common.set_datatype_manager(Arc::downgrade(&datatype_manager));
        Ok(Client {
            datatype_manager,
            common,
        })
    }

    /// Builds a client and opens it through the configured backend.
    ///
    /// To retry opening the same client identity after a failure, use
    /// [`Self::build`] and [`Client::open`] separately.
    ///
    /// # Errors
    ///
    /// Returns the error from [`Self::build`] or [`Client::open`].
    ///
    /// # Examples
    ///
    /// ```
    /// use qortoo::Client;
    ///
    /// let client = Client::builder("doc-example", "alias").build_and_open()?;
    /// assert!(client.is_open());
    /// let _counter = client.create_datatype("counter").build_counter()?;
    /// # Ok::<(), qortoo::ClientError>(())
    /// ```
    pub fn build_and_open(self) -> Result<Client, ClientError> {
        let client = self.build()?;
        client.open()?;
        Ok(client)
    }

    /// Sets inclusive snapshot frame and raw payload byte limits for this client.
    /// Decoding can use additional heap memory. Zero rejects positive sizes in that dimension.
    pub fn with_snapshot_decode_limits(mut self, limits: SnapshotLimits) -> Self {
        self.snapshot_decode_limits = limits;
        self
    }

    /// Sets a custom connectivity backend for synchronization.
    ///
    /// By default, [`Client`] uses [`NullConnectivity`](crate::connectivity::null_connectivity::NullConnectivity),
    /// which is a no-op implementation. Use this method to provide a real
    /// connectivity backend for distributed synchronization.
    ///
    /// # Arguments
    ///
    /// * `connectivity` - An `Arc`-wrapped implementation of the [`Connectivity`] trait
    ///
    /// # Examples
    ///
    /// ```
    /// # #[cfg(all(feature = "snapshot-bitcode", feature = "snapshot-zstd"))]
    /// # {
    /// use qortoo::{Client, LocalConnectivity};
    ///
    /// let connectivity = LocalConnectivity::new_arc();
    /// let client = Client::builder("collection", "alias")
    ///     .with_connectivity(connectivity)
    ///     .build_and_open()
    ///     .unwrap();
    /// # }
    /// ```
    pub fn with_connectivity(mut self, connectivity: Arc<dyn Connectivity>) -> Self {
        self.connectivity = connectivity;
        self
    }
}

/// Facade for creating and subscribing to Qortoo datatypes.
///
/// A `Client` is scoped by a logical `collection` and an `alias` that
/// are propagated into tracing metadata and used to associate created
/// datatypes with their owner.
///
/// Use [`Client::builder`] and `ClientBuilder::build_and_open` to get a client
/// ready to create or subscribe to datatypes.
pub struct Client {
    common: Arc<ClientCommon>,
    datatype_manager: Arc<RwLock<DatatypeManager>>,
}

impl Client {
    /// Returns a ClientBuilder to construct a new client with
    /// the given `collection` and `alias`.
    ///
    /// # Examples
    /// ```
    /// use qortoo::Client;
    /// let client = Client::builder("col", "alias").build().unwrap();
    /// assert_eq!(client.get_alias(), "alias");
    /// ```
    pub fn builder(collection: impl IntoString, alias: impl IntoString) -> ClientBuilder {
        ClientBuilder {
            collection: collection.into(),
            alias: alias.into(),
            connectivity: Arc::new(NullConnectivity::new()),
            snapshot_decode_limits: Default::default(),
        }
    }

    /// Registers this client's CUID for its collection through the configured backend.
    /// On success, the client stores the returned collection information.
    ///
    /// After a successful open, subsequent calls return success without contacting the backend.
    /// A failed call can be retried with the same client identity.
    ///
    /// # Errors
    /// Returns [`ClientError::FailedToOpenClient`] if the backend cannot open this client.
    pub fn open(&self) -> Result<(), ClientError> {
        self.common.collection_info.get_or_try_init(|| {
            self.common
                .connectivity
                .open_client(&self.common.collection, &self.common.cuid)
                .map_err(|error| ClientError::FailedToOpenClient(error.to_string()))
        })?;
        Ok(())
    }

    /// Returns whether this client has successfully completed [`Self::open`].
    pub fn is_open(&self) -> bool {
        self.get_collection_info().is_some()
    }

    pub(crate) fn do_subscribe_or_create_datatype(
        &self,
        key: String,
        r#type: DataType,
        state: DatatypeState,
        option: DatatypeOption,
        is_readonly: bool,
        handlers: BTreeMap<usize, DatatypeHandler>,
    ) -> Result<DatatypeSet, ClientError> {
        if !self.is_open() {
            return Err(ClientError::ClientNotOpen);
        }

        self.datatype_manager.write().subscribe_or_create_datatype(
            &key,
            r#type,
            state,
            option,
            is_readonly,
            handlers,
        )
    }

    /// Returns an existing datatype by `key`, if it has been created or
    /// subscribed via this client.
    pub fn get_datatype(&self, key: &str) -> Option<DatatypeSet> {
        self.datatype_manager.read().get_datatype(key)
    }

    /// Unsubscribes the datatype identified by `key` from this client.
    ///
    /// This is a key-based convenience API over [`Datatype::unsubscribe`](crate::Datatype::unsubscribe):
    /// it marks the datatype as `Unsubscribing` and returns the handle in that state.
    /// The client manager entry is removed only after the backend confirms `Disabled` via
    /// the auto-detach hook — not immediately — so a sync failure leaves the datatype
    /// reachable and retryable through the manager.
    ///
    /// The caller drives the datatype to `Disabled`:
    /// - with manual connectivity, call `sync()` on the returned handle,
    /// - with realtime connectivity, the event loop handles it automatically.
    pub fn unsubscribe_datatype(&self, key: &str) -> Result<DatatypeSet, DatatypeError> {
        let datatype = self
            .get_datatype(key)
            .ok_or_else(|| DatatypeError::Disallowed(msg::datatype_not_managed(key)))?;

        datatype.unsubscribe()?;
        Ok(datatype)
    }

    /// Schedules deletion of this client's subscribed datatype identified by `key`.
    ///
    /// Returns the existing handle. See [`Datatype::destroy`](crate::Datatype::destroy)
    /// for edit acknowledgement and retry behavior.
    pub fn destroy_datatype(&self, key: &str) -> Result<DatatypeSet, DatatypeError> {
        let datatype = self
            .get_datatype(key)
            .ok_or_else(|| DatatypeError::Disallowed(msg::datatype_not_managed(key)))?;
        datatype.destroy()?;
        Ok(datatype)
    }

    /// Returns the collection name this client is associated with.
    pub fn get_collection(&self) -> &str {
        &self.common.collection
    }

    /// Returns the collection information, or `None` until [`Self::open`] succeeds.
    pub(crate) fn get_collection_info(&self) -> Option<&CollectionInfo> {
        self.common.get_collection_info()
    }

    /// Returns the alias (application/client name) for this client.
    pub fn get_alias(&self) -> &str {
        &self.common.alias
    }

    /// Get `DatatypeBuilder` to subscribe a `Datatype` identified by `key`.
    ///
    /// The `Datatype` built by this builder will be marked
    /// with [`DatatypeState::Subscribing`].
    pub fn subscribe_datatype(&self, key: impl IntoString) -> DatatypeBuilder<'_> {
        DatatypeBuilder::new(self, key.into(), DatatypeState::Subscribing)
    }

    /// Get `DatatypeBuilder` to create a `Datatype` identified by `key`.
    ///
    /// The `Datatype` built by this builder will be marked
    /// with [`DatatypeState::Creating`].
    pub fn create_datatype(&self, key: impl IntoString) -> DatatypeBuilder<'_> {
        DatatypeBuilder::new(self, key.into(), DatatypeState::Creating)
    }

    /// Get `DatatypeBuilder` to subscribe or create a `Datatype` identified by `key`.
    ///
    /// The `Datatype` built by this builder will be marked
    /// with [`DatatypeState::SubscribingOrCreating`].
    pub fn subscribe_or_create_datatype(&self, key: impl IntoString) -> DatatypeBuilder<'_> {
        DatatypeBuilder::new(self, key.into(), DatatypeState::SubscribingOrCreating)
    }

    #[cfg(test)]
    pub fn get_cuid(&self) -> crate::types::uid::Cuid {
        self.common.cuid.clone()
    }
}

#[cfg(test)]
mod tests_client {
    use std::{
        sync::{Arc, mpsc},
        time::Duration,
    };

    use crossbeam_channel::Sender;
    use parking_lot::Mutex;
    use tracing::instrument;

    use crate::{
        ClientError, CollectionInfo, Datatype, DatatypeState,
        clients::client::Client,
        connectivity::Connectivity,
        datatypes::{datatype::DatatypeBlanket, event_loop::Event, wired::WiredDatatype},
        errors::connectivity::ConnectivityError,
        types::{push_pull_pack::PushPullPack, uid::Cuid},
        utils::test_utils::{get_test_collection_name, get_test_func_name, local_connectivity},
    };

    #[test]
    fn can_assert_send_and_sync_traits() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Client>();
    }

    #[test]
    #[instrument]
    fn can_build_client() {
        let client = Client::builder("collection1", "alias1").build().unwrap();
        assert_eq!(client.get_collection(), "collection1");
        assert_eq!(client.get_alias(), "alias1");
    }

    #[test]
    fn can_return_datatype_registration_failure_without_publishing_a_handle() {
        #[derive(Debug)]
        struct RejectingRegistration;

        impl Connectivity for RejectingRegistration {
            fn open_client(
                &self,
                _: &str,
                _: &Cuid,
            ) -> Result<Arc<CollectionInfo>, ConnectivityError> {
                Ok(Arc::new(CollectionInfo::default()))
            }

            fn register(
                &self,
                _: Arc<WiredDatatype>,
                _: Sender<Event>,
            ) -> Result<(), ConnectivityError> {
                Err(ConnectivityError::ResourceDeleted)
            }

            fn push_pull(&self, _: &PushPullPack) -> Result<PushPullPack, ConnectivityError> {
                unreachable!()
            }

            fn is_realtime(&self) -> bool {
                false
            }
        }

        let client = Client::builder("collection", "client")
            .with_connectivity(Arc::new(RejectingRegistration))
            .build_and_open()
            .unwrap();
        let failed = client.create_datatype("counter").build_counter();
        assert!(matches!(
            failed,
            Err(ClientError::FailedToSubscribeOrCreateDatatype(message))
                if message == ConnectivityError::ResourceDeleted.to_string()
        ));
        assert!(client.get_datatype("counter").is_none());
    }

    #[test]
    fn can_retry_open_with_the_same_identity_and_publish_collection_info_once() {
        #[derive(Debug, Default)]
        struct OpenBackend {
            attempts: Mutex<Vec<Cuid>>,
        }

        impl Connectivity for OpenBackend {
            fn open_client(
                &self,
                collection: &str,
                cuid: &Cuid,
            ) -> Result<Arc<CollectionInfo>, ConnectivityError> {
                assert_eq!(collection, "collection");
                let mut attempts = self.attempts.lock();
                attempts.push(cuid.clone());
                if attempts.len() == 1 {
                    return Err(ConnectivityError::TimedOut("opening client".into()));
                }
                Ok(Arc::new(CollectionInfo::default()))
            }

            fn register(
                &self,
                _: Arc<WiredDatatype>,
                _: Sender<Event>,
            ) -> Result<(), ConnectivityError> {
                unreachable!()
            }

            fn push_pull(&self, _: &PushPullPack) -> Result<PushPullPack, ConnectivityError> {
                unreachable!()
            }

            fn is_realtime(&self) -> bool {
                false
            }
        }

        let backend = Arc::new(OpenBackend::default());
        let client = Client::builder("collection", "alias")
            .with_connectivity(backend.clone())
            .build()
            .unwrap();
        assert!(!client.is_open());
        assert!(matches!(
            client.open(),
            Err(ClientError::FailedToOpenClient(_))
        ));
        assert!(!client.is_open());
        assert_eq!(client.get_collection_info(), None);

        std::thread::scope(|scope| {
            let other_open = scope.spawn(|| client.open());
            client.open().unwrap();
            other_open.join().unwrap().unwrap();
        });
        client.open().unwrap();
        assert!(client.is_open());
        assert_eq!(
            client.get_collection_info(),
            Some(&CollectionInfo::default())
        );
        assert_eq!(
            *backend.attempts.lock(),
            [client.get_cuid(), client.get_cuid()]
        );
    }

    #[test]
    fn can_release_mutable_state_before_waiting_for_registry_detach() {
        const TIMEOUT: Duration = Duration::from_secs(5);
        let connectivity = local_connectivity();
        connectivity.set_realtime(false);
        let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
            .with_connectivity(connectivity)
            .build_and_open()
            .unwrap();
        let manager = &client.datatype_manager;
        let (notify_tx, notify_rx) = mpsc::channel();
        let callback_manager = std::sync::Arc::downgrade(manager);
        let handler = crate::DatatypeHandler::new().set_on_state_change(move |ds, _, new| {
            let manager = callback_manager.upgrade().unwrap();
            notify_tx
                .send((
                    ds.get_state(),
                    new,
                    manager.read().get_datatype("missing").is_none(),
                ))
                .unwrap();
        });
        let counter = client
            .subscribe_datatype("missing")
            .with_handler(0, handler)
            .build_counter()
            .unwrap();
        let core = counter.get_core().core.clone();
        let worker_counter = counter.clone();
        let table_guard = manager.write();
        let (finished_tx, finished_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            finished_tx.send(worker_counter.sync()).unwrap();
        });
        // Recovery releases mutable state while the client table blocks detach.
        awaitility::at_most(TIMEOUT).until(|| {
            core.mutable
                .try_write()
                .is_some_and(|state| state.get_state() == DatatypeState::Disabled)
        });
        assert!(finished_rx.try_recv().is_err());
        assert!(notify_rx.try_recv().is_err());
        drop(table_guard);
        assert!(finished_rx.recv_timeout(TIMEOUT).unwrap().is_err());
        worker.join().unwrap();
        assert_eq!(
            notify_rx.recv_timeout(TIMEOUT).unwrap(),
            (DatatypeState::Disabled, DatatypeState::Disabled, true)
        );
        assert!(manager.read().get_datatype("missing").is_none());
    }

    #[test]
    fn can_reject_a_duplicate_build_without_reading_mutable_state() {
        let connectivity = local_connectivity();
        connectivity.set_realtime(false);
        let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
            .with_connectivity(connectivity)
            .build_and_open()
            .unwrap();
        let key = get_test_func_name!();
        let counter = client.create_datatype(&key).build_counter().unwrap();
        let mutable_guard = counter.get_core().core.mutable.write();
        let (result_tx, result_rx) = mpsc::channel();

        std::thread::scope(|scope| {
            let duplicate_key = key.clone();
            let worker = scope.spawn(|| {
                let result = client
                    .create_datatype(duplicate_key)
                    .build_counter()
                    .map(|_| ());
                result_tx.send(result).unwrap();
            });

            let duplicate = result_rx.recv_timeout(Duration::from_secs(5));
            drop(mutable_guard);
            worker.join().unwrap();

            assert!(
                duplicate
                    .expect("duplicate detection must not wait for mutable datatype state")
                    .is_err()
            );
        });
    }

    #[test]
    #[instrument]
    fn can_use_counter_from_client() {
        let lc = local_connectivity();
        lc.set_realtime(false);
        let client1 = Client::builder(get_test_collection_name!(), get_test_func_name!())
            .with_connectivity(lc)
            .build_and_open()
            .unwrap();

        assert!(client1.get_datatype("k1").is_none());
        let counter1 = client1.subscribe_datatype("k1").build_counter().unwrap();
        assert_eq!(DatatypeState::Subscribing, counter1.get_state());
        assert!(client1.get_datatype("k1").is_some());

        let client2 = Client::builder(get_test_collection_name!(), get_test_collection_name!())
            .build_and_open()
            .unwrap();
        let counter2 = client2.create_datatype("k1").build_counter().unwrap();
        assert_eq!(DatatypeState::Creating, counter2.get_state());

        let client3 = Client::builder(get_test_collection_name!(), get_test_collection_name!())
            .build_and_open()
            .unwrap();
        let counter3 = client3
            .subscribe_or_create_datatype("k1")
            .build_counter()
            .unwrap();
        assert_eq!(counter3.get_state(), DatatypeState::SubscribingOrCreating);
    }

    #[test]
    #[instrument]
    fn can_reject_invalid_collection_names() {
        // Empty collection name
        assert!(Client::builder("", "alias").build().is_err());

        // Too long (> 47 characters)
        assert!(Client::builder("a".repeat(48), "alias").build().is_err());

        // Starts with digit
        assert!(Client::builder("1hello", "alias").build().is_err());

        // Starts with system.
        assert!(Client::builder("system.reserved", "alias").build().is_err());

        // Contains .system.
        assert!(Client::builder("my.system.db", "alias").build().is_err());

        // Invalid special character
        assert!(Client::builder("hello@world", "alias").build().is_err());

        // Valid names should succeed
        assert!(Client::builder("valid_name", "alias").build().is_ok());
        assert!(Client::builder("my-collection", "alias").build().is_ok());
        assert!(Client::builder("system", "alias").build().is_ok());
        assert!(Client::builder("hello.system", "alias").build().is_ok());
    }

    #[test]
    #[instrument]
    fn can_auto_detach_after_create_failure_disables_datatype() {
        let connectivity = local_connectivity();
        connectivity.set_realtime(false);
        let collection = get_test_collection_name!();
        let key = get_test_func_name!();
        let client1 = Client::builder(collection.clone(), "client1")
            .with_connectivity(connectivity.clone())
            .build_and_open()
            .unwrap();
        let client2 = Client::builder(collection, "client2")
            .with_connectivity(connectivity)
            .build_and_open()
            .unwrap();

        client1
            .create_datatype(key.clone())
            .build_counter()
            .unwrap()
            .sync()
            .unwrap();

        let counter = client2
            .create_datatype(key.clone())
            .build_counter()
            .unwrap();
        assert!(client2.get_datatype(&key).is_some());
        assert!(matches!(
            counter.sync().unwrap_err(),
            crate::DatatypeError::ServerRejected(_)
        ));

        assert_eq!(counter.get_state(), DatatypeState::Disabled);
        assert!(client2.get_datatype(&key).is_none());
    }

    #[test]
    #[instrument]
    fn can_auto_detach_after_subscribe_failure_disables_datatype() {
        let connectivity = local_connectivity();
        connectivity.set_realtime(false);
        let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
            .with_connectivity(connectivity)
            .build_and_open()
            .unwrap();
        let key = get_test_func_name!();

        let counter = client
            .subscribe_datatype(key.clone())
            .build_counter()
            .unwrap();
        assert!(client.get_datatype(&key).is_some());
        assert!(matches!(
            counter.sync().unwrap_err(),
            crate::DatatypeError::ServerRejected(_)
        ));

        assert_eq!(counter.get_state(), DatatypeState::Disabled);
        assert!(client.get_datatype(&key).is_none());
    }

    #[test]
    #[instrument]
    fn can_unsubscribe_datatype_from_client() {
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
        let old_core = counter.get_core() as *const _;

        let removed = client.unsubscribe_datatype(counter.get_key()).unwrap();
        assert_eq!(removed.get_state(), DatatypeState::Unsubscribing);
        assert!(client.get_datatype(counter.get_key()).is_some());

        counter.sync().unwrap();
        assert_eq!(removed.get_state(), DatatypeState::Disabled);
        assert_eq!(counter.get_state(), DatatypeState::Disabled);
        assert!(client.get_datatype(counter.get_key()).is_none());

        let counter2 = client
            .subscribe_datatype(counter.get_key())
            .build_counter()
            .unwrap();
        let new_core = counter2.get_core() as *const _;
        assert_ne!(old_core, new_core);
    }

    #[test]
    #[instrument]
    fn can_auto_detach_after_datatype_unsubscribe_sync() {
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
        let key = counter.get_key().to_owned();
        let old_core = counter.get_core() as *const _;

        counter.unsubscribe().unwrap();
        counter.sync().unwrap();

        assert_eq!(counter.get_state(), DatatypeState::Disabled);
        assert!(client.get_datatype(&key).is_none());

        let counter2 = client.subscribe_datatype(&key).build_counter().unwrap();
        let new_core = counter2.get_core() as *const _;
        assert_ne!(old_core, new_core);
    }

    #[test]
    #[instrument]
    fn can_auto_detach_after_datatype_unsubscribe_in_realtime() {
        let connectivity = local_connectivity();
        let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
            .with_connectivity(connectivity)
            .build_and_open()
            .unwrap();

        let counter = client
            .create_datatype(get_test_func_name!())
            .build_counter()
            .unwrap();
        awaitility::at_most(std::time::Duration::from_secs(1))
            .poll_interval(std::time::Duration::from_micros(100))
            .until(|| counter.get_state() == DatatypeState::Subscribed);

        let key = counter.get_key().to_owned();
        counter.unsubscribe().unwrap();

        awaitility::at_most(std::time::Duration::from_secs(1))
            .poll_interval(std::time::Duration::from_micros(100))
            .until(|| {
                counter.get_state() == DatatypeState::Disabled
                    && client.get_datatype(&key).is_none()
            });
    }

    #[test]
    #[instrument]
    fn can_unsubscribe_datatype_from_client_in_realtime() {
        let connectivity = local_connectivity();
        let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
            .with_connectivity(connectivity)
            .build_and_open()
            .unwrap();

        let counter = client
            .create_datatype(get_test_func_name!())
            .build_counter()
            .unwrap();
        awaitility::at_most(std::time::Duration::from_secs(1))
            .poll_interval(std::time::Duration::from_micros(100))
            .until(|| counter.get_state() == DatatypeState::Subscribed);

        let removed = client.unsubscribe_datatype(counter.get_key()).unwrap();
        assert_eq!(removed.get_state(), DatatypeState::Unsubscribing);
        assert!(client.get_datatype(counter.get_key()).is_some());

        awaitility::at_most(std::time::Duration::from_secs(1))
            .poll_interval(std::time::Duration::from_micros(100))
            .until(|| {
                removed.get_state() == DatatypeState::Disabled
                    && client.get_datatype(counter.get_key()).is_none()
            });
    }

    #[test]
    #[instrument]
    fn can_reject_unsubscribe_for_unmanaged_key() {
        let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
            .build_and_open()
            .unwrap();

        assert!(matches!(
            client.unsubscribe_datatype("missing").err().unwrap(),
            crate::DatatypeError::Disallowed(_)
        ));
    }
}
