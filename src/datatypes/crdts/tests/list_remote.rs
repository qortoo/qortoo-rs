//! Measure the transaction boundary used by a reader after decoding a pull.
use std::time::Instant;

use super::{
    Crdt, ElementId, GarbageCollect, ListCrdt, Operation, Transaction, check, json, timestamp,
};

const ELEMENTS: usize = 256;
const NEWER: u64 = 1000;

#[derive(Clone, Copy, Debug)]
enum Case {
    Insert,
    ConcurrentInsert,
    TombstoneInsert,
    Update,
    WinningUpdate,
    LosingUpdate,
    Delete,
    ConcurrentDelete,
}

fn transaction(writer: u8, seq: u64, sseq: u64, clock: u64, mut op: Operation) -> Transaction {
    let mut tx = Transaction::new(timestamp(writer, clock).cuid(), seq);
    tx.sseq = sseq;
    op.set_lamport(clock);
    tx.push_operation(op);
    tx
}

struct Fixture {
    crdt: Crdt,
    clock: u64,
    prior_sseq: u64,
    txs: Vec<Transaction>,
    expected: Vec<String>,
}

fn fixture(case: Case, size: usize, width: usize) -> Fixture {
    use Case::*;
    let seed = timestamp(1, 1);
    let ids = |from: usize, count: usize| {
        (from..from + count)
            .map(|i| ElementId::new(&seed, i as u32))
            .collect::<Vec<_>>()
    };
    let strings = |prefix: char, count: usize| {
        (0..count)
            .map(|i| format!(r#""{prefix}{i:061}""#))
            .collect::<Vec<_>>()
    };
    let mut expected = strings('s', size);
    let incoming = strings('v', ELEMENTS);
    let prior = strings('p', size);
    let insert = |values: &[String]| {
        Operation::new_list_insert(None, values.iter().map(|v| json(v)).collect())
    };
    let update = |start, values: &[String]| {
        Operation::new_list_update(
            ids(start, values.len())
                .into_iter()
                .zip(values.iter().map(|v| json(v)))
                .collect(),
        )
        .unwrap()
    };
    let mut crdt = Crdt::List(ListCrdt::default());
    let mut clock = 0;
    crdt.apply_remote_transaction(&transaction(1, 1, 1, 1, insert(&expected)), &mut clock)
        .unwrap();
    // A second writer edits the same base independently. Its newer prefix
    // forces a full scan on every incoming head insertion, even after deletion.
    let mut sseq = 1;
    let mut prepare = |stamp, op| {
        sseq += 1;
        crdt.apply_remote_transaction(&transaction(2, sseq - 1, sseq, stamp, op), &mut clock)
            .unwrap();
    };
    match case {
        ConcurrentInsert | TombstoneInsert => {
            prepare(NEWER, insert(&prior));
            if matches!(case, TombstoneInsert) {
                let ts = timestamp(2, NEWER);
                prepare(
                    NEWER + 1,
                    Operation::new_list_delete(
                        (0..size).map(|i| ElementId::new(&ts, i as u32)).collect(),
                    )
                    .unwrap(),
                );
            } else {
                expected.splice(..0, prior);
            }
        }
        WinningUpdate | LosingUpdate => {
            prepare(
                if matches!(case, WinningUpdate) {
                    2
                } else {
                    NEWER
                },
                update(0, &prior[..ELEMENTS]),
            );
            expected[..ELEMENTS].clone_from_slice(&prior[..ELEMENTS]);
        }
        ConcurrentDelete => prepare(NEWER, Operation::new_list_delete(ids(0, ELEMENTS)).unwrap()),
        _ => {}
    }
    let txs: Vec<_> = incoming
        .chunks_exact(width)
        .enumerate()
        .map(|(i, values)| {
            let start = i * width;
            let op = match case {
                Insert | ConcurrentInsert | TombstoneInsert => insert(values),
                Update | WinningUpdate | LosingUpdate => update(start, values),
                Delete | ConcurrentDelete => Operation::new_list_delete(ids(start, width)).unwrap(),
            };
            let seq = i as u64 + 1;
            transaction(3, seq, sseq + seq, seq + 2, op)
        })
        .collect();
    match case {
        Insert | ConcurrentInsert | TombstoneInsert => {
            let at = if matches!(case, ConcurrentInsert) {
                size
            } else {
                0
            };
            expected.splice(
                at..at,
                incoming.chunks_exact(width).rev().flatten().cloned(),
            );
        }
        Update | WinningUpdate => expected[..ELEMENTS].clone_from_slice(&incoming),
        LosingUpdate => {}
        Delete | ConcurrentDelete => {
            expected.drain(..ELEMENTS);
        }
    }
    Fixture {
        crdt,
        clock,
        prior_sseq: sseq,
        txs,
        expected,
    }
}

fn sample(case: Case, size: usize, width: usize) -> u128 {
    let Fixture {
        mut crdt,
        mut clock,
        prior_sseq,
        txs,
        expected,
    } = fixture(case, size, width);
    let expected_clock = clock.max(txs.len() as u64 + 2);
    let start = Instant::now();
    for tx in &txs {
        crdt.apply_remote_transaction(tx, &mut clock).unwrap();
    }
    let elapsed = start.elapsed().as_nanos();
    assert_eq!(clock, expected_clock);
    let expected: Vec<_> = expected.iter().map(String::as_str).collect();
    let list = crdt.as_list().unwrap();
    check(list, &expected);
    let deleted = match case {
        Case::Delete | Case::ConcurrentDelete => ELEMENTS,
        Case::TombstoneInsert => size,
        _ => 0,
    };
    assert_eq!(list.nodes.iter().count(), expected.len() + deleted);
    // A repeated delete can leave stale candidates. Only the latest approval
    // on each tombstone determines when it may be reclaimed.
    for (index, (_, node)) in list.nodes.iter().take(deleted).enumerate() {
        let approval = if matches!(case, Case::TombstoneInsert) {
            prior_sseq
        } else {
            prior_sseq + 1 + (index / width) as u64
        };
        assert_eq!(node.sseq, Some(approval));
    }
    if matches!(case, Case::ConcurrentDelete) {
        let before = crdt.logical_state_bytes();
        crdt.collect_tombstones(prior_sseq);
        assert_eq!(crdt.logical_state_bytes(), before);
    }
    crdt.collect_tombstones(prior_sseq + txs.len() as u64);
    let list = crdt.as_list().unwrap();
    check(list, &expected);
    assert_eq!(list.nodes.iter().count(), expected.len());
    assert_eq!(list.nodes.candidate_count(), 0);
    elapsed
}

#[test]
fn can_validate_remote_list_workloads() {
    for case in CASES {
        for width in [1, 16] {
            sample(case, ELEMENTS, width);
        }
    }
}

const CASES: [Case; 8] = [
    Case::Insert,
    Case::ConcurrentInsert,
    Case::TombstoneInsert,
    Case::Update,
    Case::WinningUpdate,
    Case::LosingUpdate,
    Case::Delete,
    Case::ConcurrentDelete,
];

#[cfg(not(debug_assertions))]
#[test]
#[ignore = "manual List remote apply benchmark; run in release mode"]
fn can_measure_remote_list_apply() {
    // Start on a fresh line even when libtest prints the test name without a newline.
    println!("\nlist-apply,seed_size,case,width,operations,round,elapsed_ns");
    for size in [4096, 16384] {
        for case in CASES {
            for width in [1, 16] {
                // Round zero is the warmup and must be excluded from statistics.
                for round in 0..=10 {
                    let ns = sample(case, size, width);
                    println!(
                        "list-apply,{size},{case:?},{width},{},{round},{ns}",
                        ELEMENTS / width
                    );
                }
            }
        }
    }
}
