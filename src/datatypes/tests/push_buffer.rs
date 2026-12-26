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
