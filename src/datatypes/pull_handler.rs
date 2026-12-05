use tracing::{instrument, warn};

use crate::{
    DatatypeError, DatatypeState, ServerRejectReason,
    datatypes::{GarbageCollect, mutable::MutableDatatype},
    errors::{
        datatypes::{DatatypeErrorWithAction, RecoveryAction},
        messages::sync as msg,
        push_pull::PushPullError,
    },
    observability::trace::add_span_event,
    types::push_pull_pack::PushPullPack,
};

pub struct PullHandler<'a> {
    pulled_ppp: &'a PushPullPack,
    mutable: &'a mut MutableDatatype,
    old_state: DatatypeState,
    old_sseq: u64,
    skip: usize,
    sent_cseq: u64,
    continue_sync: bool,
}

impl<'a> PullHandler<'a> {
    pub fn new(
        pulled_ppp: &'a PushPullPack,
        mutable: &'a mut MutableDatatype,
        sent_cseq: u64,
        more_writes: bool,
    ) -> Self {
        let old_state = mutable.get_state();
        Self {
            old_sseq: mutable.checkpoint.sseq,
            continue_sync: more_writes || pulled_ppp.has_more,
            pulled_ppp,
            mutable,
            old_state,
            skip: 0,
            sent_cseq,
        }
    }

    #[instrument(skip_all, name = "applyPull")]
    pub fn apply(&mut self) -> Result<bool, DatatypeErrorWithAction> {
        // A delayed response from a retired generation must not trigger recovery or apply data.
        if self.pulled_ppp.sub_gen != self.mutable.sub_gen {
            warn!(
                resource_id = %self.pulled_ppp.resource_id(),
                received_sub_gen = self.pulled_ppp.sub_gen,
                current_sub_gen = self.mutable.sub_gen,
                "ignore push-pull response: subscription generation mismatch"
            );
            return Ok(false);
        }
        if let Some(error) = self.pulled_ppp.error.as_ref() {
            return Err(self.handle_server_error(error));
        }
        self.validate_success_response()?;
        self.apply_response()?;
        let local_sseqs = self.local_sseqs();
        self.mutable.finish_pull(local_sseqs, self.pulled_ppp.state);
        // Later pages may still contain older writes accepted before the boundary was issued.
        if self.pulled_ppp.state == DatatypeState::Subscribed && !self.pulled_ppp.has_more {
            self.mutable
                .crdt
                .collect_tombstones(self.pulled_ppp.sseq_gc_safe);
        }
        Ok(self.continue_sync)
    }

    fn apply_response(&mut self) -> Result<(), DatatypeErrorWithAction> {
        if self.is_subscribe_response() {
            self.apply_subscribe_response()?;
        }
        self.execute_transactions()?;
        self.mutable
            .checkpoint
            .check_with(&self.pulled_ppp.checkpoint);
        Ok(())
    }

