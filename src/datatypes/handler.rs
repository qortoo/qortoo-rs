use std::{collections::BTreeMap, sync::Arc};

use tokio::runtime::Handle;
use tracing::{Span, error};

use crate::{
    DatatypeError, DatatypeSet, DatatypeState,
    datatypes::{common::Attribute, target::DatatypeTarget},
    observability::trace::add_span_event,
};

/// Signature for a state-change handler.
///
/// Receives: `(datatype_set, old_state, new_state)`
pub type OnStateChangeFn = Box<dyn Fn(DatatypeSet, DatatypeState, DatatypeState) + Send + Sync>;

/// Signature for an error handler.
///
/// Receives: `(datatype_set, error)`
pub type OnErrorFn = Box<dyn Fn(DatatypeSet, DatatypeError) + Send + Sync>;

/// Holds per-datatype event handlers for state changes and errors.
/// Default handlers are no-ops.
pub struct DatatypeHandler {
    on_state_change: OnStateChangeFn,
    on_error: OnErrorFn,
}

impl DatatypeHandler {
    pub fn new() -> Self {
        Self {
            on_state_change: Box::new(|_datatype_set, _old_state, _new_state| {}),
            on_error: Box::new(|_datatype_set, _err| {}),
        }
    }

    pub fn set_on_state_change(
        mut self,
        f: impl Fn(DatatypeSet, DatatypeState, DatatypeState) + Send + Sync + 'static,
    ) -> Self {
        self.on_state_change = Box::new(f);
        self
    }

    pub fn set_on_error(
        mut self,
        f: impl Fn(DatatypeSet, DatatypeError) + Send + Sync + 'static,
    ) -> Self {
        self.on_error = Box::new(f);
        self
    }

    pub(crate) fn notify_state_change(
        &self,
        datatype_set: DatatypeSet,
        old_state: DatatypeState,
        new_state: DatatypeState,
    ) {
        if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (self.on_state_change)(datatype_set, old_state, new_state)
        })) {
            error!("on_state_change handler panicked: {e:?}");
        }
    }

    pub(crate) fn notify_error(&self, datatype_set: DatatypeSet, error: DatatypeError) {
        if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (self.on_error)(datatype_set, error)
        })) {
            error!("on_error handler panicked: {e:?}");
        }
    }
}

pub struct HandlersManager {
    handlers: BTreeMap<usize, Arc<DatatypeHandler>>,
    attr: Arc<Attribute>,
}

impl Default for DatatypeHandler {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for HandlersManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandlersManager")
            .field("handlers_count", &self.handlers.len())
            .finish()
    }
}

impl HandlersManager {
    pub fn new(attr: Arc<Attribute>, handlers: BTreeMap<usize, DatatypeHandler>) -> Self {
        Self {
            handlers: handlers
                .into_iter()
                .map(|(k, v)| (k, Arc::new(v)))
                .collect(),
            attr,
        }
    }

    /// Returns the previous registration so the mutable owner can drop it after unlocking.
    pub(crate) fn replace_handler(
        &mut self,
        priority: usize,
        handler: DatatypeHandler,
    ) -> Option<Arc<DatatypeHandler>> {
        self.handlers.insert(priority, Arc::new(handler))
    }

    pub(crate) fn remove_handler(&mut self, priority: usize) -> Option<Arc<DatatypeHandler>> {
        self.handlers.remove(&priority)
    }

    fn snapshot(&self, event: HandlerEvent) -> Option<HandlerNotification> {
        if self.handlers.is_empty() {
            return None;
        }
        Some(HandlerNotification {
            target: self.attr.datatype_target()?,
            handle: self.attr.client_common.handle.clone(),
            handlers: self.handlers.iter().map(|(&k, v)| (k, v.clone())).collect(),
            span: Span::current(),
            event,
        })
    }

    pub(crate) fn prepare_state_change(
        &self,
        old_state: DatatypeState,
        new_state: DatatypeState,
    ) -> Option<HandlerNotification> {
        self.snapshot(HandlerEvent::StateChange(old_state, new_state))
    }

    pub(crate) fn prepare_error(&self, err: DatatypeError) -> Option<HandlerNotification> {
        self.snapshot(HandlerEvent::Error(err))
    }
}

enum HandlerEvent {
    StateChange(DatatypeState, DatatypeState),
    Error(DatatypeError),
}

/// An immutable notification prepared under mutable state, dispatched after unlocking.
pub(crate) struct HandlerNotification {
    target: DatatypeTarget,
    handle: Handle,
    handlers: Vec<(usize, Arc<DatatypeHandler>)>,
    span: Span,
    event: HandlerEvent,
}

impl HandlerNotification {
    pub(crate) fn dispatch(self) {
        let Some(ds) = self.target.resolve() else {
            return;
        };
        let event_name = match self.event {
            HandlerEvent::StateChange(..) => "notify_state_change",
            HandlerEvent::Error(_) => "notify_error",
        };
        self.handle.spawn(async move {
            for (priority, handler) in self.handlers {
                self.span.in_scope(|| {
                    add_span_event!(format!("begin {event_name} priority={priority}"));
                    match &self.event {
                        HandlerEvent::StateChange(old, new) => {
                            handler.notify_state_change(ds.clone(), *old, *new);
                        }
                        HandlerEvent::Error(err) => handler.notify_error(ds.clone(), err.clone()),
                    }
                    add_span_event!(format!("end {event_name} priority={priority}"));
                });
            }
        });
    }
}

#[cfg(test)]
#[path = "tests/handler.rs"]
mod tests;
