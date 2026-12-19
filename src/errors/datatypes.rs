use std::fmt::Display;

use thiserror::Error;

use crate::errors::messages::{
    datatype as datatype_msg, snapshot as snapshot_msg, sync as sync_msg, value as value_msg,
};

/// Internal SDK error reason, used by the event loop for action routing.
///
/// Not exposed to users. Internal callers use this to construct `DatatypeError::Internal`
/// via `into_error()`.
#[derive(Debug, Error)]
pub(crate) enum InternalReason {
    /// An internal value could not be deserialized.
    ///
    /// When this occurs while decoding a snapshot, the codec reports an invalid payload.
    #[error("{prefix}{0}", prefix = snapshot_msg::DESERIALIZE_PREFIX)]
    Deserialize(String),
    /// A CRDT operation failed to execute.
    ///
    /// Routes:
    /// - remote: `execute_transactions()` → `mapping()` → `RecoveryAction::Disable`
    /// - local: returned directly to the user API caller (does not reach the event loop)
    #[error("{prefix}{0}", prefix = datatype_msg::EXECUTE_OPERATION_PREFIX)]
    ExecuteOperation(String),
    /// An event-loop channel operation failed.
    ///
    /// Routes:
    /// - `receive_event()` Err → `handle_error(_, RecoveryAction::Disable)` directly,
    ///   bypassing `mapping()` (the loop is stopping anyway)
    /// - send/response failures and stopped-loop rejections: returned directly to the
    ///   API caller (e.g., `sync()`), without event-loop routing
    #[error("{prefix}{0}", prefix = sync_msg::EVENT_LOOP_PREFIX)]
    EventLoop(String),
    /// Cseq was non-sequential in the push buffer.
    ///
    /// Routed at the enqueue site via [`InternalReason::mapping`] before the reason is
    /// erased into `DatatypeError::Internal`:
    /// `enqueue()` → `end_transaction()` → `RecoveryAction::RollbackTransaction`
    /// (the unbuffered transaction is rolled back and the datatype stays alive).
    #[error("{}", sync_msg::NON_SEQUENTIAL_CSEQ)]
    NonSequentialCseq,
    /// The push buffer could not provide the transactions to push (cseq out of range).
    ///
    /// Route: `create_push_pull_pack()` → `do_push_pull()` → `mapping()`
    /// → `RecoveryAction::Disable`.
    #[error("{}", sync_msg::GET_PUSHING_TRANSACTIONS_FAILED)]
    GetPushingTransactions,
}

impl InternalReason {
    /// Converts to `DatatypeError::Internal` with the formatted reason message.
    pub(crate) fn into_error(self) -> DatatypeError {
        DatatypeError::Internal(self.to_string())
    }

    /// Converts this reason into its recovery action.
    ///
    /// `into_error()` erases the reason into `DatatypeError::Internal(String)`, so a variant
    /// that needs a routing other than the `Internal` default (`RecoveryAction::Disable`) must
    /// be mapped here, at its creation site, before the erasure. All other variants delegate to
    /// [`DatatypeError::mapping`], which remains the single source of truth per error variant.
    pub(crate) fn mapping(self) -> DatatypeErrorWithAction {
        match self {
            InternalReason::NonSequentialCseq => {
                DatatypeErrorWithAction::new(self.into_error(), RecoveryAction::RollbackTransaction)
            }
            InternalReason::Deserialize(_)
            | InternalReason::ExecuteOperation(_)
            | InternalReason::EventLoop(_)
            | InternalReason::GetPushingTransactions => self.into_error().mapping(),
        }
    }
}

/// Constructs a deserialization error with a stable component context.
pub(crate) fn deserialize_error(context: &str, message: impl Display) -> DatatypeError {
    InternalReason::Deserialize(snapshot_msg::with_context(context, &message)).into_error()
}

