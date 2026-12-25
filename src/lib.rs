//! Qortoo - Conflict-free datatypes with distributed synchronization
//!
//! Qortoo is a Rust SDK for building applications with conflict-free replicated data types (CRDTs)
//! that automatically synchronize across distributed systems.
//!
//! # Features
//!
//! - **CRDT Datatypes**: Conflict-free replicated data types ([`Counter`], [`Variable`], [`Map`], and [`List`])
//! - **Transaction Support**: Atomic transactions with automatic rollback on failure
//! - **Read-Only Mode**: Create read-only datatypes for observation without modification
//! - **Event Loop System**: Priority-based event processing with graceful shutdown
//! - **Enhanced Error Handling**: Structured stack traces with typed error codes
//! - **Observability**: `tracing` instrumentation plus application-owned trace, log,
//!   metrics, and profiling exporters
//!
//! # Quick Start
//!
//! ```
//! use qortoo::Client;
//!
//! // Create a client
//! let client = Client::builder("my-collection", "my-client")
//!     .build_and_open()
//!     .unwrap();
//!
//! // Create and use a counter
//! let counter = client
//!     .create_datatype("my-counter")
//!     .build_counter()
//!     .unwrap();
//!
//! counter.increase().unwrap();
//! assert_eq!(counter.get_value(), 1);
//!
//! // Create a read-only counter
//! let readonly_counter = client
//!     .subscribe_datatype("observed-counter")
//!     .with_readonly()
//!     .build_counter()
//!     .unwrap();
//!
//! // Write operations fail on read-only datatypes
//! assert!(readonly_counter.increase().is_err());
//! ```
//!
//! # Architecture
//!
//! The main entry point is the [`Client`], which manages datatypes within a collection.
//! Use [`DatatypeBuilder`] to configure and create specific datatype instances.
//!
//! # Error Handling
//!
//! Operations return [`Result`] types with structured errors:
//! - [`ClientError`] - Client-level errors (datatype management)
//! - [`DatatypeError`] - Datatype operation errors (with typed error codes)
//!
//! # Feature Flags
//!
//! - `observability-log` - Exports Qortoo's local stdout `tracing_subscriber` layer
//! - `observability-trace` - Adds managed stdout logging and OTLP trace export; Rust
//!   unit tests automatically install the same pipeline
//! - `observability-metrics` - Adds managed metrics export through Prometheus
//! - `observability` - Umbrella enabling both managed exporters
//!
//! Managed observability is opt-in and, when one of the two features above is enabled,
//! exposes `init_observability`/`shutdown_observability`. Building a [`Client`] never
//! installs a subscriber, recorder, or exporter.

#[cfg(not(any(feature = "snapshot-bitcode", feature = "snapshot-postcard")))]
compile_error!("Enable at least one snapshot codec: snapshot-bitcode or snapshot-postcard.");

#[cfg(feature = "observability-log")]
pub use crate::observability::log_layer::QortooLogLayer;
#[cfg(feature = "observability-trace")]
pub use crate::observability::settings::{
    DEFAULT_LOG_FILTER, DEFAULT_OTLP_ENDPOINT, DEFAULT_SERVICE_NAME, LogFormat, TraceSettings,
    resolve_log_filter, resolve_otlp_endpoint,
};
#[cfg(feature = "observability-metrics")]
pub use crate::observability::settings::{
    DEFAULT_METRICS_LISTEN_ADDR, MetricsSettings, resolve_metrics_listen_addr,
};
pub use crate::{
    clients::{client::Client, collection_info::CollectionInfo},
    connectivity::{
        local_collection_config::LocalCollectionOptions, local_connectivity::LocalConnectivity,
    },
    datatypes::{
        builder::DatatypeBuilder, counter::Counter, datatype::Datatype, datatype_set::DatatypeSet,
        handler::DatatypeHandler, list::List, map::Map, variable::Variable,
    },
    errors::{
        BoxedError,
        clients::ClientError,
        datatypes::{DatatypeError, ServerRejectReason, SnapshotErrorReason},
    },
    types::{
        common::IntoString,
        datatype::{DataType, DatatypeState},
        snapshot::{SnapshotCodecKind, SnapshotCompression, SnapshotLimits, SnapshotWriteOptions},
        value::{IntoQValue, QJson, QValue},
    },
};
#[cfg(any(feature = "observability-trace", feature = "observability-metrics"))]
pub use crate::{
    errors::observability::ObservabilityError,
    observability::{
        lifecycle::{init as init_observability, shutdown as shutdown_observability},
        settings::ObservabilitySettings,
    },
};

pub(crate) mod clients;
pub(crate) mod connectivity;
mod constants;
pub(crate) mod datatypes;
pub(crate) mod defaults;
pub(crate) mod errors;
pub(crate) mod observability;
pub(crate) mod operations;
pub(crate) mod types;
pub(crate) mod utils;
