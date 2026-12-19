use super::{
    counter_crdt::CounterRollbackAction, list_crdt::ListRollbackAction,
    map_crdt::MapRollbackAction, variable_crdt::VariableRollbackAction,
};
use crate::{
    DatatypeError, datatypes::common::ReturnType, types::operation_context::OperationContext,
};

/// Executes one operation. Each implementation produces and consumes its own
/// rollback action type. Only the Crdt dispatcher wraps it for the transaction log.
pub(crate) trait OperationExecutor {
    type Rollback;

    fn apply_local(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<LocalOperationOutcome<Self::Rollback>, DatatypeError>;

    /// An unchanged state needs no rollback action.
    fn apply_remote(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<Option<Self::Rollback>, DatatypeError>;

    /// Restores the state preceding one operation. The caller orders the actions.
    fn apply_rollback(&mut self, action: Self::Rollback) -> Result<(), DatatypeError>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RollbackAction {
    Counter(CounterRollbackAction),
    Variable(VariableRollbackAction),
    Map(MapRollbackAction),
    List(ListRollbackAction),
}

#[derive(Debug)]
pub(crate) enum LocalOperationOutcome<R> {
    Applied {
        return_value: ReturnType,
        rollback_action: R,
    },
    NoOp {
        return_value: ReturnType,
    },
}

impl<R> LocalOperationOutcome<R> {
    pub(crate) fn new(return_value: ReturnType, rollback_action: R) -> Self {
        Self::Applied {
            return_value,
            rollback_action,
        }
    }

    pub(super) fn map_rollback<V>(self, wrap: impl FnOnce(R) -> V) -> LocalOperationOutcome<V> {
        match self {
            Self::Applied {
                return_value,
                rollback_action,
            } => LocalOperationOutcome::new(return_value, wrap(rollback_action)),
            Self::NoOp { return_value } => LocalOperationOutcome::NoOp { return_value },
        }
    }

    #[cfg(test)]
    pub(crate) fn into_parts(self) -> (ReturnType, R) {
        let Self::Applied {
            return_value,
            rollback_action,
        } = self
        else {
            panic!("expected an applied operation");
        };
        (return_value, rollback_action)
    }
}
