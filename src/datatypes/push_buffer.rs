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
mod tests_push_buffer {
    use std::sync::Arc;

    use tracing::{info, instrument};

    use crate::{
        DatatypeError,
        datatypes::{
            option::DatatypeOption,
            push_buffer::{MemoryPushBuffer, PushBuffer},
        },
        operations::{Operation, body::OperationBody, transaction::Transaction},
        types::operation_id::OperationId,
    };

    #[test]
    #[instrument]
    fn can_enque_from_push_buffer() {
        const MAX_SIZE: u64 = 1_000_000;
        let option = Arc::new(DatatypeOption::new(MAX_SIZE));
        let mut push_buffer = MemoryPushBuffer::new(option);
        assert_eq!(push_buffer.mem_size, 0);
        assert_eq!(push_buffer.first_cseq, 0);
        assert_eq!(push_buffer.last_cseq, 0);

        let mut op_id = OperationId::new();
        let cseq = op_id.next_cseq();
        let tx = Arc::new(Transaction::new(&op_id.cuid, cseq));
        let tx_size = tx.size();
        assert!(push_buffer.enqueue(tx).is_ok());
        assert_eq!(push_buffer.mem_size, tx_size);
        assert_eq!(push_buffer.first_cseq, 1);
        assert_eq!(push_buffer.last_cseq, 1);

        for _ in 0..9 {
            let cseq = op_id.next_cseq();
            let tx = Arc::new(Transaction::new(&op_id.cuid, cseq));
            assert!(push_buffer.enqueue(tx).is_ok());
        }
        assert_eq!(push_buffer.mem_size, tx_size * 10);
        assert_eq!(push_buffer.first_cseq, 1);
        assert_eq!(push_buffer.last_cseq, 10);

        let mut op_id2 = OperationId::new();
        let cseq2 = op_id2.next_cseq();
        let tx_not_sequential = Arc::new(Transaction::new(&op_id2.cuid, cseq2));
        let result = push_buffer.enqueue(tx_not_sequential);
        assert!(matches!(
            result.unwrap_err().error,
            DatatypeError::Internal(_)
        ));

        loop {
            let cseq = op_id.next_cseq();
            let tx = Arc::new(Transaction::new(&op_id.cuid, cseq));
            if push_buffer.mem_size + tx.size() > MAX_SIZE {
                assert_eq!(
                    push_buffer.enqueue(tx).unwrap_err().error,
                    DatatypeError::PushBufferExceededMaxMemSize
                );
                break;
            }
            assert!(push_buffer.enqueue(tx).is_ok());
        }
    }

    #[test]
    #[instrument]
    fn can_send_and_acknowledge_a_prefix_of_the_push_buffer() {
        const MAX_PUSH_SIZE: u64 = 1_000_000;

        let option = Arc::new(DatatypeOption::default());
        let mut push_buffer = MemoryPushBuffer::new(option);
        let mut op_id = OperationId::new();
        let cseq = op_id.next_cseq();
        let tx = Arc::new(Transaction::new(&op_id.cuid, cseq));
        let tx_size = tx.size();
        assert!(push_buffer.enqueue(tx).is_ok());
        for _ in 1..100 {
            let cseq = op_id.next_cseq();
            let tx = Arc::new(Transaction::new(&op_id.cuid, cseq));
            assert!(push_buffer.enqueue(tx).is_ok());
        }
        assert_eq!(push_buffer.mem_size, tx_size * 100);
        assert_eq!(push_buffer.first_cseq, 1);
        assert_eq!(push_buffer.last_cseq, 100);

        let (push_transactions, push_tx_size) = push_buffer
            .get_pushing_transactions(50, MAX_PUSH_SIZE)
            .unwrap();
        info!("push_buffer: {push_buffer} {push_tx_size}");
        assert_eq!(push_transactions.len(), 51);
        assert_eq!(push_tx_size, tx_size * 51);
        assert_eq!(push_transactions.first().unwrap().cseq, 50);

        let (push_transactions, push_tx_size) = push_buffer
            .get_pushing_transactions(50, tx_size * 10)
            .unwrap();
        assert_eq!(push_transactions.len(), 10);
        assert_eq!(push_tx_size, tx_size * 10);
        assert_eq!(push_transactions.first().unwrap().cseq, 50);

        let (push_transactions, push_tx_size) = push_buffer
            .get_pushing_transactions(101, MAX_PUSH_SIZE)
            .unwrap();
        assert_eq!(push_transactions.len(), 0);
        assert_eq!(push_tx_size, 0);

        push_buffer.dequeue_pushed_transactions(50, std::iter::empty(), |_, _, _| unreachable!());
        assert_eq!(push_buffer.iter().count(), 50);
        info!("push_buffer: {push_buffer}");
        push_buffer.dequeue_pushed_transactions(0, std::iter::empty(), |_, _, _| unreachable!());
        assert_eq!(push_buffer.iter().count(), 50);
        push_buffer.dequeue_pushed_transactions(101, std::iter::empty(), |_, _, _| unreachable!());
        assert_eq!(push_buffer.iter().count(), 0);
        info!("push_buffer: {push_buffer}");

        assert_eq!(push_buffer.mem_size, 0);
        assert_eq!(push_buffer.first_cseq, 0);
        assert_eq!(push_buffer.last_cseq, 100);
        let duplicate = Arc::new(Transaction::new(&op_id.cuid, 100));
        assert!(push_buffer.enqueue(duplicate).is_err());
        let next = Arc::new(Transaction::new(&op_id.cuid, 101));
        assert!(push_buffer.enqueue(next).is_ok());
        assert_eq!(push_buffer.first_cseq, 101);
        assert_eq!(push_buffer.last_cseq, 101);
    }

