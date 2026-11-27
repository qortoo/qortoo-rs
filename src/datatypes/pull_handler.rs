use tracing::{instrument, warn};

use crate::{
    DatatypeError, DatatypeState, ServerRejectReason,
    datatypes::{mutable::MutableDatatype, push_buffer::PushBuffer},
    errors::{
        datatypes::{DatatypeErrorWithAction, RecoveryAction},
        messages::sync as msg,
    },
    observability::trace::add_span_event,
    types::push_pull_pack::PushPullPack,
};

type PendingStep<'b> = fn(&mut PullHandler<'b>) -> Result<(), DatatypeErrorWithAction>;

pub struct PullHandler<'a> {
    pulled_ppp: &'a mut PushPullPack,
    mutable: &'a mut MutableDatatype,
    old_state: DatatypeState,
    new_state: DatatypeState,
    is_created: bool,
    pending_steps: Vec<PendingStep<'a>>,
    skip: usize,
    sent_cseq: u64,
    continue_sync: bool,
}

impl<'a> PullHandler<'a> {
    pub fn new(
        pulled_ppp: &'a mut PushPullPack,
        mutable: &'a mut MutableDatatype,
        sent_cseq: u64,
        more_writes: bool,
    ) -> Self {
        let old_state = mutable.get_state();
        Self {
            continue_sync: more_writes || pulled_ppp.has_more,
            pulled_ppp,
            mutable,
            old_state,
            new_state: old_state,
            is_created: false,
            pending_steps: Vec::new(),
            skip: 0,
            sent_cseq,
        }
    }

    #[instrument(skip_all, name = "applyPull")]
    pub fn apply(&mut self) -> Result<bool, DatatypeErrorWithAction> {
        if !self.validate()? {
            return Ok(false);
        }
        let result = (|| -> Result<(), DatatypeErrorWithAction> {
            self.handle_error_and_datatype_state()?;
            self.enqueue_step(Self::execute_transactions);
            self.enqueue_step(Self::sync_checkpoint);
            Ok(())
        })();
        self.commit()?;
        if result.is_ok() {
            // Reclaim only after every response step succeeds, under the same mutable
            // lock as checkpoint advancement. Failed application retains retry data.
            self.mutable.push_buffer.deque(self.mutable.checkpoint.cseq);
            if self.mutable.push_buffer.is_empty() {
                self.mutable.sseq_gc_safe = self.mutable.checkpoint.sseq;
            }
            self.mutable.needs_snapshot = false;
        }
        result.map(|()| self.continue_sync)
    }

    fn validate(&mut self) -> Result<bool, DatatypeErrorWithAction> {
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
        // Backend errors follow their existing lifecycle and recovery policy.
        if self.pulled_ppp.error.is_some() {
            return Ok(true);
        }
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
        Ok(true)
    }

    fn process_illegal_state_response(
        &self,
        old: DatatypeState,
        new: DatatypeState,
    ) -> Result<(), DatatypeErrorWithAction> {
        Err(
            DatatypeError::ServerRejected(ServerRejectReason::ProtocolViolation(
                msg::illegal_response_state(new, old),
            ))
            .mapping(),
        )
    }

    fn handle_error_and_datatype_state(&mut self) -> Result<(), DatatypeErrorWithAction> {
        self.new_state = self.pulled_ppp.state;
        if let Some(sppe) = self.pulled_ppp.error.as_ref() {
            let error = sppe.to_datatype_error().mapping();
            if matches!(error.error, DatatypeError::CollectionPolicyViolation(_))
                || matches!(
                    error.recovery,
                    RecoveryAction::Resubscribe | RecoveryAction::ResubscribeWithBackOff
                )
            {
                self.new_state = self.old_state;
            }
            return Err(error);
        }

        match self.old_state {
            DatatypeState::Creating => {
                if self.pulled_ppp.state != DatatypeState::Subscribed {
                    self.new_state = DatatypeState::Disabled;
                    self.process_illegal_state_response(self.old_state, self.pulled_ppp.state)?;
                }
                self.is_created = true;
            }
            DatatypeState::Subscribing => {
                if self.pulled_ppp.state != DatatypeState::Subscribed {
                    self.new_state = DatatypeState::Disabled;
                    self.process_illegal_state_response(self.old_state, self.pulled_ppp.state)?;
                }
                self.enqueue_step(Self::apply_subscribe_response);
            }
            DatatypeState::SubscribingOrCreating => {
                if self.pulled_ppp.state != DatatypeState::Subscribed {
                    self.new_state = DatatypeState::Disabled;
                    self.process_illegal_state_response(self.old_state, self.pulled_ppp.state)?;
                }
                if !self.mutable.needs_snapshot
                    && self.pulled_ppp.snapshot_transaction.is_none()
                    && self.pulled_ppp.duid == self.mutable.attr.get_duid()
                {
                    self.is_created = true;
                } else {
                    self.enqueue_step(Self::apply_subscribe_response);
                }
            }
            DatatypeState::Subscribed => {
                if self.pulled_ppp.state != DatatypeState::Subscribed {
                    self.new_state = DatatypeState::Disabled;
                    self.process_illegal_state_response(self.old_state, self.pulled_ppp.state)?;
                }
            }
            DatatypeState::Unsubscribing => {
                let expected = if self.continue_sync {
                    DatatypeState::Unsubscribing
                } else {
                    DatatypeState::Disabled
                };
                if self.pulled_ppp.state != expected {
                    self.new_state = DatatypeState::Disabled;
                    self.process_illegal_state_response(self.old_state, self.pulled_ppp.state)?;
                }
            }
            DatatypeState::Deleting => {
                todo!()
            }
            DatatypeState::Disabled => {
                todo!()
            }
        }

        if self.new_state != self.old_state {
            add_span_event!("changeState", "old" => format!("{}", self.old_state), "new" => format!("{}", self.new_state));
        }
        Ok(())
    }

