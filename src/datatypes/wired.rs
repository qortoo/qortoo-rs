use std::sync::Arc;

use crossbeam_channel::Sender;
use tracing::{instrument, trace, warn};

#[cfg(test)]
use crate::datatypes::{common::Attribute, wired_interceptor::WiredInterceptor};
use crate::{
    DatatypeError, DatatypeState,
    datatypes::{
        NextSyncAction, core::DatatypeCore, event_loop::Event, mutable::MutableDatatype,
        pull_handler::PullHandler, push_buffer::PushBuffer,
    },
    defaults,
    errors::{
        connectivity::ConnectivityError,
        datatypes::{DatatypeErrorWithAction, RecoveryAction},
        push_pull::PushPullError,
    },
    observability::{metrics, trace::add_span_event},
    types::{
        notification::PushNotification,
        push_pull_pack::PushPullPack,
        uid::{Cuid, Duid},
    },
};

pub struct WiredDatatype {
    pub(crate) core: Arc<DatatypeCore>,
    #[cfg(test)]
    interceptor: Arc<WiredInterceptor>,
}

impl WiredDatatype {
    pub(crate) fn new(core: Arc<DatatypeCore>) -> Self {
        Self {
            core,
            #[cfg(test)]
            interceptor: WiredInterceptor::new_arc(),
        }
    }

    pub(super) fn register(
        self: &Arc<Self>,
        sender: &Sender<Event>,
    ) -> Result<(), ConnectivityError> {
        self.core
            .attr
            .client_common
            .connectivity
            .register(self.clone(), sender.clone())
    }

    #[cfg(test)]
    pub fn new_arc_for_test(
        attr: Arc<Attribute>,
        state: DatatypeState,
        interceptor: Arc<WiredInterceptor>,
    ) -> Arc<Self> {
        Arc::new(Self {
            core: DatatypeCore::new_arc(attr, state, Default::default()),
            interceptor,
        })
    }

    #[cfg(test)]
    pub fn get_wired_interceptor(&self) -> Arc<WiredInterceptor> {
        self.interceptor.clone()
    }

    pub fn push_if_needed(&self) -> bool {
        if !self.core.attr.client_common.connectivity.is_realtime()
            || !self.core.mutable.read().need_push()
        {
            return false;
        }
        true
    }

    pub fn handle_error(&self, err: DatatypeError, recovery: RecoveryAction) {
        self.with_transaction_gate(|mutable| {
            mutable.apply_action(recovery);
            mutable.reserve_error_notification(err);
        });
    }

    pub(super) fn try_apply_subscription_recovery(
        &self,
        err: &DatatypeError,
        recovery: RecoveryAction,
    ) -> bool {
        self.with_transaction_gate(|mutable| {
            // A deletion can be queued after the earlier response was classified.
            if mutable.get_state() == DatatypeState::Destroying {
                return false;
            }
            mutable.apply_action(recovery);
            mutable.reserve_error_notification(err.clone());
            true
        })
    }

    /// Runs a state operation under the transaction gate, then the mutable write lock.
    /// Effects execute after releasing mutable state, while the effects gate preserves order.
    fn with_transaction_gate<R>(&self, action: impl FnOnce(&mut MutableDatatype) -> R) -> R {
        let _tx_guard = self.core.tx_mutex.lock();
        let (result, mut effects) = self.core.prepare_state_effects(action);
        effects.dispatch();
        result
    }

    pub(crate) fn subscription_identity(&self) -> (Duid, u64) {
        let mutable = self.core.mutable.read();
        (self.core.attr.get_duid(), mutable.sub_gen)
    }

    pub(crate) fn handle_deleted(&self, sub_gen: u64) -> bool {
        self.with_transaction_gate(|mutable| {
            if mutable.sub_gen != sub_gen || mutable.get_state() == DatatypeState::Disabled {
                return false;
            }
            mutable.disable();
            mutable.reserve_error_notification(PushPullError::ResourceDeleted.to_datatype_error());
            true
        })
    }

