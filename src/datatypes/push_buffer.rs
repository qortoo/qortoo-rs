use std::{collections::VecDeque, fmt::Display, sync::Arc};

use crate::{
    DatatypeError,
    datatypes::option::DatatypeOption,
    errors::datatypes::{DatatypeErrorWithAction, InternalReason},
    operations::{Operation, transaction::Transaction},
    types::uid::Cuid,
};

pub trait PushBuffer {
    /// Enqueues a committed transaction.
    ///
    /// Errors are returned with their routing actions already resolved, because the
    /// `NonSequentialCseq` reason would lose its routing override once erased into
    /// `DatatypeError::Internal`. The routing pairs themselves are still defined in the
    /// errors module (`InternalReason::mapping` / `DatatypeError::mapping`).
    fn enqueue(&mut self, tx: Arc<Transaction>) -> Result<(), DatatypeErrorWithAction>;
    fn get_pushing_transactions(
        &mut self,
        cseq: u64,
        max_mem_size: u64,
    ) -> Result<(Vec<Arc<Transaction>>, u64), DatatypeError>;
    /// Dequeues pushed transactions acknowledged by the server through `upto_cseq`.
    /// Calls `on_delete` for each deletion with a known server sequence.
    fn dequeue_pushed_transactions(
        &mut self,
        upto_cseq: u64,
        pushed_sseqs: impl Iterator<Item = u64>,
        on_delete: impl FnMut(&Cuid, &Operation, u64),
    );
}

#[derive(Debug)]
struct BufferedTransaction {
    tx: Arc<Transaction>,
    size: u64,
}

#[derive(Debug)]
pub struct MemoryPushBuffer {
    transactions: VecDeque<BufferedTransaction>,
    // Sparse, in cseq order. Each position refers to the immutable buffered transaction.
    deletions: VecDeque<(u64, Box<[usize]>)>,
    pub mem_size: u64,
    pub option: Arc<DatatypeOption>,
    /// First buffered cseq, or zero when no transactions remain.
    pub first_cseq: u64,
    /// Last accepted cseq, retained even when all buffered transactions are removed.
    pub last_cseq: u64,
}

impl MemoryPushBuffer {
    pub fn new(option: Arc<DatatypeOption>) -> Self {
        Self {
            transactions: VecDeque::new(),
            deletions: VecDeque::new(),
            option,
            mem_size: 0u64,
            first_cseq: 0u64,
            last_cseq: 0u64,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.transactions.is_empty()
    }

    /// Returns an iterator over the transactions in the push buffer.
    #[cfg(test)]
    pub fn iter(&self) -> impl Iterator<Item = &Arc<Transaction>> {
        self.transactions.iter().map(|entry| &entry.tx)
    }
}

impl PushBuffer for MemoryPushBuffer {
    fn enqueue(&mut self, tx: Arc<Transaction>) -> Result<(), DatatypeErrorWithAction> {
        if self.last_cseq != 0 && self.last_cseq + 1 != tx.cseq {
            return Err(InternalReason::NonSequentialCseq.mapping());
        }
        let mut delete_positions = Vec::new();
        let size = tx.size_with_deletions(|index| delete_positions.push(index));
        if self.mem_size + size > self.option.max_mem_size_of_push_buffer {
            return Err(DatatypeError::PushBufferExceededMaxMemSize.mapping());
        }
        if self.first_cseq == 0 {
            self.first_cseq = tx.cseq;
        }
        self.last_cseq = tx.cseq;
        if !delete_positions.is_empty() {
            self.deletions
                .push_back((tx.cseq, delete_positions.into_boxed_slice()));
        }
        self.mem_size += size;
        self.transactions
            .push_back(BufferedTransaction { tx, size });
        Ok(())
    }

    fn get_pushing_transactions(
        &mut self,
        cseq: u64,
        max_mem_size: u64,
    ) -> Result<(Vec<Arc<Transaction>>, u64), DatatypeError> {
        let mut popped = vec![];
        if cseq == 0 || cseq < self.first_cseq {
            return Err(InternalReason::GetPushingTransactions.into_error());
        }

        let mut total_size: u64 = 0;
        let index = (cseq - self.first_cseq) as usize;
        if self.transactions.len() <= index {
            return Ok((popped, total_size));
        }

        for entry in self.transactions.range(index..) {
            let size = entry.size;
            if !popped.is_empty() && size > max_mem_size.saturating_sub(total_size) {
                break;
            }
            total_size += size;
            popped.push(entry.tx.clone());
        }
        Ok((popped, total_size))
    }

    fn dequeue_pushed_transactions(
        &mut self,
        upto_cseq: u64,
        mut pushed_sseqs: impl Iterator<Item = u64>,
        mut on_delete: impl FnMut(&Cuid, &Operation, u64),
    ) {
        // Process only acknowledged transactions in cseq order.
        while self
            .transactions
            .front()
            .is_some_and(|entry| entry.tx.cseq <= upto_cseq)
        {
            // Remove the transaction and deduct its cached size.
            let BufferedTransaction { tx, size } = self.transactions.pop_front().unwrap();
            self.mem_size -= size;

            // Check whether any buffered deletions remain.
            let Some(&(next_delete, _)) = self.deletions.front() else {
                continue;
            };

            // Keep sseqs aligned by consuming one even for writes preceding a deletion.
            // Snapshots provide no per-transaction sseqs.
            let sseq = pushed_sseqs.next();

            // Invoke the callback only for deletions with a known sseq.
            if tx.cseq == next_delete {
                let (_, delete_positions) = self.deletions.pop_front().unwrap();
                if let Some(sseq) = sseq {
                    for &index in &delete_positions {
                        on_delete(&tx.cuid, &tx.operations[index], sseq);
                    }
                }
            }
        }

        // Track the first remaining cseq, or zero if the buffer is empty.
        self.first_cseq = self.transactions.front().map_or(0, |entry| entry.tx.cseq);
    }
}

impl Display for MemoryPushBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "PushBuffer(mem_size: {}, cseq: #{}-#{} [{}])",
            self.mem_size,
            self.first_cseq,
            self.last_cseq,
            self.transactions.len(),
        )
    }
}

#[cfg(test)]
#[path = "tests/push_buffer.rs"]
mod tests;
