use std::sync::Arc;

use tracing::{instrument, warn};

use crate::{
    DatatypeError, DatatypeState, ServerRejectReason,
    datatypes::{GarbageCollect, NextSyncAction, mutable::MutableDatatype},
    errors::{
        datatypes::{DatatypeErrorWithAction, RecoveryAction},
        messages::sync as msg,
        push_pull::PushPullError,
    },
    observability::trace::add_span_event,
    operations::transaction::Transaction,
    types::push_pull_pack::PushPullPack,
};

pub(super) struct PullHandler<'a> {
    pushed_ppp: &'a PushPullPack,
    pulled_ppp: &'a PushPullPack,
    mutable: &'a mut MutableDatatype,
    old_state: DatatypeState,
    old_sseq: u64,
    skip: usize,
    continue_sync: bool,
}

impl<'a> PullHandler<'a> {
    pub(super) fn new(
        pushed_ppp: &'a PushPullPack,
        pulled_ppp: &'a PushPullPack,
        mutable: &'a mut MutableDatatype,
    ) -> Self {
        let old_state = mutable.get_state();
        Self {
            old_sseq: mutable.checkpoint.sseq,
            continue_sync: pushed_ppp.has_more || pulled_ppp.has_more,
            pushed_ppp,
            pulled_ppp,
            mutable,
            old_state,
            skip: 0,
        }
    }

    #[instrument(skip_all, name = "applyPull")]
    pub(super) fn apply(&mut self) -> Result<NextSyncAction, DatatypeErrorWithAction> {
        if let Some(action) = self.prepare_response()? {
            return Ok(action);
        }
        if let Some(error) = self.pulled_ppp.error.as_ref() {
            return Err(self.handle_server_error(error));
        }
        self.apply_success_response()
    }

    fn prepare_response(&mut self) -> Result<Option<NextSyncAction>, DatatypeErrorWithAction> {
        let pulled = self.pulled_ppp;
        if self.old_state == DatatypeState::Destroying {
            if self.pushed_ppp.state != DatatypeState::Destroying {
                // Deletion was requested while the previous sync was in flight.
                return Ok(Some(NextSyncAction::Continue));
            }
            self.validate_destroy_response()?;
            return Ok(None);
        }

        // A delayed response from a retired generation must not trigger recovery or apply data.
        if pulled.sub_gen != self.mutable.sub_gen {
            warn!(
                resource_id = %pulled.resource_id(),
                received_sub_gen = pulled.sub_gen,
                current_sub_gen = self.mutable.sub_gen,
                "ignore push-pull response: subscription generation mismatch"
            );
            return Ok(Some(NextSyncAction::Finish));
        }

        match pulled.error.as_ref() {
            Some(PushPullError::ResourceDeleted)
                if !pulled.matches_identity(&self.mutable.attr, false) =>
            {
                return Ok(Some(NextSyncAction::Finish));
            }
            Some(_) => {}
            None => self.validate_sync_success()?,
        }
        Ok(None)
    }

    fn validate_destroy_response(&self) -> Result<(), DatatypeErrorWithAction> {
        let pulled = self.pulled_ppp;
        let valid_state = matches!(
            (&pulled.error, pulled.state),
            (_, DatatypeState::Disabled)
                | (
                    Some(PushPullError::ReadonlyViolation | PushPullError::ProtocolViolation(_)),
                    DatatypeState::Subscribed
                )
        );
        if pulled.sub_gen != self.pushed_ppp.sub_gen
            || pulled.has_sync_data()
            || !pulled.matches_identity(&self.mutable.attr, false)
            || !valid_state
        {
            return Err(DatatypeError::SyncFailed(msg::INVALID_DESTROY_RESPONSE.into()).mapping());
        }
        Ok(())
    }

    fn apply_success_response(&mut self) -> Result<NextSyncAction, DatatypeErrorWithAction> {
        if self.old_state == DatatypeState::Destroying {
            self.mutable.disable();
            return Ok(NextSyncAction::Finish);
        }

        if self.is_subscribe_response() {
            self.apply_subscribe_response()?;
        }
        self.execute_transactions()?;
        self.mutable
            .checkpoint
            .check_with(&self.pulled_ppp.checkpoint);

        let pushed_sseqs = self.pushed_sseqs();
        self.mutable
            .finish_pull(pushed_sseqs, self.pulled_ppp.state);
        // Later pages may still contain older writes accepted before the boundary was issued.
        if self.pulled_ppp.state == DatatypeState::Subscribed && !self.pulled_ppp.has_more {
            self.mutable
                .crdt
                .collect_tombstones(self.pulled_ppp.sseq_gc_safe);
        }
        Ok(if self.continue_sync {
            NextSyncAction::Continue
        } else {
            NextSyncAction::Finish
        })
    }