    fn enqueue_step(&mut self, step: PendingStep<'a>) {
        self.pending_steps.push(step);
    }

    fn apply_subscribe_response(&mut self) -> Result<(), DatatypeErrorWithAction> {
        if self.mutable.needs_snapshot && self.pulled_ppp.snapshot_transaction.is_none() {
            return Err(
                DatatypeError::ServerRejected(ServerRejectReason::ProtocolViolation(
                    msg::RESUBSCRIBE_REQUIRES_SNAPSHOT.into(),
                ))
                .mapping(),
            );
        }
        if let Some(snapshot_tx) = self.pulled_ppp.snapshot_transaction.take() {
            self.mutable
                .apply_snapshot_transaction(snapshot_tx)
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

    fn sync_checkpoint(&mut self) -> Result<(), DatatypeErrorWithAction> {
        self.mutable
            .checkpoint
            .check_with(&self.pulled_ppp.checkpoint);
        Ok(())
    }

    fn commit(&mut self) -> Result<(), DatatypeErrorWithAction> {
        let steps = std::mem::take(&mut self.pending_steps);
        for step in steps {
            step(self)?;
        }
        self.mutable.set_state(self.new_state);
        Ok(())
    }
}

#[cfg(test)]
mod tests_push_handlers {
    use std::{sync::Arc, time::Duration};

    use rstest::rstest;
    use tracing::{info, instrument};

    use crate::{
        Client, DataType, Datatype, DatatypeState,
        datatypes::{
            common::new_attribute, mutable::MutableDatatype, pull_handler::PullHandler,
            push_buffer::PushBuffer,
        },
        operations::{MemoryMeasurable, Operation, transaction::Transaction},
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
        PullHandler::new(&mut stale, &mut mutable, 3, false)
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
        PullHandler::new(&mut accepted, &mut mutable, 3, false)
            .apply()
            .unwrap();
        assert_eq!(mutable.sseq_gc_safe, 3);
        let mut invalid = response(&mutable, CheckPoint::new(3, 3));
        invalid.sseq_gc_safe = 4;
        assert!(
            PullHandler::new(&mut invalid, &mut mutable, 3, false)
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
            PullHandler::new(&mut failed, &mut mutable, 3, false)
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
            let mut response = response(&mutable, CheckPoint::new(acknowledged, acknowledged));
            PullHandler::new(&mut response, &mut mutable, 3, false)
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
        let mut first = response(&mutable, CheckPoint::new(1, 1));
        PullHandler::new(&mut first, &mut mutable, 3, false)
            .apply()
            .unwrap();
        let memory = mutable.push_buffer.mem_size;
        let mut invalid = response(&mutable, checkpoint);
        invalid.has_more = has_more;
        assert!(
            PullHandler::new(&mut invalid, &mut mutable, 3, false)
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
            PullHandler::new(&mut failed, &mut mutable, 3, false)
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
        let mut successful = response(&mutable, CheckPoint::new(3, 3));
        PullHandler::new(&mut successful, &mut mutable, 3, false)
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
    fn can_retain_an_approved_delete_across_pull_failure_and_retry() {
        let mut mutable = MutableDatatype::new(
            new_attribute!(DataType::Map),
            DatatypeState::Subscribed,
            Default::default(),
        );
        mutable
            .execute_local_operation(Operation::new_map_put("k".into(), b"1".as_slice().into()))
            .unwrap();
        mutable.end_transaction(None, true).unwrap();
        let writer = Cuid::new();
        let mut pack = response(&mutable, CheckPoint::new(3, 1));
        // Server sequence 1 acknowledges the local Put. The next two belong to the peer.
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
            PullHandler::new(&mut pack, &mut mutable, 1, false)
                .apply()
                .is_err()
        );
        let map = mutable.crdt.as_map().unwrap();
        assert!(!map.contains_key("k"));
        assert_eq!(map.tombstone_sseq("k"), Some(2));
        assert_eq!(mutable.checkpoint, CheckPoint::default());
        assert_eq!(mutable.push_buffer.iter().count(), 1);
        assert_eq!(mutable.sseq_gc_safe, 0);

        pack.transactions[1] = remote_tx(&writer, 3, 3, Operation::new_map_remove("other".into()));
        PullHandler::new(&mut pack, &mut mutable, 1, false)
            .apply()
            .unwrap();
        let map = mutable.crdt.as_map().unwrap();
        assert_eq!(map.tombstone_sseq("k"), Some(2));
        assert_eq!(map.tombstone_sseq("other"), Some(3));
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
        // Start at a checkpoint with an unapproved tombstone (as after snapshot decoding).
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
        PullHandler::new(&mut pack, &mut mutable, 0, false)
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
        let err = PullHandler::new(&mut pack, &mut mutable, 3, false)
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
        for mut invalid in [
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
            let err = PullHandler::new(&mut invalid, &mut mutable, 3, false)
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
        let err = PullHandler::new(&mut pack, &mut mutable, 3, false)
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
                PullHandler::new(&mut pack, &mut mutable, 3, false)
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