/// Reason a server permanently rejected a datatype operation.
///
/// Carried by [`DatatypeError::ServerRejected`]. New lifecycle operations
/// (e.g., destroy, merge) add variants here without touching `DatatypeError` itself.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum ServerRejectReason {
    /// The server refused to create the datatype (e.g., already exists).
    CreateFailed(String),
    /// The requested resource does not exist or has an incompatible type.
    ResourceNotFound(String),
    /// The datatype was deleted, so the old subscription cannot recover.
    ResourceDeleted,
    /// The server-side subscription entry is missing (e.g., server restarted and lost state).
    MissingSubscription(String),
    /// The push violated the wire protocol (e.g., unexpected state transition, type mismatch).
    ProtocolViolation(String),
    /// The server cannot generate a snapshot with its configured writer.
    SnapshotUnavailable(String),
}

impl Display for ServerRejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (prefix, detail) = match self {
            Self::CreateFailed(detail) => (sync_msg::CREATE_FAILED_PREFIX, detail),
            Self::ResourceDeleted => return f.write_str(sync_msg::RESOURCE_DELETED),
            Self::ResourceNotFound(detail) => (sync_msg::RESOURCE_NOT_FOUND_PREFIX, detail),
            Self::MissingSubscription(detail) => (sync_msg::MISSING_SUBSCRIPTION_PREFIX, detail),
            Self::ProtocolViolation(detail) => (sync_msg::PROTOCOL_VIOLATION_PREFIX, detail),
            Self::SnapshotUnavailable(detail) => (sync_msg::SNAPSHOT_UNAVAILABLE_PREFIX, detail),
        };
        write!(f, "{prefix}{detail}")
    }
}

/// Why snapshot encoding or decoding failed.
///
/// Carried by [`DatatypeError::SnapshotEncode`] and [`DatatypeError::SnapshotDecode`].
/// Diagnostics use fixed catalog messages without exposing stored values or native errors.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SnapshotErrorReason {
    /// The source state, snapshot data, or codec input is invalid.
    #[error("{}", snapshot_msg::INVALID_DATA)]
    Invalid,
    /// The snapshot format or required build capability is unsupported.
    #[error("{}", snapshot_msg::CAPABILITY)]
    Unsupported,
    /// A snapshot size or Zstd window exceeds policy.
    #[error("{}", snapshot_msg::POLICY_LIMIT)]
    LimitExceeded,
    /// A fallible memory reservation or native allocation failed.
    #[error("{}", snapshot_msg::ALLOCATION_FAILED)]
    ResourceExhausted,
}

/// Errors that can occur while working with Qortoo datatypes.
///
/// This enum is shared across datatype implementations (e.g., `Counter`) to surface
/// recoverable failures to API callers. Each variant carries a short, human-readable
/// message describing the reason.
///
/// # Equality
/// Two `DatatypeError` values are considered equal if they are the **same variant**,
/// regardless of their message payload. See the custom `PartialEq` implementation.
///
#[non_exhaustive]
#[repr(i32)]
#[derive(Debug, Error, Clone)]
pub enum DatatypeError {
    /// Transaction execution failed.
    ///
    /// Returned when a closure passed to `transaction` returns an error or when the
    /// transactional context cannot be committed. The datatype state is left unchanged
    /// if a rollback succeeds.
    #[error("[E{code}] {prefix}{0}", code = self.code(), prefix = datatype_msg::TRANSACTION_FAILED_PREFIX)]
    TransactionFailed(String) = 201,
    /// An internal SDK error that is not caused by user code.
    ///
    /// The message describes the internal failure. This error is not user-actionable;
    /// please report it as a bug.
    #[error("[E{code}] {prefix}{0}", code = self.code(), prefix = datatype_msg::INTERNAL_PREFIX)]
    Internal(String) = 202,
    /// Access denied for a reason other than state or readonly flag (e.g., key not managed by this client).
    #[error("[E{code}] {prefix}{0}", code = self.code(), prefix = datatype_msg::DISALLOWED_PREFIX)]
    Disallowed(String) = 205,
    /// Write rejected because the datatype state does not allow writes.
    #[error("[E{code}] {prefix}{0}", code = self.code(), prefix = datatype_msg::NOT_WRITABLE_PREFIX)]
    NotWritable(String) = 206,
    /// Write rejected because the datatype is configured as readonly.
    #[error("[E{code}] {}", datatype_msg::READONLY_VIOLATION, code = self.code())]
    ReadonlyViolation = 207,

