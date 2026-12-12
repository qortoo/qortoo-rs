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
mod tests_wired_interceptor {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use tracing::{info, instrument};

    use crate::{
        DataType, DatatypeState,
        datatypes::{
            common::new_attribute, wired::WiredDatatype, wired_interceptor::WiredInterceptor,
        },
    };

    #[test]
    #[instrument]
    fn can_use_wired_interceptor() {
        let attr = new_attribute!(DataType::Counter);

        let abool = Arc::new(AtomicBool::new(false));
        let abool_for_before_push = abool.clone();
        let abool_for_after_pull = abool.clone();
        let (tx, rx) = crossbeam_channel::unbounded();

        let wd_interceptor = WiredInterceptor::new_arc();
        wd_interceptor
            .set_before_push(move |push| {
                abool_for_before_push.store(true, Ordering::Relaxed);
                info!("INITIAL before_push: {push}");
            })
            .set_after_pull(move |pull| {
                assert!(abool_for_after_pull.load(Ordering::Relaxed));
                info!("INITIAL after_pull: {pull}");
                tx.send(()).unwrap();
                Ok(())
            });

        let wd =
            WiredDatatype::new_arc_for_test(attr, DatatypeState::Creating, wd_interceptor.clone());

        let _ = wd.push_pull();
        let _ = rx.recv();

        let abool2 = Arc::new(AtomicBool::new(false));
        let abool2_for_before_push = abool2.clone();
        let abool2_for_after_pull = abool2.clone();
        let (tx, rx) = crossbeam_channel::unbounded();
        wd_interceptor
            .set_before_push(move |push| {
                abool2_for_before_push.store(true, Ordering::Relaxed);
                info!("MODIFIED before_push: {push}");
            })
            .set_after_pull(move |pull| {
                assert!(abool2_for_after_pull.load(Ordering::Relaxed));
                info!("MODIFIED after_pull: {pull}");
                tx.send(()).unwrap();
                Ok(())
            });

        let _ = wd.push_pull();
        let _ = rx.recv();
    }
}