    fn new_pulled_transactions(&self) -> &'a [Arc<Transaction>] {
        // Skip remote transactions already applied before this page.
        &self.pulled_ppp.transactions[self.skip..]
    }

    /// Yields sseqs for this client's pushed transactions newly acknowledged by this Pull history page.
    fn pushed_sseqs(&self) -> impl Iterator<Item = u64> + use<'a> {
        // Snapshots provide no per-transaction sseqs, so keep the range empty.
        let end_sseq = if self.pulled_ppp.has_snapshot() {
            self.old_sseq
        } else {
            self.pulled_ppp.checkpoint.sseq
        };
        let mut new_pulled_txs = self.new_pulled_transactions().iter().peekable();

        // Visit each new sseq through end_sseq, consuming remote matches in order.
        // The validated page lists every remote write, so the gaps are local.
        // For example, if sseq advances from 10 to 16 and remote writes are
        // [12, 13, 15], the local writes are [11, 14, 16].
        (self.old_sseq..=end_sseq).skip(1).filter(move |sseq| {
            new_pulled_txs
                .next_if(|pulled_tx| pulled_tx.sseq == *sseq)
                .is_none()
        })
    }

    fn handle_server_error(&mut self, error: &PushPullError) -> DatatypeErrorWithAction {
        let mut error_with_action = error.to_datatype_error().mapping();
        if self.old_state == DatatypeState::Destroying {
            if self.pulled_ppp.state == DatatypeState::Subscribed {
                self.mutable.set_state(DatatypeState::Subscribed);
                error_with_action.recovery = RecoveryAction::NotifyOnly;
            } else if error_with_action.recovery == RecoveryAction::Resubscribe {
                error_with_action.recovery = RecoveryAction::Disable;
            }
            return error_with_action;
        }

        // The deletion error and Disabled transition must dispatch together so
        // the final handle stays alive through both callbacks.
        if matches!(error, PushPullError::ResourceDeleted) {
            return error_with_action;
        }
        let preserve_state = matches!(
            error_with_action.error,
            DatatypeError::CollectionPolicyViolation(_)
        ) || matches!(
            error_with_action.recovery,
            RecoveryAction::Resubscribe | RecoveryAction::ResubscribeWithBackOff
        );
        if !preserve_state {
            self.mutable.set_state(self.pulled_ppp.state);
        }
        error_with_action
    }

    fn validate_sync_success(&mut self) -> Result<(), DatatypeErrorWithAction> {
        self.skip = self
            .pulled_ppp
            .validate_pull_response(
                &self.mutable.attr,
                self.old_state,
                &self.mutable.checkpoint,
                // Writes buffered during this exchange cannot be acknowledged by its response.
                self.pushed_ppp.checkpoint.cseq,
                self.continue_sync,
            )
            .map_err(|error| error.to_datatype_error().mapping())?;

        let new_state = self.pulled_ppp.state;
        let expected = match self.old_state {
            DatatypeState::Creating
            | DatatypeState::Subscribing
            | DatatypeState::SubscribingOrCreating
            | DatatypeState::Subscribed => Some(DatatypeState::Subscribed),
            DatatypeState::Unsubscribing if self.continue_sync => {
                Some(DatatypeState::Unsubscribing)
            }
            DatatypeState::Unsubscribing => Some(DatatypeState::Disabled),
            DatatypeState::Destroying | DatatypeState::Disabled => None,
        };
        if Some(new_state) != expected {
            return Err(
                DatatypeError::ServerRejected(ServerRejectReason::ProtocolViolation(
                    msg::illegal_response_state(new_state, self.old_state),
                ))
                .mapping(),
            );
        }
        if new_state != self.old_state {
            add_span_event!("changeState", "old" => format!("{}", self.old_state), "new" => format!("{}", new_state));
        }
        Ok(())
    }

    fn is_subscribe_response(&self) -> bool {
        self.old_state == DatatypeState::Subscribing
            || (self.old_state == DatatypeState::SubscribingOrCreating
                && (self.mutable.needs_snapshot
                    || self.pulled_ppp.has_snapshot()
                    || self.pulled_ppp.duid != self.mutable.attr.get_duid()))
    }

    fn apply_subscribe_response(&mut self) -> Result<(), DatatypeErrorWithAction> {
        if self.mutable.needs_snapshot && !self.pulled_ppp.has_snapshot() {
            return Err(
                DatatypeError::ServerRejected(ServerRejectReason::ProtocolViolation(
                    msg::RESUBSCRIBE_REQUIRES_SNAPSHOT.into(),
                ))
                .mapping(),
            );
        }
        if let Some(snapshot_tx) = self.pulled_ppp.snapshot_transaction.as_deref() {
            self.mutable
                .apply_snapshot_transaction(snapshot_tx, &self.pulled_ppp.checkpoint)
                .map_err(|e| e.mapping())?;
        }
        self.mutable.attr.set_duid(self.pulled_ppp.duid.clone());
        Ok(())
    }

    fn execute_transactions(&mut self) -> Result<(), DatatypeErrorWithAction> {
        for pulled_tx in self.new_pulled_transactions() {
            self.mutable
                .execute_remote_transaction(pulled_tx)
                .map_err(|e| e.mapping())?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/pull_handler.rs"]
mod tests;