    /// A transient sync failure that warrants a retry with backoff.
    ///
    /// The connectivity backend failed to complete the push-pull exchange.
    /// The datatype state is not changed; the event loop will retry with exponential backoff.
    #[error("[E{code}] {prefix}{0}", code = self.code(), prefix = sync_msg::SYNC_FAILED_PREFIX)]
    SyncFailed(String) = 210,
    #[error("[E{code}] {}", datatype_msg::PUSH_BUFFER_EXCEEDED_MAX_MEM_SIZE, code = self.code())]
    PushBufferExceededMaxMemSize = 211,
    /// The server rejected the operation. Missing subscriptions trigger snapshot recovery;
    /// other reasons disable the datatype.
    #[error("[E{code}] {prefix}{0}", code = self.code(), prefix = sync_msg::SERVER_REJECTED_PREFIX)]
    ServerRejected(ServerRejectReason) = 213,
    /// A user value could not be converted to or from its stored JSON representation.
    ///
    /// Returned directly to the caller when JSON encoding, validation, or
    /// decoding fails. See the operation's documentation for the state after
    /// this error.
    #[error("[E{code}] {prefix}{0}", code = self.code(), prefix = value_msg::CONVERSION_PREFIX)]
    ValueConversion(String) = 214,
    /// A datatype operation received an invalid caller argument. Never routed to the event loop.
    #[error("[E{code}] {prefix}{0}", code = self.code(), prefix = datatype_msg::INVALID_ARGUMENT_PREFIX)]
    InvalidArgument(String) = 215,
    /// The CRDT state could not be encoded into a snapshot.
    #[error("[E{code}] {prefix}{0}", code = self.code(), prefix = snapshot_msg::ENCODE_PREFIX)]
    SnapshotEncode(SnapshotErrorReason) = 216,
    /// A snapshot could not be decoded into a valid CRDT state.
    #[error("[E{code}] {prefix}{0}", code = self.code(), prefix = snapshot_msg::DECODE_PREFIX)]
    SnapshotDecode(SnapshotErrorReason) = 217,
    /// A local write or server batch was rejected by the collection's write policy.
    #[error("[E{code}] {prefix}{0}", code = self.code(), prefix = datatype_msg::COLLECTION_POLICY_VIOLATION_PREFIX)]
    CollectionPolicyViolation(String) = 218,
}

impl DatatypeError {
    /// Returns the stable numeric diagnostic code shared with language bindings.
    ///
    /// Use this value for programmatic decisions rather than parsing the message.
    pub const fn code(&self) -> i32 {
        match self {
            Self::TransactionFailed(_) => 201,
            Self::Internal(_) => 202,
            Self::Disallowed(_) => 205,
            Self::NotWritable(_) => 206,
            Self::ReadonlyViolation => 207,
            Self::SyncFailed(_) => 210,
            Self::PushBufferExceededMaxMemSize => 211,
            Self::ServerRejected(_) => 213,
            Self::ValueConversion(_) => 214,
            Self::InvalidArgument(_) => 215,
            Self::SnapshotEncode(_) => 216,
            Self::SnapshotDecode(_) => 217,
            Self::CollectionPolicyViolation(_) => 218,
        }
    }

