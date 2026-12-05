use std::sync::Arc;

use derive_more::Display;

use super::{
    counter_crdt::CounterCrdt,
    execution::{LocalOperationOutcome, RollbackAction},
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

    pub(crate) fn execute_remote_transaction(
        &mut self,
        tx: &Transaction,
        lamport: &mut u64,
    ) -> Result<(), DatatypeError> {
        self.crdt
            .apply_remote_transaction(tx, lamport, |action| self.rollback_actions.push(action))
    }

    fn rollback(self) {
        for action in self.rollback_actions.into_iter().rev() {
            self.crdt
                .apply_rollback_action(action)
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
        }
    }

    pub fn new(r#type: DataType) -> Self {
        match r#type {
            DataType::Counter => Crdt::Counter(CounterCrdt::default()),
            DataType::Variable => Crdt::Variable(VariableCrdt::default()),
            DataType::Map => Crdt::Map(MapCrdt::default()),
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

    pub(crate) fn execute_local_operation(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<LocalOperationOutcome, DatatypeError> {
        match self {
            Crdt::Counter(c) => c.execute_local_operation(context),
            Crdt::Variable(v) => v.execute_local_operation(context),
            Crdt::Map(m) => m.execute_local_operation(context),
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

    /// Applies operations in order and advances the supplied clock after each success.
    /// On error, earlier operations and their clock updates remain applied.
    pub(crate) fn execute_remote_transaction(
        &mut self,
        tx: &Transaction,
        lamport: &mut u64,
    ) -> Result<(), DatatypeError> {
        self.apply_remote_transaction(tx, lamport, |_| {})
    }

    fn apply_remote_transaction(
        &mut self,
        tx: &Transaction,
        lamport: &mut u64,
        mut record: impl FnMut(RollbackAction),
    ) -> Result<(), DatatypeError> {
        for op in tx.iter() {
            let context = OperationContext::try_new(op, &tx.cuid, Some(tx.sseq))?;
            if let Some(action) = self.execute_remote_operation(&context)? {
                record(action);
            }
            *lamport = (*lamport).max(op.lamport);
        }
        Ok(())
    }

    pub(crate) fn execute_remote_operation(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<Option<RollbackAction>, DatatypeError> {
        match self {
            Crdt::Counter(c) => c.execute_remote_operation(context),
            Crdt::Variable(v) => v.execute_remote_operation(context),
            Crdt::Map(m) => m.execute_remote_operation(context),
        }
    }

    pub(crate) fn apply_rollback_action(
        &mut self,
        action: RollbackAction,
    ) -> Result<(), DatatypeError> {
        match (self, action) {
            (Crdt::Counter(c), RollbackAction::Counter(action)) => c.apply_rollback_action(action),
            (Crdt::Variable(v), RollbackAction::Variable(action)) => {
                v.apply_rollback_action(action)
            }
            (Crdt::Map(m), RollbackAction::Map(action)) => m.apply_rollback_action(action),
            _ => Err(
                InternalReason::ExecuteOperation(msg::ROLLBACK_ACTION_MISMATCH.to_owned())
                    .into_error(),
            ),
        }
    }

    pub(crate) fn serialize(
        &self,
        options: SnapshotWriteOptions,
        limits: SnapshotLimits,
    ) -> Result<Box<[u8]>, DatatypeError> {
        match self {
            Self::Counter(c) => c.encode_snapshot(
                SnapshotWriteOptions {
                    compression: SnapshotCompression::None,
                    ..options
                },
                limits,
            ),
            Self::Variable(v) => v.encode_snapshot(options, limits),
            Self::Map(m) => m.encode_snapshot(options, limits),
        }
        .map_err(DatatypeError::SnapshotEncode)
    }

    /// Replaces the current state after the snapshot has been fully decoded and validated.
    pub(crate) fn deserialize(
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
        }
        .map_err(DatatypeError::SnapshotDecode)?;
        *self = candidate;
        Ok(())
    }
}

impl GarbageCollect for Crdt {
    fn acknowledge_local_tombstones(
        &mut self,
        transactions: impl Iterator<Item = (Arc<Transaction>, u64)>,
    ) {
        match self {
            Self::Map(map) => map.acknowledge_local_tombstones(transactions),
            Self::Counter(_) | Self::Variable(_) => {}
        }
    }

    fn collect_tombstones(&mut self, safe_sseq: u64) {
        match self {
            Self::Map(map) => map.collect_tombstones(safe_sseq),
            Self::Counter(_) | Self::Variable(_) => {}
        }
    }
}
