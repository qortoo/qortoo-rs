#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    collections::BTreeMap,
    sync::Arc,
    thread::{self, ThreadId},
};

use parking_lot::{MappedRwLockReadGuard, MutexGuard, RwLock, RwLockReadGuard};
use serde_json::Value;
use tracing::{Span, info_span, instrument};

use crate::{
    DataType, DatatypeHandler, DatatypeState, IntoString,
    datatypes::{
        Crdt,
        common::{Attribute, ReturnType, internal_datatype_instrument},
        core::DatatypeCore,
        datatype::Datatype,
        event_loop::EventLoop,
        mutable::MutableDatatype,
        wired::WiredDatatype,
    },
    errors::{
        connectivity::ConnectivityError,
        datatypes::{DatatypeError, RecoveryAction},
        messages::datatype as msg,
        with_err_out,
    },
    observability::trace::add_span_event,
    operations::Operation,
};

#[derive(Debug, Default)]
pub struct TransactionContext {
    tag: Option<String>,
}

impl TransactionContext {
    pub fn new(tag: impl IntoString) -> Self {
        Self {
            tag: Some(tag.into()),
        }
    }

    pub fn has_tag(&self) -> bool {
        self.tag.is_some()
    }
}

impl PartialEq for TransactionContext {
    fn eq(&self, other: &Self) -> bool {
        let s_ptr: *const Self = self;
        let o_ptr: *const Self = other;
        s_ptr == o_ptr
    }
}

#[derive(derive_more::Display)]
enum TransactionAdmission<'a> {
    #[display("Started")]
    Started(TransactionGuard<'a>),
    #[display("JoinedExisting")]
    JoinedExisting,
}

/// Owns one local transaction and the mutex guard that admits it.
/// Joined operations and waiting callers never own this transaction's cleanup.
struct TransactionGuard<'a> {
    datatype: &'a TransactionalDatatype,
    context: Arc<TransactionContext>,
    mutex_guard: Option<MutexGuard<'a, ()>>,
    finished: bool,
}

impl TransactionGuard<'_> {
    fn commit(&mut self) -> Result<(), DatatypeError> {
        let result = self
            .datatype
            .end_transaction(self.context.tag.clone(), true);
        self.finished = true;
        result
    }
}

impl Drop for TransactionGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self
                .datatype
                .end_transaction(self.context.tag.clone(), false);
        }
        // Cleanup clears the context before fair handoff. If cleanup unwinds,
        // the remaining MutexGuard field still releases the mutex.
        if let Some(guard) = self.mutex_guard.take() {
            MutexGuard::unlock_fair(guard);
        }
    }
}

/// Associates the active context with the thread executing its local transaction.
struct ActiveTransactionContext {
    context: Arc<TransactionContext>,
    owner_thread: ThreadId,
}

pub struct TransactionalDatatype {
    pub(crate) core: Arc<DatatypeCore>,
    active_tx_ctx: RwLock<Option<ActiveTransactionContext>>,
    #[cfg(test)]
    tx_waiters: AtomicUsize,
    event_loop: Arc<EventLoop>,
}

impl Datatype for TransactionalDatatype {
    fn get_key(&self) -> &str {
        self.core.attr.key.as_ref()
    }

    fn get_type(&self) -> DataType {
        self.core.attr.r#type
    }

    fn get_state(&self) -> DatatypeState {
        self.core.mutable.read().get_state()
    }

    internal_datatype_instrument! {
    "to_json",
    fn to_json(&self) -> Result<Value, DatatypeError> {
        let crdt = self.read_crdt();
        match &*crdt {
            Crdt::Counter(counter) => Ok(Value::from(counter.value())),
            Crdt::Variable(variable) => {
                let value = variable.shared_value();
                drop(crdt);
                value.to_value()
            }
            Crdt::List(list) => {
                let values = list.shared_live_values();
                drop(crdt);
                let mut array = Vec::with_capacity(values.len());
                for value in &values {
                    array.push(value.to_value()?);
                }
                Ok(Value::Array(array))
            }
            Crdt::Map(map) => {
                let entries = map.shared_live_entries();
                drop(crdt);
                let mut object = serde_json::Map::new();
                for (key, value) in entries {
                    object.insert(key.to_string(), value.to_value()?);
                }
                Ok(Value::Object(object))
            }
        }
    }}

    fn get_state_bytes(&self) -> u64 {
        self.read_crdt().logical_state_bytes()
    }

    fn get_server_version(&self) -> u64 {
        self.core.mutable.read().checkpoint.sseq
    }

    fn get_client_version(&self) -> u64 {
        self.core.mutable.read().op_id.cseq
    }

    fn get_synced_client_version(&self) -> u64 {
        self.core.mutable.read().checkpoint.cseq
    }

    fn sync(&self) -> Result<(), DatatypeError> {
        self.check_sync_allowed()?;
        self.event_loop.send_push_transaction_with_guarantee()
    }

