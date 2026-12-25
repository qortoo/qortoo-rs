//! Product-authored return-error wording shared by the Rust SDK and C ABI.
//!
//! Keep external causes, logs, raw panics, and test expectations at their call sites.
//! Follow the catalog ownership and naming rules in `docs/error-handling.md`.

// Each crate and feature set uses a different subset of this shared catalog.
#![allow(dead_code)]

pub(crate) mod client {
    use std::fmt::{Debug, Display};

    pub const INVALID_COLLECTION_NAME_PREFIX: &str = "invalid collection name: ";

    pub const SUBSCRIBE_OR_CREATE_FAILED_PREFIX: &str = "cannot subscribe or create datatype: ";

    pub const OPEN_CLIENT_FAILED_PREFIX: &str = "cannot open client: ";
    pub const CLIENT_NOT_OPEN: &str = "client is not open";
    pub const INVALID_COLLECTION_LIMITS_PREFIX: &str = "invalid collection limits: ";
    pub const COLLECTION_ALREADY_EXISTS_PREFIX: &str = "collection already exists: ";

    pub fn collection_limit_too_low(field: &str, minimum: u64, allows_zero: bool) -> String {
        let zero = if allows_zero { "zero or " } else { "" };
        format!("{field} must be {zero}at least {minimum}")
    }

    pub const INVALID_COLLECTION_NAME_TEMPLATE: &str = "'{}': collection name must be 1-47 bytes, start with an ASCII letter or underscore, contain only ASCII letters, digits, '.', '_', '~', or '-', and must not start with 'system.' or contain '.system.'";

    pub const INVALID_DATATYPE_KEY_TEMPLATE: &str = "invalid datatype key '{}': must be 1-255 bytes, must not contain null characters (\\0), and must not start with '$'";

    pub fn datatype_not_managed(key: impl Display) -> String {
        format!("datatype '{key}' is not managed by this client")
    }

    pub fn datatype_already_managed(
        datatype_type: impl Debug,
        key: impl Display,
        state: impl Debug,
        existing_type: impl Debug,
    ) -> String {
        format!(
            "cannot register {datatype_type:?} '{key}' in {state:?} state: this client already manages the key as {existing_type:?}"
        )
    }
}

pub(crate) mod datatype {

    pub const LOCAL_TIMESTAMP_NOT_ADVANCED: &str =
        "local operation did not advance the winning timestamp";

    use std::fmt::{Debug, Display};

    pub const INVALID_ARGUMENT_PREFIX: &str = "invalid argument: ";

    pub const UNSUPPORTED_OPERATION: &str = "operation is not supported by this datatype";
    pub const LIST_RANGE: &str = "invalid list position or count";
    pub const LIST_INSERT_COUNT: &str = "invalid list insertion count";
    pub const LIST_PREDECESSOR: &str =
        "list insertion requires an existing predecessor with a lower Lamport time";
    pub const DUPLICATE_ELEMENT_ID: &str = "element identity already exists";
    pub const EMPTY_OPERATION_TARGETS: &str = "operation requires at least one target";
    pub const DUPLICATE_OPERATION_TARGET: &str = "operation contains a duplicate target";
    pub const INVALID_OPERATION_TARGET: &str =
        "operation requires an existing target with a lower creation Lamport time";
    pub const TARGET_ALREADY_DELETED: &str = "operation target has already been deleted";
    pub const INVALID_OPERATION_JSON: &str = "invalid JSON in operation";
    pub const STATE_SIZE_OVERFLOW: &str = "logical state size exceeds its accounting range";

    pub const COLLECTION_POLICY_VIOLATION_PREFIX: &str = "collection write policy violation: ";
    pub const COLLECTION_FORBIDDEN_KEY: &str = "the Map key is forbidden by the collection";

    pub fn collection_byte_limit(field: &str, actual: u64, limit: u64) -> String {
        format!("{field} allows {limit} bytes, got {actual}")
    }

    pub const EXECUTE_OPERATION_PREFIX: &str = "execute operation: ";

