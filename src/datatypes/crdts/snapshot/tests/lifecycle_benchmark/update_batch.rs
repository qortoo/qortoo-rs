//! Measure restore, replay of accepted transactions, and saving a new Map frame.
use std::{hint::black_box, time::Instant};

use super::{
    Measurement, MeasurementMode, PAYLOAD_SEED, ROUNDS, WARMUP_ROUNDS, json_string, map_fixture,
};
use crate::{
    DataType, SnapshotCodecKind, SnapshotCompression, SnapshotLimits, SnapshotWriteOptions,
    datatypes::crdts::{Crdt, MapCrdt, SnapshotHead, snapshot::SnapshotCodec},
    operations::{Operation, transaction::Transaction},
    types::uid::Cuid,
};

const OPERATIONS_PER_TRANSACTION: usize = 32;

struct Scenario<'a> {
    payload: &'static str,
    input_head: SnapshotHead,
    output_head: SnapshotHead,
    batch: &'a [Transaction],
    options: SnapshotWriteOptions,
    input: Box<[u8]>,
    expected: Crdt,
}

fn transactions(pseudorandom: bool, mut head: SnapshotHead) -> ([Transaction; 3], SnapshotHead) {
    let mut seed = pseudorandom.then_some(PAYLOAD_SEED.wrapping_add(1));
    let batch = build_batch(0, &mut head, &mut seed);
    (batch, head)
}

pub(super) fn build_batch(
    batch_index: usize,
    head: &mut SnapshotHead,
    seed: &mut Option<u64>,
) -> [Transaction; 3] {
    let writer = Cuid::try_from("0000000000000002").unwrap();
    let (remove_prefix, remove_start, insert_prefix, insert_start, fill) =
        if batch_index.is_multiple_of(2) {
            ("live", OPERATIONS_PER_TRANSACTION, "new", 0, b'b')
        } else {
            ("new", 0, "live", OPERATIONS_PER_TRANSACTION, b'c')
        };
    let mut value = || {
        let mut value = json_string(130, seed.as_mut());
        if seed.is_none() {
            value[1..129].fill(fill);
        }
        value.as_slice().try_into().unwrap()
    };
    std::array::from_fn(|group| {
        let mut tx = Transaction::new(&writer, (batch_index * 3 + group + 1) as u64);
        head.sseq += 1;
        tx.sseq = head.sseq;
        for index in 0..OPERATIONS_PER_TRANSACTION {
            let mut op = match group {
                0 => Operation::new_map_put(format!("live-{index:05}").into(), value()),
                1 => Operation::new_map_remove(
                    format!("{remove_prefix}-{:05}", remove_start + index).into(),
                ),
                _ => Operation::new_map_put(
                    format!("{insert_prefix}-{:05}", insert_start + index)
                        .try_into()
                        .unwrap(),
                    value(),
                ),
            };
            head.lamport += 1;
            op.set_lamport(head.lamport);
            tx.push_operation(op);
        }
        tx
    })
}

pub(super) fn replay(state: &mut Crdt, start_lamport: u64, batch: &[Transaction]) -> u64 {
    let mut lamport = start_lamport;
    state
        .with_remote_batch(|batch_crdt| {
            batch
                .iter()
                .try_for_each(|tx| batch_crdt.apply_transaction(tx, &mut lamport))
        })
        .unwrap();
    lamport
}

fn check_batch_result(before: &MapCrdt, after: &MapCrdt, deletion_sseq: u64) {
    assert_eq!(after.len(), before.len());
    for index in 0..OPERATIONS_PER_TRANSACTION {
        let overwritten = format!("live-{index:05}");
        assert_ne!(
            before.shared_value(&overwritten),
            after.shared_value(&overwritten)
        );
        assert!(after.contains_key(&overwritten));
        let removed = format!("live-{:05}", index + OPERATIONS_PER_TRANSACTION);
        assert!(!after.contains_key(&removed));
        assert_eq!(after.tombstone_sseq(&removed), Some(deletion_sseq));
        assert!(after.contains_key(&format!("new-{index:05}")));
    }
    assert_eq!(
        before.shared_value("live-09999"),
        after.shared_value("live-09999")
    );
}

#[test]
#[ignore = "manual restore, update, and save benchmark; run in release mode"]
fn measure_map_snapshot_update_lifecycle() {
    run(MeasurementMode::Time);
}

