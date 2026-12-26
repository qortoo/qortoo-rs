use crate::datatypes::{handler::HandlerNotification, target::DatatypeTarget};

pub(crate) enum DatatypeEffect {
    Notify(HandlerNotification),
    Detach(DatatypeTarget),
}

/// Effects reserved by one mutable-state operation, executed after unlocking.
#[derive(Default)]
pub(crate) struct DatatypeEffectBatch(Vec<DatatypeEffect>);

impl std::fmt::Debug for DatatypeEffectBatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatatypeEffectBatch")
            .field("pending", &self.0.len())
            .finish()
    }
}

impl DatatypeEffectBatch {
    pub(crate) fn push(&mut self, effect: DatatypeEffect) {
        self.0.push(effect);
    }

    /// The caller holds the shared effects gate across mutation and dispatch,
    /// but releases mutable state before dispatching. Callbacks run asynchronously.
    pub(crate) fn dispatch(self) {
        // The table may own the last handle. Keep it alive until all notifications
        // in this batch have resolved the detached target.
        let mut detached = None;
        for effect in self.0 {
            match effect {
                DatatypeEffect::Notify(notification) => notification.dispatch(),
                DatatypeEffect::Detach(target) => detached = target.detach(),
            }
        }
        drop(detached);
    }
}

#[cfg(test)]
#[path = "tests/effects.rs"]
mod tests;