    #[instrument(skip_all)]
    pub(super) fn handle_push_notification(&self, notify: PushNotification) -> bool {
        if self.core.attr.get_duid() != notify.duid {
            warn!(
                "ignore {notify}: different duid(expected={})",
                self.core.attr.get_duid()
            );
            return false;
        }
        if self.core.attr.get_cuid() == notify.cuid {
            trace!("ignore {notify}: self-notification");
            return false;
        }
        let sseq_at_client = self.core.mutable.read().checkpoint.sseq;
        if sseq_at_client >= notify.sseq {
            trace!(
                "ignore {notify} due to current sseq({sseq_at_client}) >= notification.sseq({})",
                notify.sseq
            );
            return false;
        }
        trace!(
            "schedule push-pull due to current sseq({sseq_at_client}) < notification.sseq({})",
            notify.sseq
        );
        true
    }

    #[instrument(skip_all)]
    pub(super) fn push_pull(&self) -> Result<NextSyncAction, DatatypeErrorWithAction> {
        let start = std::time::Instant::now();
        let result = self.do_push_pull();
        metrics::emit_sync(&self.core.attr, result.is_ok(), start.elapsed());
        #[cfg(test)]
        self.interceptor.after_push_pull();
        result
    }

    fn do_push_pull(&self) -> Result<NextSyncAction, DatatypeErrorWithAction> {
        let connectivity = &self.core.attr.client_common.connectivity;

        #[cfg_attr(not(test), allow(unused_mut))]
        let mut pushing_ppp = {
            let mut mutable = self.core.mutable.write();
            if mutable.get_state() == DatatypeState::Disabled {
                return Ok(NextSyncAction::Finish);
            }
            mutable.create_push_pull_pack().map_err(|e| e.mapping())?
        };

        #[cfg(test)]
        self.interceptor.before_push(&mut pushing_ppp);

        add_span_event!("send PUSH PushPullPack", "ppp"=> pushing_ppp.to_string());
        metrics::emit_pushed_transactions(&self.core.attr, pushing_ppp.transactions.len());
        #[cfg_attr(not(test), allow(unused_mut))]
        let mut pulled_ppp = connectivity
            .push_pull(&pushing_ppp)
            .map_err(|e| e.to_datatype_error().mapping())?;
        metrics::emit_pulled_transactions(&self.core.attr, pulled_ppp.transactions.len());

        #[cfg(test)]
        self.interceptor.after_pull(&mut pulled_ppp)?;

        add_span_event!("recv PULL PushPullPack", "ppp"=> pulled_ppp.to_string());

        self.with_transaction_gate(|mutable| {
            PullHandler::new(&pushing_ppp, &pulled_ppp, mutable).apply()
        })
    }

    pub fn cuid(&self) -> Cuid {
        self.core.attr.get_cuid()
    }
}

impl MutableDatatype {
    #[instrument(skip_all)]
    fn create_push_pull_pack(&mut self) -> Result<PushPullPack, DatatypeError> {
        // Recovery must request a snapshot even when the datatype DUID is unchanged.
        if self.needs_snapshot {
            return Ok(PushPullPack::with_sub_gen(
                &self.attr,
                DatatypeState::Subscribing,
                self.sub_gen,
            ));
        }
        let mut ppp = PushPullPack::with_sub_gen(&self.attr, self.get_state(), self.sub_gen);

        if ppp.state == DatatypeState::Destroying {
            return Ok(ppp);
        }

        let (transactions, _tx_size) = self.push_buffer.get_pushing_transactions(
            self.checkpoint.cseq + 1,
            self.attr
                .client_common
                .get_collection_info()
                .map_or(defaults::DEFAULT_MAX_TRANSMISSION_BYTES, |info| {
                    info.max_transmission_bytes
                }),
        )?;

        ppp.transactions = transactions;
        ppp.checkpointing(&self.checkpoint);
        ppp.has_more = ppp.checkpoint.cseq < self.push_buffer.last_cseq;
        ppp.sseq_gc_safe = self.sseq_gc_safe;
        Ok(ppp)
    }

    fn need_push(&self) -> bool {
        let state = self.get_state();
        state == DatatypeState::Creating
            || state == DatatypeState::Subscribing
            || state == DatatypeState::SubscribingOrCreating
            || state == DatatypeState::Unsubscribing
            || state == DatatypeState::Destroying
            || self.push_buffer.last_cseq > self.checkpoint.cseq
    }
}

#[cfg(test)]
mod tests_wired {
    use std::{
        sync::{Arc, mpsc},
        thread,
        time::Duration,
    };

