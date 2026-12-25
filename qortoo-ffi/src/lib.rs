//! C ABI for the Qortoo SDK, consumed by language bindings such as `qortoo-go`.
//!
//! # Conventions
//!
//! - Every object is an opaque pointer created by a `*_new`/`*_create` function and
//!   released by the matching `*_free` function. Passing a pointer after `free` is UB.
//! - Fallible functions take a `QortooError*` out-parameter. `code == 0` means success;
//!   otherwise `code` is the `#[repr(i32)]` discriminant of the Rust error variant and
//!   `msg` (if non-null) must be released with `qortoo_string_free`.
//! - All input strings are NUL-terminated UTF-8. All returned strings are owned by the
//!   caller and must be released with `qortoo_string_free`.
//! - Callbacks may be invoked from Qortoo-owned tokio worker threads. String arguments
//!   passed to callbacks are only valid for the duration of the call.
//!
//! # Modules
//!
//! - `error` — `QortooError` out-parameter and C boundary constants
//! - `util` — boundary helpers (string arguments, panic guard, owned C strings)
//! - `handler` — foreign handler callbacks bridged into `DatatypeHandler`
//! - `local_connectivity` — in-memory `LocalConnectivity` backend handle
//! - `client` — `Client` handle and lifecycle entry points
//! - `datatype` — build options and datatype-agnostic bodies shared by the
//!   per-type handle modules
//! - `counter` — `Counter` handle, operations, transactions, and handlers
//! - `variable` — `Variable` handle, lifecycle, transactions, and handlers
//! - `list` — `List` handle, raw JSON operations, and transactions
//! - `map` — `Map` handle, raw JSON operations, and transactions
//! - `observability` — process-global logging/tracing/metrics setup and the W3C
//!   trace-context bridge used by the `*_with_context` entry points
//! - `version` — ABI and SDK version contract; check `qortoo_abi_version_major`
//!   before making any other call into this library

// The safety contract (pointer validity, ownership, threading) is uniform across all
// exported functions and documented once in the module docs above.
#![allow(clippy::missing_safety_doc)]

mod client;
mod counter;
mod datatype;
mod error;
mod handler;
mod list;
mod local_connectivity;
mod map;

// Share wording without exposing a new Rust API or maintaining a second catalog.
#[path = "../../src/errors/messages.rs"]
mod messages;
mod observability;
mod util;
mod variable;
mod version;

pub use client::*;
pub use counter::*;
pub use datatype::*;
pub use error::*;
pub use handler::*;
pub use list::*;
pub use local_connectivity::*;
pub use map::*;
pub use observability::*;
pub use util::*;
pub use variable::*;
pub use version::*;
