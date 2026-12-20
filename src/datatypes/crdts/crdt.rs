use std::sync::Arc;

use derive_more::Display;

use super::{
    counter_crdt::CounterCrdt,
    execution::{LocalOperationOutcome, OperationExecutor, RollbackAction},
    list_crdt::ListCrdt,
    map_crdt::MapCrdt,
    snapshot::SnapshotCodec,
    variable_crdt::VariableCrdt,
};
use crate::{
    DataType, DatatypeError, SnapshotCompression, SnapshotLimits, SnapshotWriteOptions,
    errors::{datatypes::InternalReason, messages::datatype as msg},
    operations::transaction::Transaction,
    types::operation_context::OperationContext,
};

/// Datatype-specific approval and reclamation of tombstones.
pub(crate) trait GarbageCollect {
    /// Records each accepted transaction’s server sequence on its still-current local tombstones.
    fn acknowledge_local_tombstones(
        &mut self,
        transactions: impl Iterator<Item = (Arc<Transaction>, u64)>,
    );

    /// Reclaims eligible tombstones with an accepted sequence at or below the safe boundary.
    fn collect_tombstones(&mut self, safe_sseq: u64);
}

#[derive(Debug, Display)]
pub enum Crdt {
    Counter(CounterCrdt),
    Variable(VariableCrdt),
    Map(MapCrdt),
    List(ListCrdt),
}

/// Records changes to a borrowed CRDT for the duration of one remote batch.
pub(crate) struct RemoteBatch<'a> {
    crdt: &'a mut Crdt,
    rollback_actions: Vec<RollbackAction>,
}

impl RemoteBatch<'_> {
    pub(crate) fn crdt(&self) -> &Crdt {
        self.crdt
    }

    pub(crate) fn apply_transaction(
        &mut self,
        tx: &Transaction,
        lamport: &mut u64,
    ) -> Result<(), DatatypeError> {
        self.crdt
            .apply_remote_operations(tx, lamport, |action| self.rollback_actions.push(action))
    }

    fn rollback(self) {
        for action in self.rollback_actions.into_iter().rev() {
            self.crdt
                .apply_rollback(action)
                .expect("reversing a recorded change restores a previously valid CRDT state");
        }
    }
}

impl Crdt {
    pub(crate) fn logical_state_bytes(&self) -> u64 {
        match self {
            Self::Counter(_) => size_of::<i64>() as u64,
            Self::Variable(variable) => variable.value().len() as u64,
            Self::Map(map) => map.logical_state_bytes(),
            Self::List(list) => list.logical_state_bytes(),
        }
    }

