pub mod counter_crdt;
mod crdt;
mod execution;
mod map_crdt;
mod snapshot;
mod timed_node;
mod variable_crdt;

pub(crate) use crdt::{Crdt, GarbageCollect};
pub(crate) use execution::{LocalOperationOutcome, RollbackAction};
pub(crate) use map_crdt::MapCrdt;

#[derive(Clone, Copy)]
pub(crate) struct SnapshotHead {
    pub(super) sseq: u64,
    pub(super) lamport: u64,
}

#[cfg(test)]
mod tests;
