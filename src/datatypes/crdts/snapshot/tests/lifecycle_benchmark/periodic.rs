//! Apply accepted batches to a resident Map and periodically retain a new frame.
use std::{hint::black_box, time::Instant};

use super::{
    Measurement, MeasurementMode, PAYLOAD_SEED, ROUNDS, WARMUP_ROUNDS, map_fixture,
    update_batch::{build_batch, replay},
};
use crate::{
    DataType, SnapshotCodecKind, SnapshotCompression, SnapshotLimits, SnapshotWriteOptions,
    datatypes::crdts::{Crdt, SnapshotHead, snapshot::SnapshotCodec},
    operations::transaction::Transaction,
};

const BATCH_COUNT: usize = 10;

struct Workload {
    payload: &'static str,
    input: Box<[u8]>,
    input_head: SnapshotHead,
    batches: [[Transaction; 3]; BATCH_COUNT],
    final_head: SnapshotHead,
    expected: Crdt,
}

impl Workload {
    fn new(payload: &'static str, pseudorandom: bool) -> Self {
        let fixture = map_fixture(payload, pseudorandom, false);
        let options = SnapshotWriteOptions {
            codec: SnapshotCodecKind::Bitcode,
            compression: SnapshotCompression::None,
        };
        let input = fixture
            .source
            .encode_snapshot(options, SnapshotLimits::default())
            .unwrap();
        let mut expected = Crdt::Map(fixture.source);
        let mut head = fixture.head;
        let mut seed = pseudorandom.then_some(PAYLOAD_SEED.wrapping_add(1));
        let batches = std::array::from_fn(|index| build_batch(index, &mut head, &mut seed));

        let mut clock = fixture.head.lamport;
        for batch in &batches {
            clock = replay(&mut expected, clock, batch);
            let map = expected.as_map().unwrap();
            assert_eq!(map.len(), super::MAP_ENTRIES);
            assert_eq!(map.tombstone_count, batch[1].operations.len());
        }
        assert_eq!(clock, head.lamport);
        let map = expected.as_map().unwrap();
        assert!(map.contains_key("live-00032"));
        assert_eq!(
            map.tombstone_sseq("new-00000"),
            Some(batches[BATCH_COUNT - 1][1].sseq)
        );
        Self {
            payload,
            input,
            input_head: fixture.head,
            batches,
            final_head: head,
            expected,
        }
    }
}

#[test]
#[ignore = "manual periodic Map snapshot benchmark; run in release mode"]
fn measure_map_periodic_snapshot_lifecycle() {
    run(MeasurementMode::Time);
}

#[test]
#[ignore = "manual periodic Map snapshot allocation benchmark; run in release mode"]
fn measure_map_periodic_snapshot_allocations() {
    run(MeasurementMode::Allocations);
}

fn run(mode: MeasurementMode) {
    let workloads = [
        Workload::new("repeated", false),
        Workload::new("random", true),
    ];
    let mut cases = Vec::new();
    for workload in &workloads {
        for compression in [SnapshotCompression::None, SnapshotCompression::Zstd1] {
            for interval in [1, BATCH_COUNT] {
                cases.push((workload, compression, interval));
            }
        }
    }
    match mode {
        MeasurementMode::Time => println!(
            "\nround\tpayload\tcompression\tinterval\tbatches\tframes\ttotal_frame_bytes\tlast_frame_bytes\tapply_ns\tsave_ns\ttotal_ns"
        ),
        MeasurementMode::Allocations => println!(
            "\nround\tpayload\tcompression\tinterval\tbatches\tframes\ttotal_frame_bytes\tlast_frame_bytes\tbatch\tphase\tallocations\treallocations\trequested_bytes\treleased_bytes\tpeak_growth_bytes"
        ),
    }

    for round in 0..WARMUP_ROUNDS + ROUNDS {
        for offset in 0..cases.len() {
            let (workload, compression, interval) = cases[(round + offset) % cases.len()];
            sample(workload, compression, interval, round, mode);
        }
    }
}

fn sample(
    workload: &Workload,
    compression: SnapshotCompression,
    interval: usize,
    round: usize,
    mode: MeasurementMode,
) {
    let limits = SnapshotLimits::default();
    let options = SnapshotWriteOptions {
        codec: SnapshotCodecKind::Bitcode,
        compression,
    };

    // Each sample starts with an independently restored live tree.
    let mut state = Crdt::new(DataType::Map);
    state
        .restore_snapshot(&workload.input, limits, Some(workload.input_head))
        .unwrap();
    let mut clock = workload.input_head.lamport;
    let frames = BATCH_COUNT / interval;
    let mut measurements = Vec::with_capacity(BATCH_COUNT + frames);
    let mut last = None;
    let mut total_frame_bytes = 0;
    let start = matches!(mode, MeasurementMode::Time).then(Instant::now);

    for (index, batch) in workload.batches.iter().enumerate() {
        let batch_number = index + 1;
        let (next_clock, apply) = mode.capture(|| replay(&mut state, clock, batch));
        clock = next_clock;
        measurements.push((batch_number, "apply", apply));
        if batch_number.is_multiple_of(interval) {
            let ((), save) = mode.capture(|| {
                let frame = black_box(&state).encode_snapshot(options, limits).unwrap();
                total_frame_bytes += frame.len();
                last = Some(frame);
            });
            measurements.push((batch_number, "save", save));
        }
    }
    let elapsed = start.map(|start| start.elapsed().as_nanos());

    assert_eq!(clock, workload.final_head.lamport);
    assert_eq!(state.as_map(), workload.expected.as_map());
    let last = last.unwrap();
    let mut restored = Crdt::new(DataType::Map);
    restored
        .restore_snapshot(&last, limits, Some(workload.final_head))
        .unwrap();
    assert_eq!(restored.as_map(), workload.expected.as_map());
    if round < WARMUP_ROUNDS {
        return;
    }

    let round = round - WARMUP_ROUNDS + 1;
    let payload = workload.payload;
    let last_frame_bytes = last.len();
    match mode {
        MeasurementMode::Time => {
            let mut apply_ns = 0;
            let mut save_ns = 0;
            for (_, phase, measurement) in measurements {
                let Measurement::Time(ns) = measurement else {
                    unreachable!();
                };
                match phase {
                    "apply" => apply_ns += ns,
                    _ => save_ns += ns,
                }
            }
            let total_ns = elapsed.unwrap();
            println!(
                "{round}\t{payload}\t{compression:?}\t{interval}\t{BATCH_COUNT}\t{frames}\t{total_frame_bytes}\t{last_frame_bytes}\t{apply_ns}\t{save_ns}\t{total_ns}"
            );
        }
        MeasurementMode::Allocations => {
            for (batch, phase, measurement) in measurements {
                let Measurement::Allocations(stats) = measurement else {
                    unreachable!();
                };
                println!(
                    "{round}\t{payload}\t{compression:?}\t{interval}\t{BATCH_COUNT}\t{frames}\t{total_frame_bytes}\t{last_frame_bytes}\t{batch}\t{phase}\t{}\t{}\t{}\t{}\t{}",
                    stats.allocations,
                    stats.reallocations,
                    stats.requested_bytes,
                    stats.released_bytes,
                    stats.peak_growth_bytes
                );
            }
        }
    }
}