#[test]
#[ignore = "manual restore, update, and save allocation benchmark; run in release mode"]
fn measure_map_snapshot_update_allocations() {
    run(MeasurementMode::Allocations);
}

fn run(mode: MeasurementMode) {
    let limits = SnapshotLimits::default();
    let fixtures = [
        map_fixture("repeated", false, false),
        map_fixture("random", true, false),
    ];
    let batches = [
        transactions(false, fixtures[0].head),
        transactions(true, fixtures[1].head),
    ];
    let mut scenarios = Vec::new();
    for (fixture, (batch, head)) in fixtures.into_iter().zip(&batches) {
        let mut expected = Crdt::Map(fixture.source.clone());
        assert_eq!(
            replay(&mut expected, fixture.head.lamport, batch),
            head.lamport
        );
        check_batch_result(&fixture.source, expected.as_map().unwrap(), batch[1].sseq);

        for compression in [SnapshotCompression::None, SnapshotCompression::Zstd1] {
            let options = SnapshotWriteOptions {
                codec: SnapshotCodecKind::Bitcode,
                compression,
            };
            scenarios.push(Scenario {
                payload: fixture.label,
                input_head: fixture.head,
                output_head: *head,
                batch,
                input: fixture.source.encode_snapshot(options, limits).unwrap(),
                expected: Crdt::Map(expected.as_map().unwrap().clone()),
                options,
            });
        }
    }

    match mode {
        MeasurementMode::Time => println!(
            "\nround\tpayload\tcompression\tinput_bytes\toutput_bytes\trestore_ns\tapply_ns\tcreate_ns\ttotal_ns"
        ),
        MeasurementMode::Allocations => println!(
            "\nround\tpayload\tcompression\tinput_bytes\toutput_bytes\tphase\tallocations\treallocations\trequested_bytes\treleased_bytes\tpeak_growth_bytes"
        ),
    }
    for round in 0..WARMUP_ROUNDS + ROUNDS {
        for offset in 0..scenarios.len() {
            let case = &scenarios[(round + offset) % scenarios.len()];

            let total = matches!(mode, MeasurementMode::Time).then(Instant::now);
            let (mut state, restore) = mode.capture(|| {
                let mut state = Crdt::new(DataType::Map);
                state
                    .restore_snapshot(black_box(&case.input), limits, Some(case.input_head))
                    .unwrap();
                state
            });
            let (lamport, apply) =
                mode.capture(|| replay(&mut state, case.input_head.lamport, case.batch));
            let (output, create) = mode.capture(|| {
                black_box(&state)
                    .encode_snapshot(case.options, limits)
                    .unwrap()
            });
            let total_ns = total.map(|start| start.elapsed().as_nanos());

            assert_eq!(lamport, case.output_head.lamport);
            assert_eq!(state.as_map(), case.expected.as_map());
            let mut verified = Crdt::new(DataType::Map);
            verified
                .restore_snapshot(&output, limits, Some(case.output_head))
                .unwrap();
            assert_eq!(verified.as_map(), case.expected.as_map());

            if round < WARMUP_ROUNDS {
                continue;
            }
            let round = round - WARMUP_ROUNDS + 1;
            let payload = case.payload;
            let compression = case.options.compression;
            let input_bytes = case.input.len();
            let output_bytes = output.len();
            let phases = [("restore", restore), ("apply", apply), ("create", create)];
            match mode {
                MeasurementMode::Time => {
                    let [
                        (_, Measurement::Time(restore)),
                        (_, Measurement::Time(apply)),
                        (_, Measurement::Time(create)),
                    ] = phases
                    else {
                        unreachable!();
                    };
                    let total_ns = total_ns.unwrap();
                    println!(
                        "{round}\t{payload}\t{compression:?}\t{input_bytes}\t{output_bytes}\t{restore}\t{apply}\t{create}\t{total_ns}"
                    );
                }
                MeasurementMode::Allocations => {
                    for (phase, measurement) in phases {
                        let Measurement::Allocations(stats) = measurement else {
                            unreachable!();
                        };
                        println!(
                            "{round}\t{payload}\t{compression:?}\t{input_bytes}\t{output_bytes}\t{phase}\t{}\t{}\t{}\t{}\t{}",
                            stats.allocations,
                            stats.reallocations,
                            stats.requested_bytes,
                            stats.released_bytes,
                            stats.peak_growth_bytes,
                        );
                    }
                }
            }
        }
    }
}