    use crate::{
        DataType, DatatypeError, DatatypeState,
        datatypes::{
            common::new_attribute, wired::WiredDatatype, wired_interceptor::WiredInterceptor,
        },
        operations::{Operation, transaction::Transaction},
        types::uid::Cuid,
    };

    #[rstest::rstest]
    #[case(false)]
    #[case(true)]
    fn can_preserve_writes_not_included_in_the_request(#[case] invalid_ack: bool) {
        let interceptor = WiredInterceptor::new_arc();
        let wired = WiredDatatype::new_arc_for_test(
            new_attribute!(DataType::Counter),
            DatatypeState::Subscribed,
            interceptor.clone(),
        );
        wired.with_transaction_gate(|mutable| {
            mutable
                .execute_local_operation(Operation::new_counter_increase(1))
                .unwrap();
            mutable.end_transaction(None, true).unwrap();
        });
        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let observed = requests.clone();
        interceptor.set_before_push(move |push| {
            observed.lock().push(
                push.transactions
                    .iter()
                    .map(|tx| tx.cseq)
                    .collect::<Vec<_>>(),
            );
        });
        let weak = Arc::downgrade(&wired);
        interceptor.set_after_pull(move |pull| {
            // This write finishes after the request was built and cannot be acknowledged
            // by that request's response, even though it is now locally committed.
            weak.upgrade().unwrap().with_transaction_gate(|mutable| {
                mutable
                    .execute_local_operation(Operation::new_counter_increase(1))
                    .unwrap();
                mutable.end_transaction(None, true).unwrap();
            });
            if invalid_ack {
                pull.checkpoint.cseq = 2;
                pull.checkpoint.sseq = 2;
            }
            Ok(())
        });
        let result = wired.push_pull();
        assert_eq!(result.is_err(), invalid_ack);
        {
            let mutable = wired.core.mutable.read();
            assert_eq!(mutable.op_id.cseq, 2);
            assert_eq!(mutable.crdt.as_counter().unwrap().value(), 2);
            assert_eq!(mutable.checkpoint.cseq, if invalid_ack { 0 } else { 1 });
            assert_eq!(
                mutable
                    .push_buffer
                    .iter()
                    .map(|tx| tx.cseq)
                    .collect::<Vec<_>>(),
                if invalid_ack { vec![1, 2] } else { vec![2] }
            );
        }
        interceptor.set_after_pull(|_| Ok(()));
        wired.push_pull().unwrap();
        assert_eq!(
            *requests.lock(),
            vec![vec![1], if invalid_ack { vec![1, 2] } else { vec![2] }]
        );
        let mutable = wired.core.mutable.read();
        assert_eq!(mutable.checkpoint.cseq, 2);
        assert_eq!(mutable.push_buffer.mem_size, 0);
        assert_eq!(mutable.crdt.as_counter().unwrap().value(), 2);
    }

    #[test]
    fn can_retry_after_a_response_is_lost_without_reclaiming_its_batch() {
        let interceptor = WiredInterceptor::new_arc();
        let wired = WiredDatatype::new_arc_for_test(
            new_attribute!(DataType::Counter),
            DatatypeState::Subscribed,
            interceptor.clone(),
        );
        wired.with_transaction_gate(|mutable| {
            mutable
                .execute_local_operation(Operation::new_counter_increase(1))
                .unwrap();
            mutable.end_transaction(None, true).unwrap();
        });
        let size = wired.core.mutable.read().push_buffer.mem_size;
        interceptor
            .set_after_pull(|_| Err(DatatypeError::SyncFailed("response lost".into()).mapping()));
        assert!(wired.push_pull().is_err());
        assert_eq!(wired.core.mutable.read().checkpoint.cseq, 0);
        assert_eq!(wired.core.mutable.read().push_buffer.mem_size, size);
        interceptor.set_before_push(|push| {
            assert_eq!(push.transactions.len(), 1);
            assert_eq!(push.transactions[0].cseq, 1);
        });
        interceptor.set_after_pull(|_| Ok(()));
        wired.push_pull().unwrap();
        assert_eq!(wired.core.mutable.read().checkpoint.cseq, 1);
        assert_eq!(wired.core.mutable.read().push_buffer.mem_size, 0);
        assert_eq!(
            wired.core.mutable.read().crdt.as_counter().unwrap().value(),
            1
        );
    }

