use std::{
    fmt::{Debug, Formatter},
    sync::Arc,
};

use derive_more::Display;

mod counter;
mod list;
mod map;
mod snapshot;
mod variable;

pub use counter::CounterIncreaseBody;
pub use list::{ListDeleteBody, ListInsertBody, ListUpdateBody};
pub use map::{MapPutBody, MapRemoveBody};
pub use snapshot::SnapshotBody;
pub use variable::VariableSetBody;

pub(crate) trait OperationBodyProperties {
    fn size(&self) -> u64;

    /// Whether this operation can create a tombstone, regardless of the current CRDT state.
    fn can_create_tombstone(&self) -> bool {
        false
    }
}

#[derive(Clone, Display, PartialEq, Eq)]
pub enum OperationBody {
    #[display("CounterIncrease{_0}")]
    CounterIncrease(CounterIncreaseBody),
    #[display("VariableSet{_0}")]
    VariableSet(VariableSetBody),
    #[display("MapPut{_0}")]
    MapPut(MapPutBody),
    #[display("MapRemove{_0}")]
    MapRemove(MapRemoveBody),
    #[display("ListInsert{_0}")]
    ListInsert(Arc<ListInsertBody>),
    #[display("ListUpdate{_0}")]
    ListUpdate(Arc<ListUpdateBody>),
    #[display("ListDelete{_0}")]
    ListDelete(Arc<ListDeleteBody>),
    #[display("Snapshot{_0}")]
    Snapshot(SnapshotBody),
}

impl Debug for OperationBody {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self}")
    }
}

impl OperationBodyProperties for OperationBody {
    fn size(&self) -> u64 {
        match self {
            OperationBody::CounterIncrease(body) => body.size(),
            OperationBody::VariableSet(body) => body.size(),
            OperationBody::ListInsert(body) => body.size(),
            OperationBody::ListUpdate(body) => body.size(),
            OperationBody::ListDelete(body) => body.size(),
            OperationBody::Snapshot(body) => body.size(),
            OperationBody::MapPut(body) => body.size(),
            OperationBody::MapRemove(body) => body.size(),
        }
    }

    fn can_create_tombstone(&self) -> bool {
        match self {
            OperationBody::CounterIncrease(body) => body.can_create_tombstone(),
            OperationBody::VariableSet(body) => body.can_create_tombstone(),
            OperationBody::ListInsert(body) => body.can_create_tombstone(),
            OperationBody::ListUpdate(body) => body.can_create_tombstone(),
            OperationBody::ListDelete(body) => body.can_create_tombstone(),
            OperationBody::Snapshot(body) => body.can_create_tombstone(),
            OperationBody::MapPut(body) => body.can_create_tombstone(),
            OperationBody::MapRemove(body) => body.can_create_tombstone(),
        }
    }
}
