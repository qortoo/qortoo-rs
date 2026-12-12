use thiserror::Error;

use crate::{
    DatatypeError, ServerRejectReason,
    errors::messages::{client as client_msg, sync as msg},
};

/// Errors related to connectivity operations.
///
/// # Equality
/// Two `ConnectivityError` values are considered equal if they have the same
/// variant and message content.
#[non_exhaustive]
#[derive(Debug, Error, PartialEq, Eq, Clone)]
pub enum ConnectivityError {
    /// The connectivity backend did not respond within the expected time.
    ///
    /// This is a transient error. The event loop will retry with exponential backoff.
    #[error("{prefix}{_0}", prefix = msg::TIMED_OUT_PREFIX)]
    TimedOut(String),
    /// The backend refused registration for a deleted datatype.
    #[error("{}", msg::RESOURCE_DELETED)]
    ResourceDeleted,
    /// The client identity has not opened the collection.
    #[error("{}", client_msg::CLIENT_NOT_OPEN)]
    ClientNotOpen,
}

impl ConnectivityError {
    pub(crate) fn to_datatype_error(&self) -> DatatypeError {
        match self {
            ConnectivityError::TimedOut(_) => DatatypeError::SyncFailed(self.to_string()),
            ConnectivityError::ResourceDeleted => {
                DatatypeError::ServerRejected(ServerRejectReason::ResourceDeleted)
            }
            ConnectivityError::ClientNotOpen => DatatypeError::ServerRejected(
                ServerRejectReason::ProtocolViolation(self.to_string()),
            ),
        }
    }
}
