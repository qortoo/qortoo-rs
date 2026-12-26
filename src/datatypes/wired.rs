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
        self.core.attr.client_common.connectivity.is_realtime()
            && self.core.mutable.read().need_push()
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
        ppp.sseq_gc_safe = self.sseq_gc_ack;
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
#[path = "tests/wired.rs"]
mod tests;
