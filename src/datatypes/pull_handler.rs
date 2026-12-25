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
mod tests_push_handlers {
    use std::{sync::Arc, time::Duration};

    use rstest::rstest;
    use tracing::{info, instrument};

    use crate::{
        Client, DataType, Datatype, DatatypeState, SnapshotLimits,
        datatypes::{
            Crdt, NextSyncAction, OperationExecutor, common::new_attribute,
            mutable::MutableDatatype, pull_handler::PullHandler, push_buffer::PushBuffer,
        },
        operations::{Operation, transaction::Transaction},
        types::{
            checkpoint::CheckPoint, operation_context::OperationContext,
            push_pull_pack::PushPullPack, uid::Cuid,
        },
        utils::test_utils::{get_test_collection_name, get_test_func_name},
    };

    fn apply_pull(
        pulled: &PushPullPack,
        mutable: &mut MutableDatatype,
        sent_cseq: u64,
    ) -> Result<NextSyncAction, crate::errors::datatypes::DatatypeErrorWithAction> {
        let mut pushed =
            PushPullPack::with_sub_gen(&mutable.attr, mutable.get_state(), mutable.sub_gen);
        pushed.checkpoint.cseq = sent_cseq;
        PullHandler::new(&pushed, pulled, mutable).apply()
    }

    fn buffered_counter() -> MutableDatatype {
        let mut mutable = MutableDatatype::new(
            new_attribute!(DataType::Counter),
            DatatypeState::Subscribed,
            Default::default(),
        );
        for _ in 0..3 {
            mutable
                .execute_local_operation(Operation::new_counter_increase(1))
                .unwrap();
            mutable.end_transaction(None, true).unwrap();
        }
        mutable
    }

    fn response(mutable: &MutableDatatype, checkpoint: CheckPoint) -> PushPullPack {
        let mut response =
            PushPullPack::with_sub_gen(&mutable.attr, DatatypeState::Subscribed, mutable.sub_gen);
        response.checkpoint = checkpoint;
        response
    }

    #[rstest::rstest]
    #[case::success(false)]
    #[case::missing_subscription(true)]
    fn can_ignore_a_retired_generations_response(#[case] missing_subscription: bool) {
        let mut mutable = buffered_counter();
        let mut stale = response(&mutable, CheckPoint::new(3, 3));
        if missing_subscription {
            stale.error = Some(
                crate::errors::push_pull::PushPullError::MissingSubscription(
                    "old generation".into(),
                ),
            );
            stale.state = DatatypeState::Disabled;
        }
        mutable.apply_action(crate::errors::datatypes::RecoveryAction::Resubscribe);
        let generation = mutable.sub_gen;
        assert_eq!(
            apply_pull(&stale, &mut mutable, 3).unwrap(),
            NextSyncAction::Finish
        );
        assert_eq!(mutable.sub_gen, generation);
        assert_eq!(mutable.checkpoint, CheckPoint::default());
        assert_eq!(mutable.get_state(), DatatypeState::SubscribingOrCreating);
        assert!(mutable.needs_snapshot);
        assert!(mutable.push_buffer.is_empty());
    }

    #[test]
    fn can_reject_a_gc_boundary_beyond_the_response_checkpoint() {
        let mut mutable = buffered_counter();
        let mut accepted = response(&mutable, CheckPoint::new(3, 3));
        accepted.sseq_gc_safe = 2;
        apply_pull(&accepted, &mut mutable, 3).unwrap();
        assert_eq!(mutable.sseq_gc_ack, 3);
        let mut invalid = response(&mutable, CheckPoint::new(3, 3));
        invalid.sseq_gc_safe = 4;
        assert!(apply_pull(&invalid, &mut mutable, 3).is_err());
        assert_eq!(mutable.sseq_gc_ack, 3);
        assert_eq!(mutable.checkpoint, CheckPoint::new(3, 3));
        assert_eq!(mutable.crdt.as_counter().unwrap().value(), 3);
    }