    fn unsubscribe(&self) -> Result<(), DatatypeError> {
        let (result, mut effects) = self.core.prepare_state_effects(|mutable| {
            self.check_subscribed_state(mutable.get_state(), msg::UNSUBSCRIBE_OPERATION)?;
            mutable.set_state(DatatypeState::Unsubscribing);
            Ok::<(), DatatypeError>(())
        });
        result?;
        effects.dispatch();
        self.event_loop.send_push_transaction_with_best_effort();
        Ok(())
    }

    fn destroy(&self) -> Result<(), DatatypeError> {
        self.check_not_transaction_owner(msg::DESTROY_ON_TRANSACTION_OWNER)?;
        if self.core.attr.is_readonly {
            return Err(DatatypeError::ReadonlyViolation);
        }
        let _transaction = self.core.tx_mutex.lock();
        let (result, mut effects) = self.core.prepare_state_effects(|mutable| {
            if mutable.get_state() == DatatypeState::Destroying {
                return Ok(());
            }
            self.check_subscribed_state(mutable.get_state(), msg::DESTROY_OPERATION)?;
            mutable.set_state(DatatypeState::Destroying);
            Ok(())
        });
        result?;
        effects.dispatch();
        self.event_loop.send_push_transaction_with_best_effort();
        Ok(())
    }

    fn set_handler(&self, id: usize, handler: DatatypeHandler) {
        let replaced = self.core.mutable.write().set_handler(id, handler);
        drop(replaced);
    }

    fn unset_handler(&self, id: usize) -> bool {
        let removed = self.core.mutable.write().unset_handler(id);
        removed.is_some()
    }

    #[cfg(test)]
    fn get_attr(&self) -> std::sync::Arc<Attribute> {
        self.core.attr.clone()
    }
}

impl TransactionalDatatype {
    pub fn new_arc(
        attr: Arc<Attribute>,
        state: DatatypeState,
        handlers: BTreeMap<usize, DatatypeHandler>,
    ) -> Result<Arc<Self>, ConnectivityError> {
        let core = DatatypeCore::new_arc(attr.clone(), state, handlers);
        let wired = Arc::new(WiredDatatype::new(core.clone()));
        let event_loop = EventLoop::new_registered(&wired)?;

        let arc_td = Arc::new(Self {
            core,
            event_loop: event_loop.clone(),
            active_tx_ctx: Default::default(),
            #[cfg(test)]
            tx_waiters: Default::default(),
        });

        attr.set_transactional(Arc::downgrade(&arc_td));
        Span::current().in_scope(|| event_loop.run(wired));
        Ok(arc_td)
    }

