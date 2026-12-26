use std::{
    ops::ControlFlow,
    sync::{Arc, OnceLock},
    thread::{self, ThreadId},
    time::Duration,
};

use backon::{BackoffBuilder, ExponentialBackoff, ExponentialBuilder};
use crossbeam_channel::{Receiver, Sender};
use derive_more::Display;
use tokio::sync::oneshot;
use tracing::{Span, error, instrument};

use crate::{
    DatatypeError,
    connectivity::Connectivity,
    datatypes::{NextSyncAction, wired::WiredDatatype},
    defaults::DEFAULT_EVENT_LOOP_TIMEOUT_MS,
    errors::{
        connectivity::ConnectivityError,
        datatypes::{DatatypeErrorWithAction, InternalReason, RecoveryAction},
        messages::sync as msg,
        with_err_out,
    },
    observability::{metrics, trace::add_span_event},
    types::notification::Notification,
};

const BACKOFF_MIN_DELAY: Duration = Duration::from_millis(500);
const BACKOFF_MAX_DELAY: Duration = Duration::from_secs(30);

/// Event-loop scheduling mode, derived from the routed [`RecoveryAction`].
///
/// This is loop-internal state: the routing decision lives in `RecoveryAction`, while
/// `LoopMode` only tracks how the loop schedules the next sync attempt.
#[derive(Debug)]
enum LoopMode {
    /// Process both channels and push when needed.
    Normal,
    /// Only the unbounded channel (manual sync/stop) is processed; a timed retry fires
    /// when no event arrives within the backoff delay.
    BackOff,
    /// PushTransaction events are rejected without calling push_pull.
    Stopped,
}

impl From<RecoveryAction> for LoopMode {
    fn from(recovery: RecoveryAction) -> Self {
        match recovery {
            RecoveryAction::NotifyOnly | RecoveryAction::Resubscribe => LoopMode::Normal,
            RecoveryAction::RetryWithBackOff | RecoveryAction::ResubscribeWithBackOff => {
                LoopMode::BackOff
            }
            RecoveryAction::Disable => LoopMode::Stopped,
            // Commit-path errors are consumed on the user thread and never reach the loop.
            RecoveryAction::RollbackTransaction => {
                debug_assert!(false, "RollbackTransaction must not reach the event loop");
                LoopMode::Normal
            }
        }
    }
}

#[derive(Display)]
pub enum Event {
    #[display("Stop")]
    Stop(Sender<()>),
    #[display("PushTransaction")]
    PushTransaction {
        resp_tx: Option<oneshot::Sender<Option<DatatypeError>>>,
        /// Span of whoever requested the sync, captured at send time. The loop enters
        /// it around `push_pull()` so the sync (and the handler notifications it
        /// dispatches) continue the requester's trace instead of the loop's own one.
        caller: Span,
    },
    #[display("BackOff")]
    BackOff,
    #[display("Notify")]
    Notify(Notification),
}

impl Event {
    /// Builds a `PushTransaction` event that carries the current span as its origin.
    fn push_transaction(resp_tx: Option<oneshot::Sender<Option<DatatypeError>>>) -> Self {
        Event::PushTransaction {
            resp_tx,
            caller: Span::current(),
        }
    }
}

#[derive(Clone, Debug)]
struct EventChannel {
    tx: Sender<Event>,
    rx: Receiver<Event>,
}

#[derive(Debug)]
pub struct EventLoop {
    connectivity: Arc<dyn Connectivity>,
    thread_id: OnceLock<ThreadId>,
    bounded: EventChannel,
    unbounded: EventChannel,
}

impl EventLoop {
    pub(super) fn new_registered(
        wired: &Arc<WiredDatatype>,
    ) -> Result<Arc<Self>, ConnectivityError> {
        let (unbounded_tx, unbounded_rx) = crossbeam_channel::unbounded();
        let (bounded_tx, bounded_rx) = crossbeam_channel::bounded(1);
        wired.register(&unbounded_tx)?;

        Ok(Arc::new(Self {
            connectivity: wired.core.attr.client_common.connectivity.clone(),
            thread_id: OnceLock::new(),
            bounded: EventChannel {
                tx: bounded_tx,
                rx: bounded_rx,
            },
            unbounded: EventChannel {
                tx: unbounded_tx,
                rx: unbounded_rx,
            },
        }))
    }