    #[test]
    fn can_ignore_gc_boundaries_in_error_responses() {
        let mut mutable = buffered_counter();
        let mut failed = response(&mutable, CheckPoint::new(3, 3));
        failed.sseq_gc_safe = u64::MAX;
        failed.error =
            Some(crate::errors::push_pull::PushPullError::ServerInternalError("retry".into()));
        assert!(apply_pull(&failed, &mut mutable, 3).is_err());
        assert_eq!(mutable.sseq_gc_ack, 0);
        assert_eq!(mutable.checkpoint, CheckPoint::default());
        assert_eq!(mutable.push_buffer.iter().count(), 3);
    }

    #[test]
    fn can_reclaim_partial_and_duplicate_acknowledgements() {
        let mut mutable = buffered_counter();
        let weak: Vec<_> = mutable.push_buffer.iter().map(Arc::downgrade).collect();
        let tx_size = mutable.push_buffer.iter().next().unwrap().size();
        for acknowledged in [1, 1, 3, 3] {
            let response = response(&mutable, CheckPoint::new(acknowledged, acknowledged));
            apply_pull(&response, &mut mutable, 3).unwrap();
            assert_eq!(
                mutable.checkpoint,
                CheckPoint::new(acknowledged, acknowledged)
            );
            assert_eq!(mutable.push_buffer.mem_size, (3 - acknowledged) * tx_size);
            assert_eq!(mutable.sseq_gc_ack, if acknowledged == 3 { 3 } else { 0 });
            assert_eq!(
                mutable.push_buffer.first_cseq,
                if acknowledged == 3 { 0 } else { 2 }
            );
            assert_eq!(mutable.push_buffer.last_cseq, 3);
            let (retry, _) = mutable
                .push_buffer
                .get_pushing_transactions(acknowledged + 1, u64::MAX)
                .unwrap();
            assert_eq!(
                retry.iter().map(|tx| tx.cseq).collect::<Vec<_>>(),
                ((acknowledged + 1)..=3).collect::<Vec<_>>()
            );
            drop(retry);
            for (i, tx) in weak.iter().enumerate() {
                assert_eq!(tx.upgrade().is_none(), i < acknowledged as usize);
            }
        }
        assert_eq!(mutable.crdt.as_counter().unwrap().value(), 3);
        assert_eq!(mutable.op_id.cseq, 3);
        mutable
            .execute_local_operation(Operation::new_counter_increase(1))
            .unwrap();
        mutable.end_transaction(None, true).unwrap();
        assert_eq!(mutable.push_buffer.first_cseq, 4);
        assert_eq!(mutable.push_buffer.last_cseq, 4);
    }

