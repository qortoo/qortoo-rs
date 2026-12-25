mod arena_index;
pub mod counter_crdt;
mod crdt;
mod execution;
mod garbage_collector;
mod list_arena;
mod list_crdt;
mod map_crdt;
mod sequence_b_plus_tree;
mod snapshot;
mod timed_node;
mod variable_crdt;

pub(crate) use crdt::{Crdt, GarbageCollect};
pub(crate) use execution::{LocalOperationOutcome, OperationExecutor, RollbackAction};
pub(crate) use list_crdt::ListCrdt;
pub(crate) use map_crdt::MapCrdt;

#[derive(Clone, Copy)]
pub(crate) struct SnapshotHead {
    pub(super) sseq: u64,
    pub(super) lamport: u64,
}

#[cfg(test)]
mod tests;
