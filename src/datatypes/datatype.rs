use serde_json::Value;

use crate::{
    DataType, DatatypeError, DatatypeState,
    datatypes::{handler::DatatypeHandler, transactional::TransactionalDatatype},
};

/// Shared value, metadata, lifecycle, synchronization, and handler methods for
/// [`Counter`](crate::Counter), [`Variable`](crate::Variable), [`Map`](crate::Map), and [`List`](crate::List).
///
/// Cloning a handle shares the same local value and lifecycle state. Value
/// reads are available in every lifecycle state. Local value writes require a
/// [writable state](DatatypeState::is_read_writable) and will be rejected for
/// handles built with [`DatatypeBuilder::with_readonly`](crate::DatatypeBuilder::with_readonly).
///
/// # Examples
///
/// ```
/// use qortoo::{Client, DataType, Datatype};
///
/// let client = Client::builder("doc-example", "datatype-trait")
///     .build_and_open()
///     .unwrap();
/// let map = client.create_datatype("settings").build_map().unwrap();
/// assert_eq!(map.get_key(), "settings");
/// assert_eq!(map.get_type(), DataType::Map);
/// assert_eq!(map.get_state_bytes(), 0);
/// assert_eq!(Datatype::to_json(&map).unwrap(), serde_json::json!({}));
/// ```
pub trait Datatype {
    /// Returns the key that identifies this datatype within its collection.
    fn get_key(&self) -> &str;
    /// Returns the kind of this datatype.
    fn get_type(&self) -> DataType;
    /// Returns the current lifecycle state.
    fn get_state(&self) -> DatatypeState;
    /// Returns the current local value as JSON without synchronizing.
    ///
    /// Counter returns a signed integer. Variable returns its stored JSON value.
    /// Map returns an object containing its live entries, including entries whose
    /// value is JSON null. List returns its visible elements in order as an array. Like other reads, this can observe pending local changes
    /// and provisional changes during an active transaction.
    ///
    /// # Errors
    ///
    /// Returns [`DatatypeError::ValueConversion`] if a Variable, Map, or List value
    /// cannot be decoded as [`Value`].
    fn to_json(&self) -> Result<Value, DatatypeError>;

    /// Returns the logical size in bytes of the current local CRDT state.
    ///
    /// Includes pending local changes and provisional changes during an active
    /// transaction. Counter uses 8 bytes. Variable uses its stored JSON byte
    /// length. Each Map entry uses 42 metadata bytes plus its UTF-8 key length
    /// and, for a live entry, its stored JSON byte length.
    /// Each List element uses 62 metadata bytes plus its JSON length while live.
    /// Heap allocation, serialized snapshots, and buffered operations have separate sizes.
    fn get_state_bytes(&self) -> u64;
    /// Returns the server sequence recorded in this client's sync checkpoint.
    ///
    /// The checkpoint starts at `0`. A sync can advance it by more than one
    /// or leave it unchanged.
    fn get_server_version(&self) -> u64;
    /// Returns the current local transaction sequence.
    ///
    /// The sequence advances once per transaction that records at least one
    /// operation. A read during an active transaction can see the provisional
    /// sequence, which rolls back if the transaction fails.
    fn get_client_version(&self) -> u64;
    /// Returns the highest client transaction sequence acknowledged by the backend.
    ///
    /// Committed local transactions with a greater sequence are pending synchronization.
    fn get_synced_client_version(&self) -> u64;
    /// Synchronizes local changes with the connectivity backend.
    ///
    /// This method pushes pending local transactions to the server and pulls
    /// remote changes. A confirmed subscription moves the datatype to
    /// [`DatatypeState::Subscribed`]. A confirmed unsubscribe moves it to
    /// [`DatatypeState::Disabled`].
    ///
    /// # Errors
    ///
    /// Returns an error if synchronization fails, including
    /// [`DatatypeError::NotWritable`] on a disabled datatype or
    /// [`DatatypeError::Disallowed`] when called on the thread that owns this
    /// datatype's active local transaction. This includes calls through a
    /// captured original handle inside the callback. Calls from other threads
    /// exchange with the backend and wait to apply the response until the local
    /// transaction finishes.
    ///
    /// # Examples
    ///
    /// ```
    /// # #[cfg(all(feature = "snapshot-bitcode", feature = "snapshot-zstd"))]
    /// # {
    /// use qortoo::{Client, Datatype, DatatypeState, LocalConnectivity};
    ///
    /// let connectivity = LocalConnectivity::new_arc();
    /// connectivity.set_realtime(false);
    /// let client = Client::builder("doc-example", "Datatype-sync")
    ///     .with_connectivity(connectivity)
    ///     .build_and_open()
    ///     .unwrap();
    /// let counter = client.create_datatype("key").build_counter().unwrap();
    /// counter.increase().unwrap();
    /// counter.sync().unwrap();
    /// assert_eq!(counter.get_state(), DatatypeState::Subscribed);
    /// # }
    /// ```
    fn sync(&self) -> Result<(), DatatypeError>;