    pub fn new(r#type: DataType) -> Self {
        match r#type {
            DataType::Counter => Crdt::Counter(CounterCrdt::default()),
            DataType::Variable => Crdt::Variable(VariableCrdt::default()),
            DataType::Map => Crdt::Map(MapCrdt::default()),
            DataType::List => Crdt::List(ListCrdt::default()),
        }
    }

    pub fn as_counter(&self) -> Option<&CounterCrdt> {
        match self {
            Self::Counter(counter) => Some(counter),
            _ => None,
        }
    }

    pub fn as_variable(&self) -> Option<&VariableCrdt> {
        match self {
            Self::Variable(variable) => Some(variable),
            _ => None,
        }
    }

    pub fn as_map(&self) -> Option<&MapCrdt> {
        match self {
            Self::Map(map) => Some(map),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&ListCrdt> {
        match self {
            Self::List(list) => Some(list),
            _ => None,
        }
    }

    /// Restores the CRDT if the batch returns an error. Callers stage their own metadata,
    /// including the clock passed to each remote transaction.
    pub(crate) fn with_remote_batch<T, E>(
        &mut self,
        apply: impl FnOnce(&mut RemoteBatch<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut batch = RemoteBatch {
            crdt: self,
            rollback_actions: Vec::new(),
        };
        let result = apply(&mut batch);
        if result.is_err() {
            batch.rollback();
        }
        result
    }

    /// List operations may reference IDs introduced earlier in the same transaction.
    /// Publish them and the clock together. Other datatypes retain their existing
    /// per-operation progress on failure. Server pushes already stage a whole batch.
    pub(crate) fn apply_remote_transaction(
        &mut self,
        tx: &Transaction,
        lamport: &mut u64,
    ) -> Result<(), DatatypeError> {
        if !matches!(self, Self::List(_)) {
            return self.apply_remote_operations(tx, lamport, |_| {});
        }
        let mut next = *lamport;
        self.with_remote_batch(|batch| batch.apply_transaction(tx, &mut next))?;
        *lamport = next;
        Ok(())
    }

    fn apply_remote_operations(
        &mut self,
        tx: &Transaction,
        lamport: &mut u64,
        mut record_rollback: impl FnMut(RollbackAction),
    ) -> Result<(), DatatypeError> {
        for op in tx.iter() {
            let context = OperationContext::try_new(op, &tx.cuid, Some(tx.sseq))?;
            if let Some(action) = self.apply_remote(&context)? {
                record_rollback(action);
            }
            *lamport = (*lamport).max(op.lamport);
        }
        Ok(())
    }

    pub(crate) fn encode_snapshot(
        &self,
        options: SnapshotWriteOptions,
        limits: SnapshotLimits,
    ) -> Result<Box<[u8]>, DatatypeError> {
        match self {
            Self::Counter(counter) => counter.encode_snapshot(
                SnapshotWriteOptions {
                    compression: SnapshotCompression::None,
                    ..options
                },
                limits,
            ),
            Self::Variable(variable) => variable.encode_snapshot(options, limits),
            Self::Map(map) => map.encode_snapshot(options, limits),
            Self::List(list) => list.encode_snapshot(options, limits),
        }
        .map_err(DatatypeError::SnapshotEncode)
    }

    /// Replaces the current state after the snapshot has been fully decoded and validated.
    pub(crate) fn restore_snapshot(
        &mut self,
        serialized: &[u8],
        limits: SnapshotLimits,
        head: Option<super::SnapshotHead>,
    ) -> Result<(), DatatypeError> {
        let candidate = match self {
            Self::Counter(_) => {
                CounterCrdt::decode_snapshot(serialized, limits, head).map(Self::Counter)
            }
            Self::Variable(_) => {
                VariableCrdt::decode_snapshot(serialized, limits, head).map(Self::Variable)
            }
            Self::Map(_) => MapCrdt::decode_snapshot(serialized, limits, head).map(Self::Map),
            Self::List(_) => ListCrdt::decode_snapshot(serialized, limits, head).map(Self::List),
        }
        .map_err(DatatypeError::SnapshotDecode)?;
        *self = candidate;
        Ok(())
    }
}

impl OperationExecutor for Crdt {
    type Rollback = RollbackAction;

    fn apply_local(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<LocalOperationOutcome<Self::Rollback>, DatatypeError> {
        Ok(match self {
            Self::Counter(counter) => counter
                .apply_local(context)?
                .map_rollback(RollbackAction::Counter),
            Self::Variable(variable) => variable
                .apply_local(context)?
                .map_rollback(RollbackAction::Variable),
            Self::Map(map) => map.apply_local(context)?.map_rollback(RollbackAction::Map),
            Self::List(list) => list
                .apply_local(context)?
                .map_rollback(RollbackAction::List),
        })
    }

    fn apply_remote(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<Option<Self::Rollback>, DatatypeError> {
        Ok(match self {
            Self::Counter(counter) => counter.apply_remote(context)?.map(RollbackAction::Counter),
            Self::Variable(variable) => variable
                .apply_remote(context)?
                .map(RollbackAction::Variable),
            Self::Map(map) => map.apply_remote(context)?.map(RollbackAction::Map),
            Self::List(list) => list.apply_remote(context)?.map(RollbackAction::List),
        })
    }

    fn apply_rollback(&mut self, action: Self::Rollback) -> Result<(), DatatypeError> {
        match (self, action) {
            (Self::Counter(counter), RollbackAction::Counter(action)) => {
                counter.apply_rollback(action)
            }
            (Self::Variable(variable), RollbackAction::Variable(action)) => {
                variable.apply_rollback(action)
            }
            (Self::Map(map), RollbackAction::Map(action)) => map.apply_rollback(action),
            (Self::List(list), RollbackAction::List(action)) => list.apply_rollback(action),
            _ => Err(
                InternalReason::ExecuteOperation(msg::ROLLBACK_ACTION_MISMATCH.to_owned())
                    .into_error(),
            ),
        }
    }
}

impl GarbageCollect for Crdt {
    fn acknowledge_local_tombstones(
        &mut self,
        transactions: impl Iterator<Item = (Arc<Transaction>, u64)>,
    ) {
        match self {
            Self::Map(map) => map.acknowledge_local_tombstones(transactions),
            // Retain List predecessors until List GC is enabled.
            Self::Counter(_) | Self::Variable(_) | Self::List(_) => {}
        }
    }

    fn collect_tombstones(&mut self, safe_sseq: u64) {
        match self {
            Self::Map(map) => map.collect_tombstones(safe_sseq),
            // Retain List predecessors until List GC is enabled.
            Self::Counter(_) | Self::Variable(_) | Self::List(_) => {}
        }
    }
}