    pub const TRANSACTION_FAILED_PREFIX: &str = "transaction failed: ";

    pub const INTERNAL_PREFIX: &str = "internal error: ";

    pub const DISALLOWED_PREFIX: &str = "operation not allowed: ";

    pub const NOT_WRITABLE_PREFIX: &str = "not writable: ";

    pub const READONLY_VIOLATION: &str = "readonly violation";

    pub const PUSH_BUFFER_EXCEEDED_MAX_MEM_SIZE: &str = "push buffer memory limit exceeded";

    pub const SYNC_DISABLED: &str = "sync is not allowed in Disabled state";

    pub const SYNC_ON_TRANSACTION_OWNER: &str =
        "sync is not allowed on the thread that owns the active local transaction";

    pub const REENTRANT_TRANSACTION: &str = "cannot start another local transaction on the thread that owns the active transaction; use the callback handle for writes";

    pub const NESTED_TRANSACTION: &str = "nested transactions on the same datatype are not allowed";

    pub const ROLLBACK_ACTION_MISMATCH: &str = "rollback action does not match the CRDT type";

    pub const LAMPORT_EXHAUSTED: &str = "Lamport clock exhausted";

    pub const POSITIVE_LAMPORT_REQUIRED: &str =
        "modification operation must use a positive Lamport timestamp";

    pub const UNEXPECTED_RETURN_TYPE: &str = "unexpected return type";

    pub const DESTROY_OPERATION: &str = "destroy";
    pub const DESTROY_ON_TRANSACTION_OWNER: &str =
        "cannot destroy a datatype from inside its transaction";
    pub const UNSUBSCRIBE_OPERATION: &str = "unsubscribe";

    pub fn not_writable(key: impl Display, state: impl Debug) -> String {
        format!("cannot modify datatype '{key}' in {state:?} state")
    }

    pub fn operation_requires_subscription(operation: impl Display, state: impl Debug) -> String {
        format!("{operation} is only allowed in Subscribed state, current state is {state:?}")
    }

    pub fn conflicting_timestamp(timestamp: impl Display) -> String {
        format!("received different values for timestamp {timestamp}")
    }
}

pub(crate) mod sync {
    use std::fmt::{Debug, Display};

    pub const SNAPSHOT_SIZE_LIMIT: &str = "snapshot exceeds a server-side limit";
    pub const SNAPSHOT_UNAVAILABLE_PREFIX: &str = "snapshot unavailable: ";

    pub const EVENT_LOOP_PREFIX: &str = "event loop: ";

    pub const NON_SEQUENTIAL_CSEQ: &str = "non-sequential cseq in push buffer";

    pub const GET_PUSHING_TRANSACTIONS_FAILED: &str = "failed to get pushing transactions";

    pub const SYNC_FAILED_PREFIX: &str = "sync failed: ";

    pub const SERVER_REJECTED_PREFIX: &str = "server rejected: ";

    pub const TIMED_OUT_PREFIX: &str = "connection timed out: ";

    pub const PROTOCOL_VIOLATION_PREFIX: &str = "protocol violation: ";

    pub const READONLY_VIOLATION: &str = "readonly client attempted write operation";

    pub const CREATE_FAILED_PREFIX: &str = "creation failed: ";

    pub const RESOURCE_NOT_FOUND_PREFIX: &str = "resource not found: ";

    pub const MISSING_SUBSCRIPTION_PREFIX: &str = "missing subscription: ";

    pub const SERVER_INTERNAL_ERROR_PREFIX: &str = "server internal error: ";

    pub const INVALID_GC_ACK: &str = "GC acknowledgement exceeds applied checkpoint";

    pub const SERVER_SEQUENCE_EXHAUSTED: &str = "server sequence exhausted";
    pub const INVALID_TRANSACTION: &str = "invalid transaction identity or client sequence";

    pub const INVALID_IDENTITY: &str = "invalid datatype identity";

    pub const INVALID_CHECKPOINT: &str = "checkpoint exceeds the server head";

    pub const HISTORY_PRUNED: &str = "requested server history has been pruned";