    /// Unsubscribes this datatype from the connectivity backend.
    ///
    /// This records local intent by transitioning the datatype to
    /// [`DatatypeState::Unsubscribing`]. Backend acknowledgement happens on the
    /// next push/pull: realtime connectivity can trigger it automatically, while
    /// manual connectivity requires an explicit [`sync()`](Self::sync).
    ///
    /// Once the backend confirms unsubscribe, the datatype transitions to
    /// [`DatatypeState::Disabled`] and client-managed datatypes are detached from
    /// their owning client.
    ///
    /// # Errors
    ///
    /// Returns [`DatatypeError::NotWritable`] if the datatype is outside the
    /// [`Subscribed`](DatatypeState::Subscribed) state.
    fn unsubscribe(&self) -> Result<(), DatatypeError>;

    /// Schedules deletion of the entire subscribed datatype.
    ///
    /// This requires a writable subscription. The destroy request carries no
    /// pending edits, and confirmation discards them from the send buffer.
    /// In manual mode, call [`Self::sync`] to confirm deletion. If synchronization
    /// fails transiently, retry on this handle while it remains [`DatatypeState::Destroying`].
    fn destroy(&self) -> Result<(), DatatypeError>;

    /// Registers a handler at priority `id`, replacing any handler at that priority.
    ///
    /// Handlers run in ascending priority order.
    fn set_handler(&self, id: usize, handler: DatatypeHandler);

    /// Removes the handler at priority `id` and returns whether it existed.
    fn unset_handler(&self, id: usize) -> bool;

    #[cfg(test)]
    fn get_attr(&self) -> std::sync::Arc<crate::datatypes::common::Attribute>;
}

pub trait DatatypeBlanket {
    fn get_core(&self) -> &TransactionalDatatype;
}

impl<T> Datatype for T
where
    T: DatatypeBlanket,
{
    fn get_key(&self) -> &str {
        self.get_core().get_key()
    }

    fn get_type(&self) -> DataType {
        self.get_core().get_type()
    }

    fn get_state(&self) -> DatatypeState {
        self.get_core().get_state()
    }

    fn to_json(&self) -> Result<Value, DatatypeError> {
        self.get_core().to_json()
    }

    fn get_state_bytes(&self) -> u64 {
        self.get_core().get_state_bytes()
    }

    fn get_server_version(&self) -> u64 {
        self.get_core().get_server_version()
    }

    fn get_client_version(&self) -> u64 {
        self.get_core().get_client_version()
    }

    fn get_synced_client_version(&self) -> u64 {
        self.get_core().get_synced_client_version()
    }

    fn sync(&self) -> Result<(), DatatypeError> {
        self.get_core().sync()
    }

    fn unsubscribe(&self) -> Result<(), DatatypeError> {
        self.get_core().unsubscribe()
    }

    fn destroy(&self) -> Result<(), DatatypeError> {
        self.get_core().destroy()
    }

    fn set_handler(&self, id: usize, handler: DatatypeHandler) {
        self.get_core().set_handler(id, handler)
    }

    fn unset_handler(&self, id: usize) -> bool {
        self.get_core().unset_handler(id)
    }

    #[cfg(test)]
    fn get_attr(&self) -> std::sync::Arc<crate::datatypes::common::Attribute> {
        self.get_core().core.attr.clone()
    }
}

#[cfg(test)]
#[path = "tests/datatype.rs"]
mod tests;