    fn local_sseqs(&self) -> impl Iterator<Item = u64> + use<'a> {
        let end = if self.pulled_ppp.has_snapshot() {
            self.old_sseq
        } else {
            self.pulled_ppp.checkpoint.sseq
        };
        let mut remote = self.pulled_ppp.transactions[self.skip..].iter().peekable();
        // The validated page lists every remote transaction. Its gaps are local writes.
        (self.old_sseq..end)
            .map(|previous| previous + 1)
            .filter(move |sseq| remote.next_if(|tx| tx.sseq == *sseq).is_none())
    }

    fn handle_server_error(&mut self, error: &PushPullError) -> DatatypeErrorWithAction {
        let error_with_action = error.to_datatype_error().mapping();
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

    fn validate_success_response(&mut self) -> Result<(), DatatypeErrorWithAction> {
        self.skip = self
            .pulled_ppp
            .validate_pull_response(
                &self.mutable.attr,
                self.old_state,
                &self.mutable.checkpoint,
                self.sent_cseq,
                self.continue_sync,
            )
            .map_err(|error| error.to_datatype_error().mapping())?;

        let new_state = self.pulled_ppp.state;
        let expected = match self.old_state {
            DatatypeState::Creating
            | DatatypeState::Subscribing
            | DatatypeState::SubscribingOrCreating
            | DatatypeState::Subscribed => DatatypeState::Subscribed,
            DatatypeState::Unsubscribing if self.continue_sync => DatatypeState::Unsubscribing,
            DatatypeState::Unsubscribing => DatatypeState::Disabled,
            DatatypeState::Deleting | DatatypeState::Disabled => todo!(),
        };
        if new_state != expected {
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
        for tx in &self.pulled_ppp.transactions[self.skip..] {
            self.mutable
                .execute_remote_transaction(tx)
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
            Crdt, common::new_attribute, mutable::MutableDatatype, pull_handler::PullHandler,
            push_buffer::PushBuffer,
        },
        operations::{Operation, transaction::Transaction},
        types::{
            checkpoint::CheckPoint, operation_context::OperationContext,
            push_pull_pack::PushPullPack, uid::Cuid,
        },
        utils::test_utils::{get_test_collection_name, get_test_func_name},
    };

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
        PullHandler::new(&stale, &mut mutable, 3, false)
            .apply()
            .unwrap();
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
        PullHandler::new(&accepted, &mut mutable, 3, false)
            .apply()
            .unwrap();
        assert_eq!(mutable.sseq_gc_safe, 3);
        let mut invalid = response(&mutable, CheckPoint::new(3, 3));
        invalid.sseq_gc_safe = 4;
        assert!(
            PullHandler::new(&invalid, &mut mutable, 3, false)
                .apply()
                .is_err()
        );
        assert_eq!(mutable.sseq_gc_safe, 3);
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
        assert!(
            PullHandler::new(&failed, &mut mutable, 3, false)
                .apply()
                .is_err()
        );
        assert_eq!(mutable.sseq_gc_safe, 0);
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
            PullHandler::new(&response, &mut mutable, 3, false)
                .apply()
                .unwrap();
            assert_eq!(
                mutable.checkpoint,
                CheckPoint::new(acknowledged, acknowledged)
            );
            assert_eq!(mutable.push_buffer.mem_size, (3 - acknowledged) * tx_size);
            assert_eq!(mutable.sseq_gc_safe, if acknowledged == 3 { 3 } else { 0 });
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
        PullHandler::new(&first, &mut mutable, 3, false)
            .apply()
            .unwrap();
        let memory = mutable.push_buffer.mem_size;
        let mut invalid = response(&mutable, checkpoint);
        invalid.has_more = has_more;
        assert!(
            PullHandler::new(&invalid, &mut mutable, 3, false)
                .apply()
                .is_err()
        );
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
        assert!(
            PullHandler::new(&failed, &mut mutable, 3, false)
                .apply()
                .is_err()
        );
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
        PullHandler::new(&successful, &mut mutable, 3, false)
            .apply()
            .unwrap();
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
        PullHandler::new(&deletion, &mut mutable, 0, false)
            .apply()
            .unwrap();

        let retained = mutable.crdt.as_map().unwrap().clone();
        assert_eq!(retained.tombstone_sseq("k"), Some(1));

        let mut failed = response(&mutable, CheckPoint::new(1, 0));
        failed.sseq_gc_safe = 1;
        failed.error =
            Some(crate::errors::push_pull::PushPullError::ServerInternalError("retry".into()));
        assert!(
            PullHandler::new(&failed, &mut mutable, 0, false)
                .apply()
                .is_err()
        );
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
        PullHandler::new(&deletion, &mut mutable, 0, false)
            .apply()
            .unwrap();

        let mut first = response(&mutable, CheckPoint::new(2, 0));
        first.has_more = true;
        first.sseq_gc_safe = 1;
        first.transactions.push(remote_tx(
            &writer,
            2,
            6,
            Operation::new_map_remove("keep".into()),
        ));
        assert!(
            PullHandler::new(&first, &mut mutable, 0, false)
                .apply()
                .unwrap()
        );
        assert_eq!(mutable.crdt.as_map().unwrap().tombstone_sseq("k"), Some(1));

        let mut last = response(&mutable, CheckPoint::new(3, 0));
        last.sseq_gc_safe = 1;
        last.transactions.push(remote_tx(
            &Cuid::new(),
            3,
            2,
            Operation::new_map_put("k".into(), b"1".as_slice().into()),
        ));
        PullHandler::new(&last, &mut mutable, 0, false)
            .apply()
            .unwrap();
        let map = mutable.crdt.as_map().unwrap();
        assert!(!map.contains_key("k"));
        assert_eq!(map.tombstone_sseq("k"), None);
        assert_eq!(map.tombstone_sseq("keep"), Some(2));

        let after_collection = map.clone();
        PullHandler::new(&last, &mut mutable, 0, false)
            .apply()
            .unwrap();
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
        let put = || Operation::new_map_put("zz".into(), b"1".as_slice().into());
        mutable.execute_local_operation(put()).unwrap();
        mutable.end_transaction(None, true).unwrap();
        let mut server = Crdt::Map(mutable.crdt.as_map().unwrap().clone());
        mutable
            .execute_local_operation(Operation::new_map_remove("zz".into()))
            .unwrap();
        let pending_bytes = mutable
            .crdt
            .serialize(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap();
        let mut server_clock = mutable.op_id.lamport;
        let accepted = remote_tx(
            &mutable.op_id.cuid,
            3,
            12,
            Operation::new_map_remove("zz".into()),
        );
        server
            .execute_remote_transaction(&accepted, &mut server_clock)
            .unwrap();
        let bytes = server
            .serialize(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap();
        let later = remote_tx(&writer, 5, 12, Operation::new_map_remove("zzz".into()));
        server
            .execute_remote_transaction(&later, &mut server_clock)
            .unwrap();
        let beyond_head = server
            .serialize(snapshot_write_options(), SnapshotLimits::UNLIMITED)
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
            assert!(
                PullHandler::new(&pack, &mut mutable, 1, false)
                    .apply()
                    .is_err()
            );
            assert_eq!(mutable.crdt.as_map(), Some(&previous_map));
            assert_eq!(mutable.attr.get_duid(), previous_duid);
            assert_eq!(mutable.op_id, previous_id);
            assert_eq!(mutable.checkpoint, CheckPoint::default());
            assert_eq!(mutable.sseq_gc_safe, 0);
            assert_eq!(mutable.push_buffer.iter().count(), 1);
            assert!(!mutable.is_transaction_record_empty());
        }

        let mut pack = response(&mutable, CheckPoint::new(4, 1));
        pack.duid = Cuid::new_nil();
        pack.snapshot_transaction = Some(Arc::new(valid));
        assert!(
            PullHandler::new(&pack, &mut mutable, 1, false)
                .apply()
                .is_err()
        );
        pack.duid = new_duid.clone();
        PullHandler::new(&pack, &mut mutable, 1, false)
            .apply()
            .unwrap();
        assert_eq!(mutable.attr.get_duid(), new_duid);
        assert!(mutable.push_buffer.is_empty());
        assert!(mutable.is_transaction_record_empty());
        assert_eq!(mutable.checkpoint, CheckPoint::new(4, 1));
        assert_eq!(mutable.op_id.lamport, 12);
        assert_eq!(mutable.sseq_gc_safe, 4);
        assert_eq!(mutable.crdt.as_map().unwrap().tombstone_sseq("a"), Some(1));
        assert_eq!(mutable.crdt.as_map().unwrap().tombstone_sseq("zz"), Some(3));
        mutable.execute_local_operation(put()).unwrap();
        mutable.end_transaction(None, true).unwrap();
        assert_eq!(mutable.push_buffer.first_cseq, 2);
        mutable.apply_action(crate::errors::datatypes::RecoveryAction::Resubscribe);
        assert_eq!(mutable.crdt.as_map().unwrap().tombstone_sseq("a"), Some(1));
        assert!(mutable.needs_snapshot);
        assert_eq!(mutable.checkpoint, CheckPoint::default());
        assert_eq!(mutable.sseq_gc_safe, 0);
        PullHandler::new(&pack, &mut mutable, 1, false)
            .apply()
            .unwrap();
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
            .execute_local_operation(Operation::new_map_put("own".into(), b"1".as_slice().into()))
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
        PullHandler::new(&pack, &mut mutable, 1, false)
            .apply()
            .unwrap();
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
            .serialize(snapshot_write_options(), SnapshotLimits::UNLIMITED)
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
            .serialize(snapshot_write_options(), SnapshotLimits::UNLIMITED)
            .unwrap();
        for (clock, bytes) in [(0, deleted), (1, empty.clone())] {
            let mut pack = response(&mutable, CheckPoint::default());
            pack.snapshot_transaction = Some(remote_tx(
                &Cuid::new_nil(),
                0,
                clock,
                Operation::new_snapshot(bytes),
            ));
            assert!(
                PullHandler::new(&pack, &mut mutable, 0, false)
                    .apply()
                    .is_err()
            );
            assert_eq!(
                mutable.crdt.as_map().unwrap().tombstone_sseq("old"),
                Some(1)
            );
        }
        let mut pack = response(&mutable, CheckPoint::new(2, 0));
        let mut tx = remote_tx(&Cuid::new_nil(), 2, 99, Operation::new_snapshot(empty));
        Arc::make_mut(&mut tx).cseq = 0;
        pack.snapshot_transaction = Some(tx);
        PullHandler::new(&pack, &mut mutable, 0, false)
            .apply()
            .unwrap();
        assert_eq!(mutable.crdt.as_map().unwrap().tombstone_sseq("old"), None);
        mutable
            .execute_local_operation(Operation::new_map_put("new".into(), b"1".as_slice().into()))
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
            .execute_local_operation(Operation::new_map_put("k".into(), b"1".as_slice().into()))
            .unwrap();
        mutable
            .execute_local_operation(Operation::new_map_put("own".into(), b"1".as_slice().into()))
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
            Operation::new_map_put("k".into(), b"2".as_slice().into()),
        ));
        assert!(
            PullHandler::new(&pack, &mut mutable, 1, false)
                .apply()
                .is_err()
        );
        let map = mutable.crdt.as_map().unwrap();
        assert!(!map.contains_key("k"));
        assert_eq!(map.tombstone_sseq("k"), Some(2));
        assert_eq!(map.tombstone_sseq("own"), None);
        assert_eq!(mutable.checkpoint, CheckPoint::default());
        assert_eq!(mutable.push_buffer.iter().count(), 1);
        assert_eq!(mutable.sseq_gc_safe, 0);

        pack.transactions[1] = remote_tx(&writer, 3, 3, Operation::new_map_remove("other".into()));
        PullHandler::new(&pack, &mut mutable, 1, false)
            .apply()
            .unwrap();
        let map = mutable.crdt.as_map().unwrap();
        assert_eq!(map.tombstone_sseq("k"), Some(2));
        assert_eq!(map.tombstone_sseq("other"), Some(3));
        assert_eq!(map.tombstone_sseq("own"), Some(1));
        assert_eq!(mutable.checkpoint, CheckPoint::new(3, 1));
        assert!(mutable.push_buffer.is_empty());
        assert_eq!(mutable.sseq_gc_safe, 3);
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
            .execute_remote_operation(
                &OperationContext::try_new(&prefix.operations[0], &writer, None).unwrap(),
            )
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
                Operation::new_map_put("live".into(), b"1".as_slice().into()),
            ),
            remote_tx(&writer, 5, 5, Operation::new_map_remove("gone".into())),
        ];
        PullHandler::new(&pack, &mut mutable, 0, false)
            .apply()
            .unwrap();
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
            .map(|&sseq| remote_tx(&writer, sseq, 1, Operation::new_counter_increase(10)))
            .collect();
        let err = PullHandler::new(&pack, &mut mutable, 3, false)
            .apply()
            .unwrap_err();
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
            let err = PullHandler::new(&invalid, &mut mutable, 3, false)
                .apply()
                .unwrap_err();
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
        let err = PullHandler::new(&pack, &mut mutable, 3, false)
            .apply()
            .unwrap_err();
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
            assert!(
                PullHandler::new(&pack, &mut mutable, 3, false)
                    .apply()
                    .is_err()
            );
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