    #[instrument(skip_all, name="datatype_event_loop",
        fields(
            collection=%wired.core.attr.client_common.collection,
            client=%wired.core.attr.client_common.alias,
            cuid=%wired.core.attr.client_common.cuid,
            data_key=%wired.core.attr.key,
            duid=%wired.core.attr.get_duid(),
        )
    )]
    pub fn run(self: &Arc<Self>, wired: Arc<WiredDatatype>) {
        let rt_handle = wired.core.attr.client_common.handle.clone();
        let bounded = self.bounded.clone();
        let unbounded = self.unbounded.clone();
        let span = Span::current();
        let event_loop = self.clone();

        rt_handle.spawn_blocking(move || {
            event_loop.thread_id.get_or_init(|| thread::current().id());
            drop(event_loop);
            span.in_scope(|| {
                EventLoopRunner {
                    wired: &wired,
                    bounded: &bounded,
                    unbounded: &unbounded,
                    loop_mode: LoopMode::Normal,
                    backoff: None,
                }
                .process_events();
            });
        });
    }

    pub fn send_stop(&self) {
        let (tx, rx) = crossbeam_channel::bounded::<()>(1);
        match self.send_to_unbounded(Event::Stop(tx)) {
            Ok(_) => {
                if self.thread_id.get() == Some(&thread::current().id()) {
                    return;
                }
                if let Err(e) =
                    rx.recv_timeout(Duration::from_millis(DEFAULT_EVENT_LOOP_TIMEOUT_MS))
                {
                    error!("fail to stop event loop: {e}");
                }
            }
            Err(e) => {
                error!("failed to send stop event to event loop: {}", e);
            }
        }
    }

    fn send_to_unbounded(&self, ev: Event) -> Result<(), DatatypeError> {
        self.unbounded
            .tx
            .try_send(ev)
            .map_err(|e| with_err_out!(InternalReason::EventLoop(format!("{e:?}")).into_error()))
    }

    fn send_to_bounded(&self, ev: Event) -> Result<(), DatatypeError> {
        let ev_str = format!("{ev}");
        self.bounded.tx.try_send(ev).map_err(|e| {
            add_span_event!(ev_str, "result"=>"fail");
            InternalReason::EventLoop(format!("{e:?}")).into_error()
        })?;
        add_span_event!(ev_str, "result"=>"succeed");
        Ok(())
    }

    pub fn send_push_transaction_with_best_effort(&self) {
        if !self.connectivity.is_realtime() {
            return;
        }
        self.send_to_bounded(Event::push_transaction(None))
            .unwrap_or_default();
    }

    pub fn send_push_transaction_with_guarantee(&self) -> Result<(), DatatypeError> {
        let (tx, rx) = oneshot::channel();
        self.send_to_unbounded(Event::push_transaction(Some(tx)))?;
        futures::executor::block_on(async {
            match rx.await {
                Ok(Some(err)) => Err(err),
                Ok(None) => Ok(()),
                Err(e) => Err(InternalReason::EventLoop(msg::response_failed(&e)).into_error()),
            }
        })
    }
}

struct EventLoopRunner<'a> {
    wired: &'a Arc<WiredDatatype>,
    bounded: &'a EventChannel,
    unbounded: &'a EventChannel,
    loop_mode: LoopMode,
    backoff: Option<ExponentialBackoff>,
}