    #[test]
    fn can_pair_sparse_deletions_with_history_across_retries_and_partial_acknowledgements() {
        let writer = OperationId::new().cuid;
        let mut buffer = MemoryPushBuffer::new(Arc::new(DatatypeOption::default()));
        for cseq in 1..=4 {
            let mut tx = Transaction::new(&writer, cseq);
            for key in ["a", "b"] {
                tx.push_operation(Operation::new_map_put(
                    key.into(),
                    b"1".as_slice().try_into().unwrap(),
                ));
                if cseq % 2 == 0 {
                    tx.push_operation(Operation::new_map_remove(key.into()));
                }
            }
            buffer.enqueue(Arc::new(tx)).unwrap();
        }
        assert_eq!(buffer.deletions.len(), 2);
        for _ in 0..2 {
            let (sent, size) = buffer.get_pushing_transactions(1, u64::MAX).unwrap();
            assert_eq!(sent.len(), 4);
            assert_eq!(size, sent.iter().map(|tx| tx.size()).sum::<u64>());
        }
        let mut seen = Vec::new();
        let mut record = |cuid: &_, op: &Operation, sseq| {
            assert_eq!(cuid, &writer);
            let OperationBody::MapRemove(body) = &op.body else {
                panic!("expected a Map removal");
            };
            seen.push((body.key.to_string(), sseq));
        };
        buffer.dequeue_pushed_transactions(2, [3, 5].into_iter(), &mut record);
        buffer.dequeue_pushed_transactions(2, std::iter::empty(), |_, _, _| unreachable!());
        assert_eq!(buffer.deletions.len(), 1);
        assert_eq!(
            buffer.mem_size,
            buffer.iter().map(|tx| tx.size()).sum::<u64>()
        );
        buffer.dequeue_pushed_transactions(4, [6, 9].into_iter(), record);
        assert_eq!(
            seen,
            [
                ("a".into(), 5),
                ("b".into(), 5),
                ("a".into(), 9),
                ("b".into(), 9)
            ]
        );
        assert!(buffer.deletions.is_empty());
        assert_eq!(buffer.mem_size, 0);
    }

    #[test]
    fn can_discard_snapshot_deletions_without_approving_or_retaining_them() {
        let writer = OperationId::new().cuid;
        let mut tx = Transaction::new(&writer, 1);
        tx.push_operation(Operation::new_map_remove("a".into()));
        let mut buffer = MemoryPushBuffer::new(Arc::new(DatatypeOption::new(0)));
        buffer.enqueue(Arc::new(tx)).unwrap();
        let mut rejected = Transaction::new(&writer, 2);
        rejected.push_operation(Operation::new_map_remove("b".into()));
        rejected.set_tag(Some(
            "x".repeat(buffer.option.max_mem_size_of_push_buffer as usize),
        ));
        assert!(matches!(
            buffer.enqueue(Arc::new(rejected)).unwrap_err().error,
            DatatypeError::PushBufferExceededMaxMemSize
        ));
        buffer.dequeue_pushed_transactions(1, std::iter::empty(), |_, _, _| unreachable!());
        assert!(buffer.deletions.is_empty());
        assert!(buffer.is_empty());
    }
}