    #[test]
    fn can_push_unsubscribing() {
        let attr = new_attribute!(DataType::Counter);
        let wired = WiredDatatype::new_arc_for_test(
            attr,
            DatatypeState::Unsubscribing,
            WiredInterceptor::new_arc(),
        );

        assert!(wired.push_if_needed());
    }

    #[test]
    fn can_collect_a_restored_tombstone_after_transaction_rollback() {
        let interceptor = WiredInterceptor::new_arc();
        let wired = WiredDatatype::new_arc_for_test(
            new_attribute!(DataType::Map),
            DatatypeState::Subscribed,
            interceptor.clone(),
        );
        interceptor.set_after_pull(|pull| {
            let mut remove = Operation::new_map_remove("k".into());
            remove.set_lamport(5);
            let mut tx = Transaction::new(&Cuid::new(), 1);
            tx.sseq = 1;
            tx.push_operation(remove);
            pull.transactions.push(Arc::new(tx));
            pull.checkpoint.sseq = 1;
            Ok(())
        });
        wired.push_pull().unwrap();

        let gate = wired.core.tx_mutex.lock();
        wired
            .core
            .mutable
            .write()
            .execute_local_operation(Operation::new_map_put(
                "k".into(),
                b"1".as_slice().try_into().unwrap(),
            ))
            .unwrap();
        let (ready, received) = mpsc::channel();
        interceptor.set_after_pull(move |pull| {
            pull.sseq_gc_safe = 1;
            pull.checkpoint.sseq = 1;
            ready.send(()).unwrap();
            Ok(())
        });
        let worker_wired = wired.clone();
        let worker = thread::spawn(move || worker_wired.push_pull());
        received.recv_timeout(Duration::from_secs(5)).unwrap();
        {
            let mut mutable = wired.core.mutable.write();
            mutable.do_rollback();
            assert_eq!(mutable.crdt.as_map().unwrap().tombstone_sseq("k"), Some(1));
        }
        drop(gate);
        worker.join().unwrap().unwrap();
        let mutable = wired.core.mutable.read();
        assert_eq!(mutable.crdt.logical_state_bytes(), 0);
        assert_eq!(mutable.op_id.lamport, 5);
    }

    #[test]
    fn can_preserve_remote_variable_set_after_local_transaction_rollback() {
        let attr = new_attribute!(DataType::Variable);
        let interceptor = WiredInterceptor::new_arc();
        let (response_ready_tx, response_ready_rx) = mpsc::channel();
        interceptor.set_after_pull(move |pull| {
            let remote_cuid = Cuid::try_from("0000000000000001").unwrap();
            let mut operation =
                Operation::new_variable_set(b"\"remote\"".as_slice().try_into().unwrap());
            operation.set_lamport(2);
            let mut transaction = Transaction::new(&remote_cuid, 1);
            transaction.sseq = 1;
            transaction.push_operation(operation);
            pull.transactions = vec![Arc::new(transaction)];
            pull.checkpoint.sseq = 1;
            response_ready_tx.send(()).unwrap();
            Ok(())
        });
        let wired = WiredDatatype::new_arc_for_test(attr, DatatypeState::Creating, interceptor);
        let worker_wired = wired.clone();
        let local_transaction = wired.core.tx_mutex.lock();
        wired
            .core
            .mutable
            .write()
            .execute_local_operation(Operation::new_variable_set(
                b"\"local\"".as_slice().try_into().unwrap(),
            ))
            .unwrap();
        let (finished_tx, finished_rx) = mpsc::channel();

        let worker = thread::spawn(move || {
            finished_tx.send(worker_wired.push_pull()).unwrap();
        });
        response_ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the backend response must arrive while the local transaction is active");
        assert!(finished_rx.try_recv().is_err());
        wired.core.mutable.write().do_rollback();

        drop(local_transaction);
        finished_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("response application must resume after the local transaction finishes")
            .unwrap();
        worker.join().unwrap();

        let mutable = wired.core.mutable.read();
        assert_eq!(mutable.crdt.as_variable().unwrap().value(), b"\"remote\"");
        assert_eq!(mutable.op_id.cseq, 0);
        assert_eq!(mutable.op_id.lamport, 2);
        assert_eq!(mutable.checkpoint.cseq, 0);
        assert_eq!(mutable.checkpoint.sseq, 1);
        assert_eq!(mutable.get_state(), DatatypeState::Subscribed);
    }
}
