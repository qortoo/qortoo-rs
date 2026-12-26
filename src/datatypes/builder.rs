use std::collections::BTreeMap;

use dyn_fmt::AsStrFormatExt;

use crate::{
    Client, ClientError, Counter, DataType, DatatypeHandler, DatatypeState, List, Map, Variable,
    datatypes::{datatype_set::DatatypeSet, option::DatatypeOption},
    errors::{messages::client as msg, with_err_out},
    utils::name_validator::is_valid_datatype_key,
};

/// Configures and registers a datatype with a [`Client`].
///
/// The client method chooses the datatype's initial lifecycle state.
///
/// - [`Client::subscribe_datatype`] requests an existing datatype by key.
/// - [`Client::create_datatype`] requests a new datatype by key.
/// - [`Client::subscribe_or_create_datatype`] accepts either outcome.
///
/// Finish registration with [`build_counter`](Self::build_counter),
/// [`build_variable`](Self::build_variable), [`build_map`](Self::build_map), or [`build_list`](Self::build_list).
/// These methods validate the datatype key and register the handle locally.
/// The backend processes the request during synchronization.
/// A datatype key must be 1 to 255 bytes long, contain no NUL bytes, and
/// start with a character other than `$`.
/// See the [builder guide](https://github.com/qortoo/qortoo-rs/blob/main/docs/client-and-datatype-builder.md).
///
/// # Examples
///
/// ```
/// use qortoo::{
///     Client, DatatypeState, Datatype, LocalConnectivity,
///     SnapshotCodecKind, SnapshotCompression, SnapshotWriteOptions,
/// };
///
/// # #[cfg(feature = "snapshot-bitcode")]
/// # let codec = SnapshotCodecKind::Bitcode;
/// # #[cfg(not(feature = "snapshot-bitcode"))]
/// # let codec = SnapshotCodecKind::Postcard;
/// // Pause automatic synchronization to inspect the initial builder states.
/// let connectivity = LocalConnectivity::new_arc_with_snapshot_options(SnapshotWriteOptions {
///     codec,
///     compression: SnapshotCompression::None,
/// });
/// connectivity.set_realtime(false);
/// let client = Client::builder("docs-example", "DatatypeBuilder-test")
///     .with_connectivity(connectivity)
///     .build_and_open()
///     .unwrap();
/// assert_eq!(
///     client.subscribe_datatype("k1").build_counter().unwrap().get_state(),
///     DatatypeState::Subscribing
/// );
/// assert_eq!(
///     client.create_datatype("k2").build_variable().unwrap().get_state(),
///     DatatypeState::Creating
/// );
/// assert_eq!(
///     client
///         .subscribe_or_create_datatype("k3")
///         .build_map()
///         .unwrap()
///         .get_state(),
///     DatatypeState::SubscribingOrCreating
/// );
/// ```
pub struct DatatypeBuilder<'c> {
    client: &'c Client,
    key: String,
    state: DatatypeState,
    option: DatatypeOption,
    is_readonly: bool,
    handlers: BTreeMap<usize, DatatypeHandler>,
}

impl<'c> DatatypeBuilder<'c> {
    /// Creates a new builder. This is used internally by [`Client`].
    pub(crate) fn new(client: &'c Client, key: String, state: DatatypeState) -> Self {
        Self {
            client,
            key,
            state,
            option: DatatypeOption::default(),
            is_readonly: false,
            handlers: Default::default(),
        }
    }

    /// Registers a [`Counter`] with the builder's client.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::FailedToSubscribeOrCreateDatatype`] if the key
    /// is invalid or the client already manages that key, or
    /// [`ClientError::ClientNotOpen`] if the client has not been opened.
    pub fn build_counter(self) -> Result<Counter, ClientError> {
        Ok(self
            .build(DataType::Counter)?
            .into_counter()
            .expect("DatatypeSet must match the requested type"))
    }

    /// Registers a [`Variable`] with the builder's client.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::FailedToSubscribeOrCreateDatatype`] if the key
    /// is invalid or the client already manages that key, or
    /// [`ClientError::ClientNotOpen`] if the client has not been opened.
    pub fn build_variable(self) -> Result<Variable, ClientError> {
        Ok(self
            .build(DataType::Variable)?
            .into_variable()
            .expect("DatatypeSet must match the requested type"))
    }