    pub const ALREADY_EXISTS: &str = "datatype already exists";

    pub const INVALID_CREATION: &str = "invalid creation DUID or type";

    pub const DISABLED_PUSH: &str = "disabled client attempted push";

    pub const DESTROY_WITH_DATA: &str =
        "deletion must not include transactions, a snapshot, or more pages";
    pub const INVALID_DESTROY_RESPONSE: &str = "invalid datatype deletion response";
    pub const RESOURCE_DELETED: &str =
        "datatype was deleted and unconfirmed local edits are discarded";

    pub const SUBSCRIBING_PUSH: &str = "cannot push transactions when subscribing";

    pub const INVALID_SUBSCRIPTION_CHECKPOINT: &str = "invalid subscription checkpoint";

    pub const EVENT_LOOP_STOPPED: &str = "event loop stopped";

    pub const RESUBSCRIBE_REQUIRES_SNAPSHOT: &str = "resubscription requires a snapshot";

    pub const SUBSCRIBE_WITH_TRANSACTIONS: &str = "cannot subscribe with transactions";

    pub const CREATION_REQUIRES_SUBSCRIPTION: &str =
        "creation retry requires an active subscription generation";

    pub const RETIRED_SUBSCRIPTION: &str = "retired subscription generation";

    pub const SUBSCRIPTION_GENERATION_MISMATCH: &str = "subscription generation mismatch";

    pub const UNBOUNDED_CHANNEL: &str = "unbounded";

    pub const BOUNDED_CHANNEL: &str = "bounded";

    pub const RESPONSE_IDENTITY_MISMATCH: &str = "response identity does not match the datatype";
    pub const UNEXPECTED_RESPONSE_SNAPSHOT: &str =
        "expected a snapshot only in a subscription response without remote transactions";
    pub const INVALID_REMOTE_TRANSACTION: &str = "invalid remote transaction in pull response";
    pub const REMOTE_TRANSACTION_COUNT_MISMATCH: &str =
        "remote transaction count does not match response checkpoint";

    pub fn invalid_response_checkpoint(
        new: impl Display,
        old: impl Display,
        sent_cseq: impl Display,
    ) -> String {
        format!("invalid response checkpoint {new}; previous {old}, sent cseq {sent_cseq}")
    }

    pub fn illegal_response_state(new: impl Display, old: impl Display) -> String {
        format!("illegal state from push-pull: received {new} for {old}")
    }

    pub fn event_channel_stopped(channel: impl Display, error: impl Debug) -> String {
        format!("{channel} channel error {error:?}; stopping event loop")
    }

    pub fn response_failed(error: impl Display) -> String {
        format!("failed to receive sync() response: {error}")
    }

    pub fn missing_active_subscription(cuid: impl Display) -> String {
        format!("client '{cuid}' has no active datatype subscription on this server")
    }

    pub fn resource_not_found(datatype_type: impl Display, resource_id: impl Display) -> String {
        format!("{datatype_type} '{resource_id}' does not exist")
    }

    pub fn resource_type_mismatch(
        resource_id: impl Display,
        pushed_type: impl Display,
        existing_type: impl Display,
    ) -> String {
        format!(
            "datatype type mismatch for '{resource_id}': requested {pushed_type}, existing {existing_type}"
        )
    }
}

pub(crate) mod snapshot {
    use std::fmt::Display;

    pub const ENCODE_PREFIX: &str = "snapshot encoding failed: ";
    pub const DECODE_PREFIX: &str = "snapshot decoding failed: ";
    pub const CAPABILITY: &str = "format or capability is unavailable";
    pub const INVALID_DATA: &str = "invalid state or snapshot data";
    pub const POLICY_LIMIT: &str = "input, payload, entry count, or Zstd window exceeds policy";
    pub const ALLOCATION_FAILED: &str = "memory allocation failed";

    pub const DESERIALIZE_PREFIX: &str = "deserialize: ";

    pub const UID_CONTEXT: &str = "uid";

    pub const INVALID_UTF8: &str = "not valid UTF-8";