    /// Borrows the CRDT under the datatype read lock.
    pub(crate) fn read_crdt(&self) -> MappedRwLockReadGuard<'_, Crdt> {
        RwLockReadGuard::map(self.core.mutable.read(), |mutable| &mutable.crdt)
    }

    /// Checks whether this datatype is writable based on its readonly flag and state.
    ///
    /// Returns an error if:
    /// - The datatype is marked as readonly
    /// - The datatype state does not allow writes
    pub fn check_writable(&self) -> Result<(), DatatypeError> {
        use crate::errors::with_err_out;

        let state = self.get_state();
        if !state.is_read_writable() {
            return Err(with_err_out!(DatatypeError::NotWritable(
                msg::not_writable(&self.core.attr.key, state)
            )));
        }

        if self.core.attr.is_readonly {
            return Err(with_err_out!(DatatypeError::ReadonlyViolation));
        }

        Ok(())
    }

    fn check_sync_allowed(&self) -> Result<(), DatatypeError> {
        if self.core.mutable.read().get_state() == DatatypeState::Disabled {
            return Err(DatatypeError::NotWritable(msg::SYNC_DISABLED.to_owned()));
        }
        self.check_not_transaction_owner(msg::SYNC_ON_TRANSACTION_OWNER)
    }

    // A thread holding the transaction gate cannot wait for sync or deletion.
    fn check_not_transaction_owner(&self, message: &str) -> Result<(), DatatypeError> {
        if self
            .active_tx_ctx
            .read()
            .as_ref()
            .is_some_and(|active| active.owner_thread == thread::current().id())
        {
            return Err(DatatypeError::Disallowed(message.into()));
        }
        Ok(())
    }

    fn check_subscribed_state(&self, state: DatatypeState, op: &str) -> Result<(), DatatypeError> {
        if state != DatatypeState::Subscribed {
            return Err(with_err_out!(DatatypeError::NotWritable(
                msg::operation_requires_subscription(op, state)
            )));
        }
        Ok(())
    }

    pub fn execute_local_operation_as_tx(
        &self,
        tx_ctx: Arc<TransactionContext>,
        op: Operation,
    ) -> Result<ReturnType, DatatypeError> {
        self.with_local_operation_as_tx(tx_ctx, |mutable| mutable.execute_local_operation(op))
    }

    pub(crate) fn with_local_operation_as_tx<R>(
        &self,
        tx_ctx: Arc<TransactionContext>,
        action: impl FnOnce(&mut MutableDatatype) -> Result<R, DatatypeError>,
    ) -> Result<R, DatatypeError> {
        self.check_writable()?;
        self.with_local_transaction(self.begin_transaction(tx_ctx)?, || {
            // The state may have changed while waiting for the transaction gate.
            self.check_writable()?;
            // Release the mutable write lock before the transaction guard performs cleanup.
            action(&mut self.core.mutable.write())
        })
    }

    /// Runs local work and explicitly commits an owned transaction before returning success.
    /// Joined work leaves commit and rollback to its enclosing transaction.
    fn with_local_transaction<R>(
        &self,
        admission: TransactionAdmission<'_>,
        action: impl FnOnce() -> Result<R, DatatypeError>,
    ) -> Result<R, DatatypeError> {
        match admission {
            TransactionAdmission::Started(mut guard) => {
                let result = action()?;
                guard.commit()?;
                Ok(result)
            }
            TransactionAdmission::JoinedExisting => action(),
        }
    }

    #[instrument(skip_all)]
    fn end_transaction(&self, tag: Option<String>, committed: bool) -> Result<(), DatatypeError> {
        let (result, mut effects) = self.core.prepare_state_effects(|mutable| {
            match mutable.end_transaction(tag, committed) {
                Ok(push) => Ok(push),
                Err(dewa) => {
                    // Commit recovery and its handler snapshot share the same mutable boundary.
                    debug_assert!(matches!(dewa.recovery, RecoveryAction::RollbackTransaction));
                    mutable.apply_action(dewa.recovery);
                    mutable.reserve_error_notification(dewa.error.clone());
                    Err(dewa.error)
                }
            }
        });
        self.active_tx_ctx.write().take();
        effects.dispatch();
        if matches!(result, Ok(true)) {
            self.event_loop.send_push_transaction_with_best_effort();
        }
        result.map(|_| ())
    }

    fn begin_transaction(
        &self,
        tx_ctx: Arc<TransactionContext>,
    ) -> Result<TransactionAdmission<'_>, DatatypeError> {
        // Only the callback context can join. Check ownership before waiting so
        // a captured standalone handle cannot wait for its own transaction to finish.
        {
            let active = self.active_tx_ctx.read();
            if let Some(active_context) = active.as_ref() {
                if tx_ctx.has_tag() && active_context.context == tx_ctx {
                    let tag = tx_ctx.tag.clone().unwrap_or("NONE".to_owned());
                    drop(active);
                    add_span_event!("JoinedLocalTransaction", "tag" => tag);
                    return Ok(TransactionAdmission::JoinedExisting);
                }
                if active_context.owner_thread == thread::current().id() {
                    return Err(DatatypeError::Disallowed(
                        msg::REENTRANT_TRANSACTION.to_owned(),
                    ));
                }
            }
        }

        // The current local transaction keeps this mutex until cleanup is complete.
        // A waiter that receives the guard becomes the next owner directly,
        // rather than releasing it and racing through begin_transaction again.
        #[cfg(test)]
        self.tx_waiters.fetch_add(1, Ordering::SeqCst);
        let mutex_guard = self.core.tx_mutex.lock();
        #[cfg(test)]
        self.tx_waiters.fetch_sub(1, Ordering::SeqCst);

        let current = if tx_ctx.has_tag() {
            tx_ctx
        } else {
            Arc::new(TransactionContext::default())
        };
        let tag = current.tag.clone().unwrap_or("NONE".to_owned());
        let mut active = self.active_tx_ctx.write();
        debug_assert!(active.is_none());
        *active = Some(ActiveTransactionContext {
            context: current.clone(),
            owner_thread: thread::current().id(),
        });
        drop(active);
        add_span_event!("StartedLocalTransaction", "tag" => tag);
        Ok(TransactionAdmission::Started(TransactionGuard {
            datatype: self,
            context: current,
            mutex_guard: Some(mutex_guard),
            finished: false,
        }))
    }

    pub fn do_transaction<F>(
        &self,
        tx_ctx: Arc<TransactionContext>,
        tx_func: F,
    ) -> Result<(), DatatypeError>
    where
        F: FnOnce() -> Result<(), DatatypeError>,
    {
        let admission = self.begin_transaction(tx_ctx)?;
        if matches!(admission, TransactionAdmission::JoinedExisting) {
            return Err(DatatypeError::Disallowed(
                msg::NESTED_TRANSACTION.to_owned(),
            ));
        }
        self.with_local_transaction(admission, || {
            let tx_func_span = info_span!("tx_func");
            tx_func_span.in_scope(tx_func)
        })
    }

    pub fn push_transaction(&self) {
        // TODO: implement pushing transactions to remote server
    }
}

impl Drop for TransactionalDatatype {
    internal_datatype_instrument! {
    "drop_transactional_datatype",
    fn drop(&mut self) {
        self.event_loop.send_stop();
    }}
}

#[cfg(test)]
#[path = "tests/transactional.rs"]
mod tests;