    /// Registers a [`Map`] with the builder's client.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::FailedToSubscribeOrCreateDatatype`] if the key
    /// is invalid or the client already manages that key, or
    /// [`ClientError::ClientNotOpen`] if the client has not been opened.
    pub fn build_map(self) -> Result<Map, ClientError> {
        Ok(self
            .build(DataType::Map)?
            .into_map()
            .expect("DatatypeSet must match the requested type"))
    }

    /// Registers a [`List`] with the builder's client.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::FailedToSubscribeOrCreateDatatype`] if the key
    /// is invalid or the client already manages that key, or
    /// [`ClientError::ClientNotOpen`] if the client has not been opened.
    pub fn build_list(self) -> Result<List, ClientError> {
        Ok(self
            .build(DataType::List)?
            .into_list()
            .expect("DatatypeSet must match the requested type"))
    }

    fn build(self, datatype: DataType) -> Result<DatatypeSet, ClientError> {
        if !is_valid_datatype_key(&self.key) {
            return Err(with_err_out!(
                ClientError::FailedToSubscribeOrCreateDatatype(
                    msg::INVALID_DATATYPE_KEY_TEMPLATE.format(&[self.key])
                )
            ));
        }
        self.client.do_subscribe_or_create_datatype(
            self.key,
            datatype,
            self.state,
            self.option,
            self.is_readonly,
            self.handlers,
        )
    }

    /// Sets the byte limit for the push buffer.
    ///
    /// The buffer holds local transactions pending synchronization. The default
    /// limit is 100 MB and `size` is clamped to 1 MB through 1 GB. A transaction
    /// that would exceed the limit fails to commit and is rolled back.
    ///
    /// # Examples
    ///
    /// ```
    /// use qortoo::Client;
    /// let client = Client::builder("doc-example", "push-buffer-test")
    ///     .build_and_open()
    ///     .unwrap();
    /// let counter = client
    ///     .create_datatype("my-counter")
    ///     .with_max_memory_size_of_push_buffer(20_000_000) // 20MB
    ///     .build_counter()
    ///     .unwrap();
    /// ```
    pub fn with_max_memory_size_of_push_buffer(mut self, size: u64) -> Self {
        let option = DatatypeOption::new(size);
        self.option = option;
        self
    }

    /// Configures the datatype to reject local writes.
    ///
    /// The read-only setting also applies after a subscription is confirmed.
    /// Read-only handles can read local state and receive remote updates.
    ///
    /// # Examples
    ///
    /// ```
    /// use qortoo::Client;
    /// let client = Client::builder("doc-example", "readonly-test")
    ///     .build_and_open()
    ///     .unwrap();
    /// let counter = client
    ///     .subscribe_datatype("read-only-counter")
    ///     .with_readonly()
    ///     .build_counter()
    ///     .unwrap();
    /// assert_eq!(counter.get_value(), 0);
    /// assert!(counter.increase().is_err());
    /// ```
    pub fn with_readonly(mut self) -> Self {
        self.is_readonly = true;
        self
    }

    /// Registers a [`DatatypeHandler`] at the given `priority`.
    ///
    /// Handlers run in ascending priority order. Setting a priority again
    /// replaces the handler previously configured at that priority.
    ///
    /// # Examples
    ///
    /// ```
    /// use qortoo::{Client, DatatypeHandler};
    /// let client = Client::builder("doc-example", "with-handler-test")
    ///     .build_and_open()
    ///     .unwrap();
    /// let counter = client
    ///     .create_datatype("my-counter")
    ///     .with_handler(0, DatatypeHandler::new())
    ///     .build_counter()
    ///     .unwrap();
    /// ```
    pub fn with_handler(mut self, priority: usize, handler: DatatypeHandler) -> Self {
        self.handlers.insert(priority, handler);
        self
    }
}

#[cfg(test)]
#[path = "tests/builder.rs"]
mod tests;
