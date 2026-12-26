use std::{
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use crate::{
    DataType, DatatypeError, DatatypeState,
    datatypes::{common::new_attribute, wired::WiredDatatype, wired_interceptor::WiredInterceptor},
    operations::{Operation, transaction::Transaction},
    types::uid::Cuid,
};

#[rstest::rstest]
#[case(false)]
#[case(true)]
fn can_preserve_writes_not_included_in_the_request(#[case] invalid_ack: bool) {
    let interceptor = WiredInterceptor::new_arc();
    let wired = WiredDatatype::new_arc_for_test(
        new_attribute!(DataType::Counter),
        DatatypeState::Subscribed,
        interceptor.clone(),
    );
    wired.with_transaction_gate(|mutable| {
        mutable
            .execute_local_operation(Operation::new_counter_increase(1))
            .unwrap();
        mutable.end_transaction(None, true).unwrap();
    });
    let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let observed = requests.clone();
    interceptor.set_before_push(move |push| {
        observed.lock().push(
            push.transactions
                .iter()
                .map(|tx| tx.cseq)
                .collect::<Vec<_>>(),
        );
    });
    let weak = Arc::downgrade(&wired);
    interceptor.set_after_pull(move |pull| {
        // This write finishes after the request was built and cannot be acknowledged
        // by that request's response, even though it is now locally committed.
        weak.upgrade().unwrap().with_transaction_gate(|mutable| {
            mutable
                .execute_local_operation(Operation::new_counter_increase(1))
                .unwrap();
            mutable.end_transaction(None, true).unwrap();
        });
        if invalid_ack {
            pull.checkpoint.cseq = 2;
            pull.checkpoint.sseq = 2;
        }
        Ok(())
    });
    let result = wired.push_pull();
    assert_eq!(result.is_err(), invalid_ack);
    {
        let mutable = wired.core.mutable.read();
        assert_eq!(mutable.op_id.cseq, 2);
        assert_eq!(mutable.crdt.as_counter().unwrap().value(), 2);
        assert_eq!(mutable.checkpoint.cseq, if invalid_ack { 0 } else { 1 });
        assert_eq!(
            mutable
                .push_buffer
                .iter()
                .map(|tx| tx.cseq)
                .collect::<Vec<_>>(),
            if invalid_ack { vec![1, 2] } else { vec![2] }
        );
    }
    interceptor.set_after_pull(|_| Ok(()));
    wired.push_pull().unwrap();
    assert_eq!(
        *requests.lock(),
        vec![vec![1], if invalid_ack { vec![1, 2] } else { vec![2] }]
    );
    let mutable = wired.core.mutable.read();
    assert_eq!(mutable.checkpoint.cseq, 2);
    assert_eq!(mutable.push_buffer.mem_size, 0);
    assert_eq!(mutable.crdt.as_counter().unwrap().value(), 2);
}

#[test]
fn can_retry_after_a_response_is_lost_without_reclaiming_its_batch() {
    let interceptor = WiredInterceptor::new_arc();
    let wired = WiredDatatype::new_arc_for_test(
        new_attribute!(DataType::Counter),
        DatatypeState::Subscribed,
        interceptor.clone(),
    );
    wired.with_transaction_gate(|mutable| {
        mutable
            .execute_local_operation(Operation::new_counter_increase(1))
            .unwrap();
        mutable.end_transaction(None, true).unwrap();
    });
    let size = wired.core.mutable.read().push_buffer.mem_size;
    interceptor
        .set_after_pull(|_| Err(DatatypeError::SyncFailed("response lost".into()).mapping()));
    assert!(wired.push_pull().is_err());
    assert_eq!(wired.core.mutable.read().checkpoint.cseq, 0);
    assert_eq!(wired.core.mutable.read().push_buffer.mem_size, size);
    interceptor.set_before_push(|push| {
        assert_eq!(push.transactions.len(), 1);
        assert_eq!(push.transactions[0].cseq, 1);
    });
    interceptor.set_after_pull(|_| Ok(()));
    wired.push_pull().unwrap();
    assert_eq!(wired.core.mutable.read().checkpoint.cseq, 1);
    assert_eq!(wired.core.mutable.read().push_buffer.mem_size, 0);
    assert_eq!(
        wired.core.mutable.read().crdt.as_counter().unwrap().value(),
        1
    );
}

#[test]
fn can_push_unsubscribing() {
    let attr = new_attribute!(DataType::Counter);
    let wired = WiredDatatype::new_arc_for_test(
        attr,
        DatatypeState::Unsubscribing,
        WiredInterceptor::new_arc(),
    );

    assert!(wired.push_if_needed());
}

#[test]
fn can_collect_a_restored_tombstone_after_transaction_rollback() {
    let interceptor = WiredInterceptor::new_arc();
    let wired = WiredDatatype::new_arc_for_test(
        new_attribute!(DataType::Map),
        DatatypeState::Subscribed,
        interceptor.clone(),
    );
    interceptor.set_after_pull(|pull| {
        let mut remove = Operation::new_map_remove("k".into());
        remove.set_lamport(5);
        let mut tx = Transaction::new(&Cuid::new(), 1);
        tx.sseq = 1;
        tx.push_operation(remove);
        pull.transactions.push(Arc::new(tx));
        pull.checkpoint.sseq = 1;
        Ok(())
    });
    wired.push_pull().unwrap();

    let gate = wired.core.tx_mutex.lock();
    wired
        .core
        .mutable
        .write()
        .execute_local_operation(Operation::new_map_put(
            "k".into(),
            b"1".as_slice().try_into().unwrap(),
        ))
        .unwrap();
    let (ready, received) = mpsc::channel();
    interceptor.set_after_pull(move |pull| {
        pull.sseq_gc_safe = 1;
        pull.checkpoint.sseq = 1;
        ready.send(()).unwrap();
        Ok(())
    });
    let worker_wired = wired.clone();
    let worker = thread::spawn(move || worker_wired.push_pull());
    received.recv_timeout(Duration::from_secs(5)).unwrap();
    {
        let mut mutable = wired.core.mutable.write();
        mutable.do_rollback();
        assert_eq!(mutable.crdt.as_map().unwrap().tombstone_sseq("k"), Some(1));
    }
    drop(gate);
    worker.join().unwrap().unwrap();
    let mutable = wired.core.mutable.read();
    assert_eq!(mutable.crdt.logical_state_bytes(), 0);
    assert_eq!(mutable.op_id.lamport, 5);
}

#[test]
fn can_preserve_remote_variable_set_after_local_transaction_rollback() {
    let attr = new_attribute!(DataType::Variable);
    let interceptor = WiredInterceptor::new_arc();
    let (response_ready_tx, response_ready_rx) = mpsc::channel();
    interceptor.set_after_pull(move |pull| {
        let remote_cuid = Cuid::try_from("0000000000000001").unwrap();
        let mut operation =
            Operation::new_variable_set(b"\"remote\"".as_slice().try_into().unwrap());
        operation.set_lamport(2);
        let mut transaction = Transaction::new(&remote_cuid, 1);
        transaction.sseq = 1;
        transaction.push_operation(operation);
        pull.transactions = vec![Arc::new(transaction)];
        pull.checkpoint.sseq = 1;
        response_ready_tx.send(()).unwrap();
        Ok(())
    });
    let wired = WiredDatatype::new_arc_for_test(attr, DatatypeState::Creating, interceptor);
    let worker_wired = wired.clone();
    let local_transaction = wired.core.tx_mutex.lock();
    wired
        .core
        .mutable
        .write()
        .execute_local_operation(Operation::new_variable_set(
            b"\"local\"".as_slice().try_into().unwrap(),
        ))
        .unwrap();
    let (finished_tx, finished_rx) = mpsc::channel();

    let worker = thread::spawn(move || {
        finished_tx.send(worker_wired.push_pull()).unwrap();
    });
    response_ready_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the backend response must arrive while the local transaction is active");
    assert!(finished_rx.try_recv().is_err());
    wired.core.mutable.write().do_rollback();

    drop(local_transaction);
    finished_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("response application must resume after the local transaction finishes")
        .unwrap();
    worker.join().unwrap();

    let mutable = wired.core.mutable.read();
    assert_eq!(mutable.crdt.as_variable().unwrap().value(), b"\"remote\"");
    assert_eq!(mutable.op_id.cseq, 0);
    assert_eq!(mutable.op_id.lamport, 2);
    assert_eq!(mutable.checkpoint.cseq, 0);
    assert_eq!(mutable.checkpoint.sseq, 1);
    assert_eq!(mutable.get_state(), DatatypeState::Subscribed);
}