impl EventLoopRunner<'_> {
    fn process_events(mut self) {
        add_span_event!("start event_loop");
        loop {
            let event = match self.receive_event() {
                Ok(event) => event,
                Err(err) => {
                    self.wired.handle_error(err, RecoveryAction::Disable);
                    continue;
                }
            };

            if self.dispatch_event(event).is_break() {
                break;
            }
        }
        add_span_event!("quiting event_loop");
    }

    fn dispatch_event(&mut self, event: Event) -> ControlFlow<()> {
        match event {
            Event::Stop(tx) => {
                add_span_event!("receive STOP");
                // The last handle can drop on this loop, without waiting for an acknowledgement.
                let _ = tx.send(());
                return ControlFlow::Break(());
            }
            Event::PushTransaction { resp_tx, caller } => {
                let result = caller.in_scope(|| self.sync_until_complete());
                if !matches!(self.loop_mode, LoopMode::BackOff) {
                    self.backoff = None;
                }
                Self::process_blocking_resp(resp_tx, result.err());
            }
            Event::BackOff => {}
            Event::Notify(Notification::DatatypeDeleted { sub_gen }) => {
                if self.wired.handle_deleted(sub_gen) {
                    self.loop_mode = LoopMode::Stopped;
                }
            }
            Event::Notify(Notification::Pushed(notify)) => {
                if self.wired.handle_push_notification(notify) {
                    // Best effort: drop if a PushTransaction is already queued.
                    let _ = self.bounded.tx.try_send(Event::push_transaction(None));
                }
            }
        }
        ControlFlow::Continue(())
    }

    /// Run consecutive PushPull pages for one request, allowing one immediate resubscription.
    fn sync_until_complete(&mut self) -> Result<(), DatatypeError> {
        if matches!(self.loop_mode, LoopMode::Stopped) {
            return Err(InternalReason::EventLoop(msg::EVENT_LOOP_STOPPED.into()).into_error());
        }

        let mut resubscribed = false;
        loop {
            match self.wired.push_pull() {
                Ok(NextSyncAction::Continue) => {}
                Ok(NextSyncAction::Finish) => {
                    self.loop_mode = LoopMode::Normal;
                    return Ok(());
                }
                Err(failure) => self.recover_sync_failure(failure, &mut resubscribed)?,
            }
        }
    }

    fn recover_sync_failure(
        &mut self,
        failure: DatatypeErrorWithAction,
        resubscribed: &mut bool,
    ) -> Result<(), DatatypeError> {
        if failure.recovery != RecoveryAction::Resubscribe {
            return Err(self.finish_sync_failure(failure));
        }

        let recovery = if *resubscribed {
            RecoveryAction::Disable
        } else {
            RecoveryAction::Resubscribe
        };
        if !self
            .wired
            .try_apply_subscription_recovery(&failure.error, recovery)
        {
            return Ok(());
        }
        if *resubscribed {
            self.loop_mode = LoopMode::Stopped;
            return Err(failure.error);
        }

        match self.wired.register(&self.unbounded.tx) {
            Ok(()) => {
                *resubscribed = true;
                Ok(())
            }
            Err(error) => Err(self.finish_sync_failure(DatatypeErrorWithAction::new(
                error.to_datatype_error(),
                RecoveryAction::Disable,
            ))),
        }
    }

    fn finish_sync_failure(&mut self, failure: DatatypeErrorWithAction) -> DatatypeError {
        self.loop_mode = LoopMode::from(failure.recovery);
        if matches!(self.loop_mode, LoopMode::BackOff) {
            metrics::emit_backoff(&self.wired.core.attr);
        }
        self.wired
            .handle_error(failure.error.clone(), failure.recovery);
        failure.error
    }

    fn process_blocking_resp(
        blocking_resp_tx: Option<oneshot::Sender<Option<DatatypeError>>>,
        opt_datatype_error: Option<DatatypeError>,
    ) {
        if let Some(sender) = blocking_resp_tx
            && sender.send(opt_datatype_error).is_err()
        {
            error!("failed to respond PushTransaction event");
        }
    }

    #[instrument(skip_all)]
    fn receive_event(&mut self) -> Result<Event, DatatypeError> {
        let (push_if_needed, backoff_duration) = match self.loop_mode {
            LoopMode::Normal => (true, None),
            LoopMode::Stopped => (false, None),
            LoopMode::BackOff => {
                let backoff_iter = self.backoff.get_or_insert_with(Self::build_backoff);
                let d = backoff_iter.next().unwrap_or(BACKOFF_MAX_DELAY);
                (false, Some(d))
            }
        };

        if push_if_needed && self.wired.push_if_needed() {
            return Ok(Event::push_transaction(None));
        }

        let map_err = |e, ch: &str| {
            let err_msg = msg::event_channel_stopped(ch, e);
            with_err_out!(InternalReason::EventLoop(err_msg).into_error())
        };

        if let Some(duration) = backoff_duration {
            add_span_event!(format!("enter backOff during {duration:?}"));
            crossbeam_channel::select! {
                // Only the unbounded channel is allowed to receive events during backoff for STOP or explicit sync event
                recv(self.unbounded.rx) -> event => event.map_err(|e| map_err(e, msg::UNBOUNDED_CHANNEL)),
                default(duration) => {
                    self.loop_mode = LoopMode::Normal;
                    Ok(Event::BackOff)
                }
            }
        } else {
            crossbeam_channel::select! {
                recv(self.unbounded.rx) -> event => event.map_err(|e| map_err(e, msg::UNBOUNDED_CHANNEL)),
                recv(self.bounded.rx) -> event => event.map_err(|e| map_err(e, msg::BOUNDED_CHANNEL)),
            }
        }
    }

    fn build_backoff() -> ExponentialBackoff {
        ExponentialBuilder::new()
            .with_min_delay(BACKOFF_MIN_DELAY)
            .with_max_delay(BACKOFF_MAX_DELAY)
            .without_max_times()
            .build()
    }
}

#[cfg(test)]
#[path = "tests/event_loop.rs"]
mod tests;