    #[rstest]
    #[case(CheckPoint::new(4, 4), false)]
    #[case(CheckPoint::new(0, 1), false)]
    #[case(CheckPoint::new(2, 0), false)]
    #[case(CheckPoint::new(1, 2), false)]
    #[case(CheckPoint::new(1, 1), true)]
    fn can_reject_invalid_acknowledgements_without_reclaiming(
        #[case] checkpoint: CheckPoint,
        #[case] has_more: bool,
    ) {
        let mut mutable = buffered_counter();
        let first = response(&mutable, CheckPoint::new(1, 1));
        apply_pull(&first, &mut mutable, 3).unwrap();
        let memory = mutable.push_buffer.mem_size;
        let mut invalid = response(&mutable, checkpoint);
        invalid.has_more = has_more;
        assert!(apply_pull(&invalid, &mut mutable, 3).is_err());
        assert_eq!(mutable.checkpoint, CheckPoint::new(1, 1));
        assert_eq!(mutable.push_buffer.mem_size, memory);
        assert_eq!(
            mutable
                .push_buffer
                .iter()
                .map(|tx| tx.cseq)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert_eq!(mutable.crdt.as_counter().unwrap().value(), 3);
        assert_eq!(mutable.get_state(), DatatypeState::Subscribed);
    }

    #[test]
    fn can_keep_retry_data_when_response_application_fails() {
        let mut mutable = buffered_counter();
        let memory = mutable.push_buffer.mem_size;
        let mut failed = response(&mutable, CheckPoint::new(4, 3));
        let mut invalid = Transaction::new(&Cuid::new(), 1);
        invalid.sseq = 4;
        invalid.push_operation(Operation::new_snapshot(Vec::new().into_boxed_slice()));
        failed.transactions.push(Arc::new(invalid));
        assert!(apply_pull(&failed, &mut mutable, 3).is_err());
        assert_eq!(mutable.checkpoint, CheckPoint::default());
        assert_eq!(mutable.push_buffer.mem_size, memory);
        assert_eq!(mutable.push_buffer.iter().count(), 3);
        let (retry, _) = mutable
            .push_buffer
            .get_pushing_transactions(1, u64::MAX)
            .unwrap();
        assert_eq!(
            retry.iter().map(|tx| tx.cseq).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let successful = response(&mutable, CheckPoint::new(3, 3));
        apply_pull(&successful, &mut mutable, 3).unwrap();
        assert_eq!(mutable.checkpoint, CheckPoint::new(3, 3));
        assert_eq!(mutable.push_buffer.mem_size, 0);
        assert_eq!(mutable.push_buffer.iter().count(), 0);
        assert_eq!(mutable.crdt.as_counter().unwrap().value(), 3);
    }

    fn remote_tx(writer: &Cuid, sseq: u64, lamport: u64, mut op: Operation) -> Arc<Transaction> {
        let mut tx = Transaction::new(writer, sseq);
        tx.sseq = sseq;
        op.set_lamport(lamport);
        tx.push_operation(op);
        Arc::new(tx)
    }

    #[test]
    fn can_preserve_an_approved_tombstone_when_a_pull_fails() {
        let mut mutable = MutableDatatype::new(
            new_attribute!(DataType::Map),
            DatatypeState::Subscribed,
            Default::default(),
        );
        let writer = Cuid::new();
        let mut deletion = response(&mutable, CheckPoint::new(1, 0));
        deletion.transactions.push(remote_tx(
            &writer,
            1,
            5,
            Operation::new_map_remove("k".into()),
        ));
        assert_eq!(deletion.sseq_gc_safe, 0);
        apply_pull(&deletion, &mut mutable, 0).unwrap();

        let retained = mutable.crdt.as_map().unwrap().clone();
        assert_eq!(retained.tombstone_sseq("k"), Some(1));

        let mut failed = response(&mutable, CheckPoint::new(1, 0));
        failed.sseq_gc_safe = 1;
        failed.error =
            Some(crate::errors::push_pull::PushPullError::ServerInternalError("retry".into()));
        assert!(apply_pull(&failed, &mut mutable, 0).is_err());
        assert_eq!(mutable.crdt.as_map().unwrap(), &retained);
    }

    #[test]
    fn can_keep_a_tombstone_until_older_writes_on_later_pages_have_been_applied() {
        let mut mutable = MutableDatatype::new(
            new_attribute!(DataType::Map),
            DatatypeState::Subscribed,
            Default::default(),
        );
        let writer = Cuid::new();
        let mut deletion = response(&mutable, CheckPoint::new(1, 0));
        deletion.transactions.push(remote_tx(
            &writer,
            1,
            5,
            Operation::new_map_remove("k".into()),
        ));
        apply_pull(&deletion, &mut mutable, 0).unwrap();

        let mut first = response(&mutable, CheckPoint::new(2, 0));
        first.has_more = true;
        first.sseq_gc_safe = 1;
        first.transactions.push(remote_tx(
            &writer,
            2,
            6,
            Operation::new_map_remove("keep".into()),
        ));
        assert_eq!(
            apply_pull(&first, &mut mutable, 0).unwrap(),
            NextSyncAction::Continue
        );
        assert_eq!(mutable.crdt.as_map().unwrap().tombstone_sseq("k"), Some(1));

        let mut last = response(&mutable, CheckPoint::new(3, 0));
        last.sseq_gc_safe = 1;
        last.transactions.push(remote_tx(
            &Cuid::new(),
            3,
            2,
            Operation::new_map_put("k".into(), b"1".as_slice().try_into().unwrap()),
        ));
        assert_eq!(
            apply_pull(&last, &mut mutable, 0).unwrap(),
            NextSyncAction::Finish
        );
        let map = mutable.crdt.as_map().unwrap();
        assert!(!map.contains_key("k"));
        assert_eq!(map.tombstone_sseq("k"), None);
        assert_eq!(map.tombstone_sseq("keep"), Some(2));

        let after_collection = map.clone();
        apply_pull(&last, &mut mutable, 0).unwrap();
        assert_eq!(mutable.crdt.as_map().unwrap(), &after_collection);
    }

    #[test]
    fn can_retry_a_rejected_map_snapshot_without_transferring_old_approvals() {
        use crate::utils::test_utils::snapshot_write_options;

        let mut mutable = MutableDatatype::new(
            new_attribute!(DataType::Map),
            DatatypeState::SubscribingOrCreating,
            Default::default(),
        );
        let writer = Cuid::new();
        for (key, lamport) in [("a", 2), ("z", 10)] {
            mutable
                .execute_remote_transaction(&remote_tx(
                    &writer,
                    1,
                    lamport,
                    Operation::new_map_remove(key.into()),
                ))
                .unwrap();
        }
        let put = || Operation::new_map_put("zz".into(), b"1".as_slice().try_into().unwrap());
        mutable.execute_local_operation(put()).unwrap();
        mutable.end_transaction(None, true).unwrap();
        let mut server = Crdt::Map(mutable.crdt.as_map().unwrap().clone());
        mutable
            .execute_local_operation(Operation::new_map_remove("zz".into()))
            .unwrap();
        let pending_bytes = mutable
            .crdt
            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap();
        let mut server_clock = mutable.op_id.lamport;
        let accepted = remote_tx(
            &mutable.op_id.cuid,
            3,
            12,
            Operation::new_map_remove("zz".into()),
        );
        server
            .apply_remote_transaction(&accepted, &mut server_clock)
            .unwrap();
        let bytes = server
            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap();
        let later = remote_tx(&writer, 5, 12, Operation::new_map_remove("zzz".into()));
        server
            .apply_remote_transaction(&later, &mut server_clock)
            .unwrap();
        let beyond_head = server
            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap();
        let previous_id = mutable.op_id.clone();
        let previous_duid = mutable.attr.get_duid();
        let previous_map = mutable.crdt.as_map().unwrap().clone();
        let snapshot = |sseq, clock, data| {
            let mut tx = Transaction::new(&Cuid::new_nil(), 0);
            tx.sseq = sseq;
            let mut op = Operation::new_snapshot(data);
            op.set_lamport(clock);
            tx.push_operation(op);
            tx
        };

        let valid = snapshot(4, 12, bytes.clone());
        let mut extra = valid.clone();
        extra.push_operation(Operation::new_map_remove("bad".into()));
        let mut wrong_writer = valid.clone();
        wrong_writer.cuid = writer;
        let mut wrong_cseq = valid.clone();
        wrong_cseq.cseq = 1;
        let new_duid = Cuid::new();
        for invalid in [
            snapshot(4, 12, pending_bytes),
            snapshot(4, 12, beyond_head),
            extra,
            wrong_writer,
            wrong_cseq,
            snapshot(3, 12, bytes.clone()),
            snapshot(4, 11, bytes.clone()), // first row succeeds, final row exceeds the clock
            snapshot(4, 12, Box::from(b"broken".as_slice())),
        ] {
            let mut pack = response(&mutable, CheckPoint::new(4, 1));
            pack.duid = new_duid.clone();
            pack.snapshot_transaction = Some(Arc::new(invalid));
            pack.sseq_gc_safe = 1;
            assert!(apply_pull(&pack, &mut mutable, 1).is_err());
            assert_eq!(mutable.crdt.as_map(), Some(&previous_map));
            assert_eq!(mutable.attr.get_duid(), previous_duid);
            assert_eq!(mutable.op_id, previous_id);
            assert_eq!(mutable.checkpoint, CheckPoint::default());
            assert_eq!(mutable.sseq_gc_ack, 0);
            assert_eq!(mutable.push_buffer.iter().count(), 1);
            assert!(!mutable.is_transaction_record_empty());
        }

        let mut pack = response(&mutable, CheckPoint::new(4, 1));
        pack.duid = Cuid::new_nil();
        pack.snapshot_transaction = Some(Arc::new(valid));
        assert!(apply_pull(&pack, &mut mutable, 1).is_err());
        pack.duid = new_duid.clone();
        apply_pull(&pack, &mut mutable, 1).unwrap();
        assert_eq!(mutable.attr.get_duid(), new_duid);
        assert!(mutable.push_buffer.is_empty());
        assert!(mutable.is_transaction_record_empty());
        assert_eq!(mutable.checkpoint, CheckPoint::new(4, 1));
        assert_eq!(mutable.op_id.lamport, 12);
        assert_eq!(mutable.sseq_gc_ack, 4);
        assert_eq!(mutable.crdt.as_map().unwrap().tombstone_sseq("a"), Some(1));
        assert_eq!(mutable.crdt.as_map().unwrap().tombstone_sseq("zz"), Some(3));
        mutable.execute_local_operation(put()).unwrap();
        mutable.end_transaction(None, true).unwrap();
        assert_eq!(mutable.push_buffer.first_cseq, 2);
        mutable.apply_action(crate::errors::datatypes::RecoveryAction::Resubscribe);
        assert_eq!(mutable.crdt.as_map().unwrap().tombstone_sseq("a"), Some(1));
        assert!(mutable.needs_snapshot);
        assert_eq!(mutable.checkpoint, CheckPoint::default());
        assert_eq!(mutable.sseq_gc_ack, 0);
        apply_pull(&pack, &mut mutable, 1).unwrap();
        assert_eq!(mutable.crdt.as_map().unwrap().tombstone_sseq("a"), Some(1));
        assert_eq!(mutable.get_state(), DatatypeState::SubscribingOrCreating);
    }

    #[test]
    fn can_preserve_map_delete_sequences_on_the_final_unsubscribe_page() {
        let mut mutable = MutableDatatype::new(
            new_attribute!(DataType::Map),
            DatatypeState::Subscribed,
            Default::default(),
        );
        mutable
            .execute_local_operation(Operation::new_map_put(
                "own".into(),
                b"1".as_slice().try_into().unwrap(),
            ))
            .unwrap();
        mutable
            .execute_local_operation(Operation::new_map_remove("own".into()))
            .unwrap();
        mutable.end_transaction(None, true).unwrap();
        mutable.set_state(DatatypeState::Unsubscribing);
        let mut pack = response(&mutable, CheckPoint::new(2, 1));
        pack.state = DatatypeState::Disabled;
        pack.sseq_gc_safe = 2;
        pack.transactions.push(remote_tx(
            &Cuid::new(),
            2,
            3,
            Operation::new_map_remove("peer".into()),
        ));
        apply_pull(&pack, &mut mutable, 1).unwrap();
        assert_eq!(mutable.get_state(), DatatypeState::Disabled);
        assert!(mutable.push_buffer.is_empty());
        let map = mutable.crdt.as_map().unwrap();
        assert_eq!(map.tombstone_sseq("own"), Some(1));
        assert_eq!(map.tombstone_sseq("peer"), Some(2));
    }

    #[test]
    fn can_validate_empty_map_snapshot_heads_and_preserve_the_server_clock() {
        use crate::utils::test_utils::snapshot_write_options;

        let mut mutable = MutableDatatype::new(
            new_attribute!(DataType::Map),
            DatatypeState::Subscribing,
            Default::default(),
        );
        let empty = mutable
            .crdt
            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap();
        mutable
            .execute_remote_transaction(&remote_tx(
                &Cuid::new(),
                1,
                1,
                Operation::new_map_remove("old".into()),
            ))
            .unwrap();
        let deleted = mutable
            .crdt
            .encode_snapshot(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap();
        for (clock, bytes) in [(0, deleted), (1, empty.clone())] {
            let mut pack = response(&mutable, CheckPoint::default());
            pack.snapshot_transaction = Some(remote_tx(
                &Cuid::new_nil(),
                0,
                clock,
                Operation::new_snapshot(bytes),
            ));
            assert!(apply_pull(&pack, &mut mutable, 0).is_err());
            assert_eq!(
                mutable.crdt.as_map().unwrap().tombstone_sseq("old"),
                Some(1)
            );
        }
        let mut pack = response(&mutable, CheckPoint::new(2, 0));
        let mut tx = remote_tx(&Cuid::new_nil(), 2, 99, Operation::new_snapshot(empty));
        Arc::make_mut(&mut tx).cseq = 0;
        pack.snapshot_transaction = Some(tx);
        apply_pull(&pack, &mut mutable, 0).unwrap();
        assert_eq!(mutable.crdt.as_map().unwrap().tombstone_sseq("old"), None);
        mutable
            .execute_local_operation(Operation::new_map_put(
                "new".into(),
                b"1".as_slice().try_into().unwrap(),
            ))
            .unwrap();
        assert_eq!(mutable.op_id.lamport, 100);
    }

    #[test]
    fn can_retain_an_approved_delete_across_pull_failure_and_retry() {
        let mut mutable = MutableDatatype::new(
            new_attribute!(DataType::Map),
            DatatypeState::Subscribed,
            Default::default(),
        );
        mutable
            .execute_local_operation(Operation::new_map_put(
                "k".into(),
                b"1".as_slice().try_into().unwrap(),
            ))
            .unwrap();
        mutable
            .execute_local_operation(Operation::new_map_put(
                "own".into(),
                b"1".as_slice().try_into().unwrap(),
            ))
            .unwrap();
        mutable
            .execute_local_operation(Operation::new_map_remove("own".into()))
            .unwrap();
        mutable.end_transaction(None, true).unwrap();
        let writer = Cuid::new();
        let mut pack = response(&mutable, CheckPoint::new(3, 1));
        // Server sequence 1 acknowledges the local transaction. The next two belong to the peer.
        pack.transactions.push(remote_tx(
            &writer,
            2,
            2,
            Operation::new_map_remove("k".into()),
        ));
        pack.transactions.push(remote_tx(
            &writer,
            3,
            2,
            Operation::new_map_put("k".into(), b"2".as_slice().try_into().unwrap()),
        ));
        assert!(apply_pull(&pack, &mut mutable, 1).is_err());
        let map = mutable.crdt.as_map().unwrap();
        assert!(!map.contains_key("k"));
        assert_eq!(map.tombstone_sseq("k"), Some(2));
        assert_eq!(map.tombstone_sseq("own"), None);
        assert_eq!(mutable.checkpoint, CheckPoint::default());
        assert_eq!(mutable.push_buffer.iter().count(), 1);
        assert_eq!(mutable.sseq_gc_ack, 0);

        pack.transactions[1] = remote_tx(&writer, 3, 3, Operation::new_map_remove("other".into()));
        apply_pull(&pack, &mut mutable, 1).unwrap();
        let map = mutable.crdt.as_map().unwrap();
        assert_eq!(map.tombstone_sseq("k"), Some(2));
        assert_eq!(map.tombstone_sseq("other"), Some(3));
        assert_eq!(map.tombstone_sseq("own"), Some(1));
        assert_eq!(mutable.checkpoint, CheckPoint::new(3, 1));
        assert!(mutable.push_buffer.is_empty());
        assert_eq!(mutable.sseq_gc_ack, 3);
    }

    #[test]
    fn can_approve_only_current_deletions_in_the_new_suffix() {
        let mut mutable = MutableDatatype::new(
            new_attribute!(DataType::Map),
            DatatypeState::Subscribed,
            Default::default(),
        );
        let writer = Cuid::new();
        let prefix = remote_tx(&writer, 1, 1, Operation::new_map_remove("old".into()));
        // Start at a checkpoint with a tombstone that has no recorded server sequence.
        mutable
            .crdt
            .apply_remote(&OperationContext::try_new(&prefix.operations[0], &writer, None).unwrap())
            .unwrap();
        mutable.checkpoint = CheckPoint::new(1, 0);
        let mut pack = response(&mutable, CheckPoint::new(5, 0));
        pack.transactions = vec![
            prefix,
            remote_tx(&writer, 2, 2, Operation::new_map_remove("live".into())),
            remote_tx(&writer, 3, 3, Operation::new_map_remove("gone".into())),
            remote_tx(
                &writer,
                4,
                4,
                Operation::new_map_put("live".into(), b"1".as_slice().try_into().unwrap()),
            ),
            remote_tx(&writer, 5, 5, Operation::new_map_remove("gone".into())),
        ];
        apply_pull(&pack, &mut mutable, 0).unwrap();
        let map = mutable.crdt.as_map().unwrap();
        assert_eq!(map.tombstone_sseq("old"), None);
        assert!(map.contains_key("live"));
        assert_eq!(map.tombstone_sseq("live"), None);
        assert_eq!(map.tombstone_sseq("gone"), Some(5));
    }

    #[rstest]
    #[case::zero(&[0, 2])]
    #[case::duplicate(&[1, 1])]
    #[case::reversed(&[2, 1])]
    #[case::past_head(&[1, 3])]
    #[case::missing(&[2])]
    fn can_reject_invalid_remote_sequences_before_execution(#[case] sequences: &[u64]) {
        let mut mutable = buffered_counter();
        let mut pack = response(&mutable, CheckPoint::new(2, 0));
        let writer = Cuid::new();
        pack.transactions = sequences
            .iter()
            .zip(1_u64..)
            .map(|(&sseq, cseq)| {
                let mut tx = remote_tx(&writer, sseq, 1, Operation::new_counter_increase(10));
                Arc::make_mut(&mut tx).cseq = cseq;
                tx
            })
            .collect();
        let err = apply_pull(&pack, &mut mutable, 3).unwrap_err();
        let expected = if sequences.len() == 1 {
            "remote transaction count does not match response checkpoint"
        } else {
            "invalid remote transaction in pull response"
        };
        assert!(
            matches!(err.error, crate::DatatypeError::ServerRejected(crate::ServerRejectReason::ProtocolViolation(ref detail)) if detail == expected)
        );
        assert_eq!(mutable.crdt.as_counter().unwrap().value(), 3);
        assert_eq!(mutable.checkpoint, CheckPoint::default());
    }

    #[test]
    fn can_reject_a_response_for_another_datatype_or_client() {
        let mut mutable = buffered_counter();
        let pack = || response(&mutable, CheckPoint::new(3, 3));
        for invalid in [
            PushPullPack {
                key: "another".into(),
                ..pack()
            },
            PushPullPack {
                collection: "another".into(),
                ..pack()
            },
            PushPullPack {
                r#type: DataType::Map,
                ..pack()
            },
            PushPullPack {
                duid: Cuid::new(),
                ..pack()
            },
            PushPullPack {
                cuid: Cuid::new(),
                ..pack()
            },
        ] {
            let err = apply_pull(&invalid, &mut mutable, 3).unwrap_err();
            assert!(
                matches!(err.error, crate::DatatypeError::ServerRejected(crate::ServerRejectReason::ProtocolViolation(ref detail)) if detail == "response identity does not match the datatype")
            );
            assert_eq!(mutable.checkpoint, CheckPoint::default());
            assert_eq!(mutable.push_buffer.iter().count(), 3);
        }
    }

    #[rstest]
    #[case::ordinary(DatatypeState::Subscribed, false)]
    #[case::mixed_bootstrap(DatatypeState::Subscribing, true)]
    fn can_reject_an_unexpected_snapshot_before_application(
        #[case] state: DatatypeState,
        #[case] has_remote: bool,
    ) {
        let mut mutable = buffered_counter();
        mutable.set_state(state);
        let mut pack = response(&mutable, CheckPoint::new(3, 3));
        let writer = Cuid::new();
        pack.snapshot_transaction = Some(remote_tx(
            &writer,
            3,
            3,
            Operation::new_snapshot(Box::default()),
        ));
        if has_remote {
            pack.transactions
                .push(remote_tx(&writer, 1, 1, Operation::new_counter_increase(1)));
        }
        let err = apply_pull(&pack, &mut mutable, 3).unwrap_err();
        assert!(
            matches!(err.error, crate::DatatypeError::ServerRejected(crate::ServerRejectReason::ProtocolViolation(ref detail)) if detail == "expected a snapshot only in a subscription response without remote transactions")
        );
        assert_eq!(mutable.checkpoint, CheckPoint::default());
        assert_eq!(mutable.get_state(), state);
        assert_eq!(mutable.push_buffer.iter().count(), 3);
    }

    #[test]
    fn can_reject_invalid_remote_transaction_headers_and_bodies() {
        let mut mutable = buffered_counter();
        let writer = Cuid::new();
        let good = remote_tx(&writer, 2, 2, Operation::new_counter_increase(10));
        let mut empty = (*good).clone();
        empty.operations.clear();
        let mut zero_cseq = (*good).clone();
        zero_cseq.cseq = 0;
        for invalid in [
            Arc::new(empty),
            Arc::new(zero_cseq),
            remote_tx(
                &mutable.attr.get_cuid(),
                2,
                2,
                Operation::new_counter_increase(1),
            ),
            remote_tx(&writer, 2, 2, Operation::new_map_remove("k".into())),
            remote_tx(&writer, 2, 2, Operation::new_snapshot(Box::default())),
        ] {
            let mut pack = response(&mutable, CheckPoint::new(2, 0));
            pack.transactions = vec![
                remote_tx(&writer, 1, 1, Operation::new_counter_increase(10)),
                invalid,
            ];
            assert!(apply_pull(&pack, &mut mutable, 3).is_err());
            assert_eq!(mutable.crdt.as_counter().unwrap().value(), 3);
            assert_eq!(mutable.checkpoint, CheckPoint::default());
        }
    }

    #[test]
    #[instrument]
    fn can_check_versions() {
        let client = Client::builder(get_test_collection_name!(), get_test_func_name!())
            .build_and_open()
            .unwrap();
        let counter = client
            .create_datatype(get_test_func_name!())
            .build_counter()
            .unwrap();
        assert_eq!(counter.get_client_version(), 0);
        assert_eq!(counter.get_server_version(), 0);
        counter.increase_by(1).unwrap();
        counter.increase().unwrap();
        awaitility::at_most(Duration::from_secs(1))
            .poll_interval(Duration::from_micros(100))
            .until(|| {
                counter.get_state() == DatatypeState::Subscribed
                    && counter.get_server_version() == 2
            });
        assert_eq!(counter.get_server_version(), counter.get_client_version());
        assert_eq!(
            counter.get_client_version(),
            counter.get_synced_client_version()
        );

        counter.increase_by(2).unwrap();
        counter.increase_by(3).unwrap();
        counter.sync().unwrap();

        awaitility::at_most(Duration::from_secs(1))
            .poll_interval(Duration::from_micros(100))
            .until(|| {
                let v = counter.get_server_version();
                info!("server version: {}", v);
                v == 4
            });
    }
}
