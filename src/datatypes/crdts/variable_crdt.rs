use std::fmt::{Debug, Display, Formatter};

use crate::{
    DatatypeError, QValue,
    datatypes::{
        common::ReturnType,
        crdts::{LocalOperationOutcome, OperationExecutor},
    },
    errors::{datatypes::InternalReason, messages::datatype as datatype_msg},
    types::{operation_context::OperationContext, timestamp::Timestamp},
};

pub(super) const INITIAL_VALUE: &[u8] = b"null";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum VariableSetOutcome {
    Applied { previous: VariableCrdt },
    Unchanged,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum VariableRollbackAction {
    Restore { previous: VariableCrdt },
}

#[derive(PartialEq, Eq)]
pub struct VariableCrdt {
    value: QValue,
    ts: Timestamp,
}

impl Default for VariableCrdt {
    fn default() -> Self {
        Self::new(
            INITIAL_VALUE.try_into().expect("null is valid JSON"),
            &Timestamp::initial(),
        )
    }
}

impl VariableCrdt {
    pub(super) fn new(value: QValue, ts: &Timestamp) -> Self {
        Self {
            value,
            ts: ts.clone(),
        }
    }

    pub(super) fn validate_state(&self) -> Option<&str> {
        if self.ts.lamport() > 0 || (self.ts.is_initial() && self.value() == INITIAL_VALUE) {
            return Some(self.value.as_str());
        }
        None
    }

    pub(crate) fn value(&self) -> &[u8] {
        &self.value
    }

    /// Returns the winning JSON payload as a shared handle, so a reader can drop the
    /// datatype lock before decoding without copying the payload bytes.
    pub(crate) fn shared_value(&self) -> QValue {
        self.value.clone()
    }

    pub(crate) fn timestamp(&self) -> &Timestamp {
        &self.ts
    }

    pub(super) fn apply_set(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<VariableSetOutcome, DatatypeError> {
        let value = context.variable_input()?;
        if !context.should_apply_lww(self.timestamp(), Some(self.value()), Some(value))? {
            return Ok(VariableSetOutcome::Unchanged);
        }
        let previous = std::mem::replace(
            self,
            Self {
                value: value.clone(),
                ts: context.timestamp().clone(),
            },
        );
        Ok(VariableSetOutcome::Applied { previous })
    }
}

impl OperationExecutor for VariableCrdt {
    type Rollback = VariableRollbackAction;

    fn apply_local(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<LocalOperationOutcome<Self::Rollback>, DatatypeError> {
        let VariableSetOutcome::Applied { previous } = self.apply_set(context)? else {
            return Err(InternalReason::ExecuteOperation(
                datatype_msg::LOCAL_TIMESTAMP_NOT_ADVANCED.to_owned(),
            )
            .into_error());
        };
        let previous_value = previous.value.clone();

        Ok(LocalOperationOutcome::new(
            ReturnType::Variable(previous_value),
            VariableRollbackAction::Restore { previous },
        ))
    }

    fn apply_remote(
        &mut self,
        context: &OperationContext<'_>,
    ) -> Result<Option<Self::Rollback>, DatatypeError> {
        let action = match self.apply_set(context)? {
            VariableSetOutcome::Applied { previous } => {
                Some(VariableRollbackAction::Restore { previous })
            }
            VariableSetOutcome::Unchanged => None,
        };
        Ok(action)
    }

    fn apply_rollback(&mut self, action: Self::Rollback) -> Result<(), DatatypeError> {
        match action {
            VariableRollbackAction::Restore { previous } => {
                *self = previous;
                Ok(())
            }
        }
    }
}

impl Debug for VariableCrdt {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VariableCrdt")
            .field("value_size", &self.value.len())
            .field("timestamp", &self.ts)
            .finish()
    }
}

impl Display for VariableCrdt {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "(size:{}, timestamp:{})",
            self.value().len(),
            self.timestamp()
        )
    }
}