    /// Converts this error into its recovery action.
    ///
    /// This is the single source of truth for action routing. Variants handled here:
    /// - `SyncFailed` or a server `CollectionPolicyViolation` → `RetryWithBackOff`
    /// - `Internal`         — fatal SDK-internal fault → `Disable`
    ///   (reason-level overrides live in [`InternalReason::mapping`])
    /// - `ServerRejected(MissingSubscription)` — discard pending work and fetch a snapshot
    ///   → `Resubscribe`; other server rejections → `Disable`
    /// - `ReadonlyViolation`— server rejected a write from a readonly client → `Disable`
    /// - `PushBufferExceededMaxMemSize` — the transaction cannot be buffered
    ///   → `RollbackTransaction`
    ///
    /// Callers use creation-site routing for local commit failures.
    pub(crate) fn mapping(self) -> DatatypeErrorWithAction {
        match self {
            DatatypeError::SyncFailed(_) | DatatypeError::CollectionPolicyViolation(_) => {
                DatatypeErrorWithAction::new(self, RecoveryAction::RetryWithBackOff)
            }
            DatatypeError::ServerRejected(ServerRejectReason::MissingSubscription(_)) => {
                DatatypeErrorWithAction::new(self, RecoveryAction::Resubscribe)
            }
            DatatypeError::Internal(_)
            | DatatypeError::ServerRejected(_)
            | DatatypeError::ReadonlyViolation
            | DatatypeError::SnapshotEncode(_)
            | DatatypeError::SnapshotDecode(_) => {
                DatatypeErrorWithAction::new(self, RecoveryAction::Disable)
            }
            DatatypeError::PushBufferExceededMaxMemSize => {
                DatatypeErrorWithAction::new(self, RecoveryAction::RollbackTransaction)
            }
            // These variants are returned directly to API callers and are never routed through
            // the event loop. Reaching here indicates a misrouted error.
            DatatypeError::TransactionFailed(_)
            | DatatypeError::Disallowed(_)
            | DatatypeError::NotWritable(_)
            | DatatypeError::ValueConversion(_)
            | DatatypeError::InvalidArgument(_) => {
                unreachable!(
                    "variant {:?} must not be routed through DatatypeError::mapping()",
                    self
                )
            }
        }
    }
}

impl PartialEq for DatatypeError {
    fn eq(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

// Equality ignores reason payloads, matching the discriminant-only PartialEq implementation.
impl Eq for DatatypeError {}

/// How the SDK recovers from a routed datatype error.
///
/// Each variant is a self-consistent recovery policy: it bundles the event-loop scheduling
/// effect and the datatype-lifecycle side effect that must occur together. Contradictory
/// pairings of the two effects (e.g., disabling the datatype while keeping sync scheduled)
/// are unrepresentable by construction.
///
/// Consumers dispatch exhaustively:
/// - event-loop scheduling: `LoopMode` derivation in `event_loop.rs`
/// - datatype side effect: `MutableDatatype::apply_action()`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    /// Notify the `on_error` handler without applying a recovery transition.
    NotifyOnly,
    /// Transient failure: retry sync with exponential backoff; the datatype is untouched.
    RetryWithBackOff,
    /// Commit-time failure: roll back the pending transaction; sync is unaffected.
    ///
    /// Consumed on the user thread by `TransactionalDatatype::end_transaction()`;
    /// never routed through the event loop.
    RollbackTransaction,
    /// Rebuild the replica: reset local state and re-subscribe from a server snapshot
    /// in the current event-loop sync attempt.
    ///
    /// Missing subscriptions discard unpushed transactions and fetch a fresh snapshot.
    /// The event loop attempts recovery once before disabling a repeated missing subscription.
    Resubscribe,
    /// Same as [`RecoveryAction::Resubscribe`], but waits with exponential backoff first
    /// (e.g., the server is temporarily unavailable).
    ///
    /// Reserved: no producer yet. Carries the same data-loss warning as `Resubscribe`.
    ResubscribeWithBackOff,
    /// Permanent failure: stop syncing and disable the datatype; user intervention required.
    Disable,
}

#[derive(Debug)]
pub struct DatatypeErrorWithAction {
    pub error: DatatypeError,
    pub recovery: RecoveryAction,
}

impl DatatypeErrorWithAction {
    pub(crate) fn new(error: DatatypeError, recovery: RecoveryAction) -> Self {
        DatatypeErrorWithAction { error, recovery }
    }
}