    pub const INVALID_UID_DETAIL: &str = "invalid format";

    pub const INVALID_UID_FORMAT: &str =
        "invalid UID format: expected 16 ASCII letters, digits, '-' or '_'";

    pub const INVALID_SNAPSHOT_ENVELOPE: &str = "invalid subscription snapshot envelope";

    pub fn with_context(context: impl Display, message: impl Display) -> String {
        format!("{context}: {message}")
    }

    pub fn length_mismatch(expected: impl Display, actual: impl Display) -> String {
        format!("expected {expected} bytes, got {actual}")
    }
}

pub(crate) mod value {
    use std::fmt::Display;

    pub const CONVERSION_PREFIX: &str = "value conversion failed: ";

    pub const ENCODE: &str = "encode";

    pub const DECODE: &str = "decode";

    pub fn conversion(direction: impl Display, error: impl Display) -> String {
        format!("{direction}: {error}")
    }
}

pub(crate) mod observability {
    use std::fmt::Display;

    pub const ALREADY_INITIALIZED: &str = "observability is already initialized";

    pub const SHUT_DOWN: &str =
        "observability was shut down and cannot be initialized again in this process";

    pub const PARTIALLY_INITIALIZED: &str = "observability was only partially initialized and cannot be initialized again in this process";

    pub const SUBSCRIBER_PREFIX: &str = "failed to install the tracing subscriber: ";

    pub const EXPORTER_PREFIX: &str = "telemetry exporter error: ";

    pub const RECORDER_PREFIX: &str = "failed to install the metrics recorder: ";

    pub const INVALID_CONFIG_PREFIX: &str = "invalid configuration: ";

    pub fn tracer_shutdown_failed(error: impl Display) -> String {
        format!("tracer provider shutdown failed: {error}")
    }

    pub fn runtime_creation_failed(error: impl Display) -> String {
        format!("failed to create the runtime: {error}")
    }

    pub fn metrics_buckets_failed(metric: impl Display, error: impl Display) -> String {
        format!("failed to configure buckets for {metric}: {error}")
    }

    pub fn prometheus_exporter_failed(listen_addr: impl Display, error: impl Display) -> String {
        format!("failed to build the Prometheus exporter on {listen_addr}: {error}")
    }

    pub fn invalid_log_filter(filter: impl Display, error: impl Display) -> String {
        format!("invalid log filter '{filter}': {error}")
    }

    pub fn invalid_metrics_address(address: impl Display, error: impl Display) -> String {
        format!("invalid metrics_listen_addr '{address}': {error}")
    }

    pub fn missing_metrics_address(address: impl Display) -> String {
        format!("metrics_listen_addr '{address}' resolved to no address")
    }

    pub fn otlp_exporter_failed(endpoint: impl Display, error: impl Display) -> String {
        format!("failed to build the OTLP exporter for '{endpoint}': {error}")
    }
}

pub(crate) mod ffi {
    use std::fmt::Display;

    pub const LIST_LENGTH_MISMATCH: &str = "[E998] element lengths must sum to the data length";

    pub const NULL_CLIENT: &str = "[E998] client is null";

    pub const NULL_DATATYPE: &str = "[E998] datatype is null";

    pub const PANIC: &str = "[E999] Rust panic caught at the FFI boundary";

    pub fn null_argument(name: impl Display) -> String {
        format!("[E998] {name} is null")
    }

    pub fn invalid_utf8_argument(name: impl Display) -> String {
        format!("[E998] {name} is not valid UTF-8")
    }

    pub fn invalid_byte_length(name: impl Display) -> String {
        format!("[E998] {name} length exceeds the maximum buffer size")
    }

    pub fn wrong_handle_type(name: impl Display) -> String {
        format!("[E998] handle is not a {name}")
    }

    pub fn foreign_callback_aborted(code: impl Display) -> String {
        format!("aborted by foreign callback (code {code})")
    }

    pub fn unknown_log_format(value: impl Display) -> String {
        format!("unknown log_format {value} (expected 0=off, 1=json, 2=text)")
    }
}
