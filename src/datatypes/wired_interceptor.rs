use std::sync::Arc;

use parking_lot::RwLock;

use crate::{errors::datatypes::DatatypeErrorWithAction, types::push_pull_pack::PushPullPack};

pub type BeforePushFn = dyn Fn(&mut PushPullPack) + Send + Sync + 'static;
pub type AfterPullFn =
    dyn Fn(&mut PushPullPack) -> Result<(), DatatypeErrorWithAction> + Send + Sync + 'static;

pub struct WiredInterceptor {
    before_push: RwLock<Box<BeforePushFn>>,
    after_pull: RwLock<Box<AfterPullFn>>,
    after_push_pull: RwLock<Box<dyn Fn() + Send + Sync>>,
}

impl WiredInterceptor {
    pub fn new_arc() -> Arc<Self> {
        Arc::new(Self {
            before_push: RwLock::new(Box::new(|_push| {})),
            after_pull: RwLock::new(Box::new(|_pull| Ok(()))),
            after_push_pull: RwLock::new(Box::new(|| {})),
        })
    }

    pub fn set_before_push(&self, f: impl Fn(&mut PushPullPack) + Send + Sync + 'static) -> &Self {
        *self.before_push.write() = Box::new(f);
        self
    }

    pub fn set_after_pull(
        &self,
        f: impl Fn(&mut PushPullPack) -> Result<(), DatatypeErrorWithAction> + Send + Sync + 'static,
    ) -> &Self {
        *self.after_pull.write() = Box::new(f);
        self
    }

    pub(crate) fn before_push(&self, push: &mut PushPullPack) {
        (self.before_push.read())(push)
    }

    pub(crate) fn after_pull(
        &self,
        pull: &mut PushPullPack,
    ) -> Result<(), DatatypeErrorWithAction> {
        (self.after_pull.read())(pull)
    }

    pub(crate) fn set_after_push_pull(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.after_push_pull.write() = Box::new(f);
    }

    pub(crate) fn after_push_pull(&self) {
        (self.after_push_pull.read())();
    }
}

#[cfg(test)]
#[path = "tests/wired_interceptor.rs"]
mod tests;
