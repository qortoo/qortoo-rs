pub mod builder;
pub mod common;
mod core;
pub mod counter;
mod crdts;
pub(crate) use crdts::{Crdt, GarbageCollect, OperationExecutor};
pub mod datatype;
pub mod datatype_set;
mod effects;
pub mod event_loop;
pub mod handler;
pub mod list;
pub mod map;
mod mutable;
pub mod option;
pub mod pull_handler;
pub mod push_buffer;
mod target;
#[cfg(test)]
mod tests;
mod transactional;
mod tx_record;
pub mod variable;
pub mod wired;
#[cfg(test)]
pub mod wired_interceptor;

#[derive(Debug, PartialEq, Eq)]
enum NextSyncAction {
    Continue,
    Finish,
}
