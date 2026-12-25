use derive_more::Display;

use crate::{
    DatatypeError,
    datatypes::{
        common::ReturnType,
        crdts::{LocalOperationOutcome, OperationExecutor},
    },
    types::operation_context::OperationContext,
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CounterRollbackAction {
    Increase { delta: i64 },
}

#[derive(Debug, Default, Display)]
pub struct CounterCrdt {
    pub(super) value: i64,
}

impl CounterCrdt {
    pub fn increase_by(&mut self, delta: i64) -> i64 {
        self.value = self.value.wrapping_add(delta);
        self.value
    }

    pub fn value(&self) -> i64 {
        self.value
    }

    fn increase_rollback_action(delta: i64) -> CounterRollbackAction {
        CounterRollbackAction::Increase {
            delta: delta.wrapping_neg(),
        }
    }
}

impl OperationExecutor for CounterCrdt {
    type Rollback = CounterRollbackAction;

    fn apply_local(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<LocalOperationOutcome<Self::Rollback>, DatatypeError> {
        let delta = context.counter_input()?;
        let rollback_action = Self::increase_rollback_action(delta);
        let ret = self.increase_by(delta);
        Ok(LocalOperationOutcome::new(
            ReturnType::Counter(ret),
            rollback_action,
        ))
    }

    fn apply_remote(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<Option<Self::Rollback>, DatatypeError> {
        let delta = context.counter_input()?;
        self.increase_by(delta);
        Ok((delta != 0).then(|| Self::increase_rollback_action(delta)))
    }

    fn apply_rollback(&mut self, action: Self::Rollback) -> Result<(), DatatypeError> {
        match action {
            CounterRollbackAction::Increase { delta } => {
                self.increase_by(delta);
                Ok(())
            }
        }
    }
}
