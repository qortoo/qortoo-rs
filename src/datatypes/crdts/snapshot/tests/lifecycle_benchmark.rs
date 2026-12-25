//! Manual measurements of the real snapshot codecs.

#[cfg(all(feature = "snapshot-bitcode", feature = "snapshot-zstd"))]
mod codec_stages;
#[cfg(all(feature = "snapshot-bitcode", feature = "snapshot-zstd"))]
mod periodic;
#[cfg(all(feature = "snapshot-bitcode", feature = "snapshot-zstd", unix))]
mod relay;
#[cfg(all(feature = "snapshot-bitcode", feature = "snapshot-zstd"))]
mod update_batch;
use std::{hint::black_box, mem, time::Instant};

use super::allocation_tracking::{Allocations, track};
use crate::{
    SnapshotCodecKind, SnapshotCompression, SnapshotLimits, SnapshotWriteOptions,
    datatypes::crdts::{
        SnapshotHead, counter_crdt::CounterCrdt, map_crdt::MapCrdt, snapshot::SnapshotCodec,
        timed_node::TimedNode, variable_crdt::VariableCrdt,
    },
    types::{timestamp::Timestamp, uid::Cuid},
};

const VARIABLE_JSON_BYTES: usize = 1_048_576;
const MAP_ENTRIES: usize = 10_000;
const PAYLOAD_SEED: u64 = 0x3de1_9c0d_f2e4_01bf;
const WARMUP_ROUNDS: usize = 8;
const ROUNDS: usize = 40;

fn json_string(bytes: usize, random_state: Option<&mut u64>) -> Vec<u8> {
    // Match the subscription fixture's printable ASCII, quotes, and seed.
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut json = vec![b'a'; bytes];
    if let Some(state) = random_state {
        for ch in &mut json[1..bytes - 1] {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            *ch = ALPHABET[(*state % ALPHABET.len() as u64) as usize];
        }
    }
    json[0] = b'"';
    json[bytes - 1] = b'"';
    json
}

#[derive(Clone, Copy)]
enum MeasurementMode {
    Time,
    Allocations,
}

enum Measurement {
    Time(u128),
    Allocations(Allocations),
}

impl MeasurementMode {
    fn capture<T>(self, action: impl FnOnce() -> T) -> (T, Measurement) {
        match self {
            Self::Time => {
                let start = Instant::now();
                let result = action();
                (result, Measurement::Time(start.elapsed().as_nanos()))
            }
            Self::Allocations => {
                let (result, stats) = track(action);
                (result, Measurement::Allocations(stats))
            }
        }
    }
}

struct Sample {
    frame_bytes: usize,
    phases: [(&'static str, Measurement); 6],
}

fn measure<T: SnapshotCodec>(
    source: &T,
    mut current: T,
    head: SnapshotHead,
    options: SnapshotWriteOptions,
    validate: impl FnOnce(&T, &T),
    mode: MeasurementMode,
) -> Sample {
    let limits = SnapshotLimits::default();

    let (frame, create) =
        mode.capture(|| black_box(source).encode_snapshot(options, limits).unwrap());
    let frame_bytes = frame.len();
    let (candidate, decode) =
        mode.capture(|| T::decode_snapshot(black_box(&frame), limits, Some(head)).unwrap());

    // The production replacement drops the old state in place. Retain it here
    // so installation and releasing the displaced allocation can be measured separately.
    let (displaced, install) =
        mode.capture(|| mem::replace(black_box(&mut current), black_box(candidate)));
    let ((), displaced_drop) = mode.capture(|| drop(black_box(displaced)));
    let ((), frame_drop) = mode.capture(|| drop(black_box(frame)));

    // Validate state and replication metadata after the input frame is gone.
    validate(&current, source);
    let ((), restored_drop) = mode.capture(|| drop(black_box(current)));

    Sample {
        frame_bytes,
        phases: [
            ("create", create),
            ("decode", decode),
            ("install", install),
            ("displaced_drop", displaced_drop),
            ("frame_drop", frame_drop),
            ("restored_drop", restored_drop),
        ],
    }
}

#[test]
#[ignore = "manual snapshot lifecycle benchmark; run in release mode"]
fn measure_variable_snapshot_lifecycle() {
    run_variable(MeasurementMode::Time);
}

#[test]
#[ignore = "manual snapshot allocation benchmark; run in release mode"]
fn measure_variable_snapshot_allocations() {
    run_variable(MeasurementMode::Allocations);
}

#[test]
#[ignore = "manual snapshot lifecycle benchmark; run in release mode"]
fn measure_counter_snapshot_lifecycle() {
    run_counter(MeasurementMode::Time);
}

#[test]
#[ignore = "manual snapshot allocation benchmark; run in release mode"]
fn measure_counter_snapshot_allocations() {
    run_counter(MeasurementMode::Allocations);
}

#[test]
#[ignore = "manual snapshot lifecycle benchmark; run in release mode"]
fn measure_map_snapshot_lifecycle() {
    run_map(MeasurementMode::Time);
}

#[test]
#[ignore = "manual snapshot allocation benchmark; run in release mode"]
fn measure_map_snapshot_allocations() {
    run_map(MeasurementMode::Allocations);
}

struct Fixture<T> {
    label: &'static str,
    source: T,
    logical_bytes: u64,
    head: SnapshotHead,
}

fn run_variable(mode: MeasurementMode) {
    let writer = Cuid::try_from("0000000000000001").unwrap();
    let ts = Timestamp::new(2, &writer);
    let old_ts = Timestamp::new(1, &writer);
    let mut old_json = json_string(VARIABLE_JSON_BYTES, None);
    old_json[1] = b'b';
    let mut seed = PAYLOAD_SEED;
    let fixtures =
        [("repeated", None), ("random", Some(&mut seed))].map(|(label, state)| Fixture {
            label,
            source: VariableCrdt::new(
                json_string(VARIABLE_JSON_BYTES, state)
                    .as_slice()
                    .try_into()
                    .unwrap(),
                &ts,
            ),
            logical_bytes: VARIABLE_JSON_BYTES as u64,
            head: SnapshotHead {
                sseq: 2,
                lamport: 2,
            },
        });
    run(
        "variable",
        &fixtures,
        || VariableCrdt::new(old_json.as_slice().try_into().unwrap(), &old_ts),
        |actual, expected| assert_eq!(actual, expected),
        mode,
    );
}

fn run_counter(mode: MeasurementMode) {
    let fixtures = [("empty", 0), ("small", 1), ("wide", i64::MAX)].map(|(label, value)| {
        let mut source = CounterCrdt::default();
        source.increase_by(value);
        let clock = u64::from(value != 0);
        Fixture {
            label,
            source,
            logical_bytes: size_of::<i64>() as u64,
            head: SnapshotHead {
                sseq: clock,
                lamport: clock,
            },
        }
    });
    run(
        "counter",
        &fixtures,
        CounterCrdt::default,
        |actual, expected| assert_eq!(actual.value(), expected.value()),
        mode,
    );
}

fn map_fixture(label: &'static str, pseudorandom: bool, retained: bool) -> Fixture<MapCrdt> {
    map_fixture_with(label, pseudorandom, retained, MAP_ENTRIES, 1, "")
}

fn map_fixture_with(
    label: &'static str,
    pseudorandom: bool,
    retained: bool,
    entries: usize,
    writers: usize,
    prefix: &str,
) -> Fixture<MapCrdt> {
    let writers: Vec<_> = (1..=writers)
        .map(|id| Cuid::try_from(format!("{id:016x}").as_str()).unwrap())
        .collect();
    let mut source = MapCrdt::default();
    let mut seed = PAYLOAD_SEED;
    for index in 0..entries {
        let writer = &writers[index % writers.len()];
        let value = json_string(130, pseudorandom.then_some(&mut seed));
        source
            .replace(
                format!("{prefix}live-{index:05}").into(),
                Some(TimedNode::live(
                    Timestamp::new((2 * index + 1) as u64, writer),
                    value.as_slice().try_into().unwrap(),
                )),
            )
            .unwrap();
        if retained {
            source
                .replace(
                    format!("{prefix}removed-{index:05}").into(),
                    Some(TimedNode::tombstone(
                        Timestamp::new((2 * entries + index + 1) as u64, writer),
                        Some(2),
                    )),
                )
                .unwrap();
        }
    }
    assert_eq!(source.len(), entries);
    Fixture {
        label,
        logical_bytes: source.logical_state_bytes(),
        head: SnapshotHead {
            sseq: 2,
            lamport: (3 * entries) as u64,
        },
        source,
    }
}

fn run_map(mode: MeasurementMode) {
    let fixtures = [
        map_fixture("repeated-retained", false, true),
        map_fixture("repeated-reclaimed", false, false),
        map_fixture("random-retained", true, true),
        map_fixture("random-reclaimed", true, false),
    ];

    // Decode the same uncompressed fixture before every sample so the displaced
    // 10,000-entry Map owns separate nodes and values with a fixed footprint.
    let previous = &fixtures[1];
    let codec = [1, 2]
        .into_iter()
        .find_map(SnapshotCodecKind::from_id)
        .unwrap();
    let limits = SnapshotLimits::default();
    let options = SnapshotWriteOptions {
        codec,
        compression: SnapshotCompression::None,
    };
    let previous_frame = previous.source.encode_snapshot(options, limits).unwrap();
    run(
        "map",
        &fixtures,
        || MapCrdt::decode_snapshot(&previous_frame, limits, Some(previous.head)).unwrap(),
        |actual, expected| assert_eq!(actual, expected),
        mode,
    );
}

fn run<T: SnapshotCodec>(
    datatype: &str,
    fixtures: &[Fixture<T>],
    displaced: impl Fn() -> T,
    validate: impl Fn(&T, &T),
    mode: MeasurementMode,
) {
    let mut cases = Vec::new();
    for codec in [1, 2].into_iter().filter_map(SnapshotCodecKind::from_id) {
        for compression in [0, 1].into_iter().filter_map(SnapshotCompression::from_id) {
            let options = SnapshotWriteOptions { codec, compression };
            cases.extend(fixtures.iter().map(|fixture| (fixture, options)));
        }
    }

    match mode {
        MeasurementMode::Time => println!(
            "\nround\tdatatype\tfixture\tcodec\tcompression\tlogical_state_bytes\tframe_bytes\tcreate_ns\tdecode_ns\tinstall_ns\tdisplaced_drop_ns\tframe_drop_ns\trestored_drop_ns"
        ),
        MeasurementMode::Allocations => println!(
            "\nround\tdatatype\tfixture\tcodec\tcompression\tlogical_state_bytes\tframe_bytes\tphase\tallocations\treallocations\trequested_bytes\treleased_bytes\tpeak_growth_bytes"
        ),
    }
    for round in 0..WARMUP_ROUNDS + ROUNDS {
        // Rotate the start case so one policy does not always run first.
        for offset in 0..cases.len() {
            let (fixture, options) = cases[(round + offset) % cases.len()];
            let sample = measure(
                &fixture.source,
                displaced(),
                fixture.head,
                options,
                &validate,
                mode,
            );
            if round >= WARMUP_ROUNDS {
                print_sample(
                    round - WARMUP_ROUNDS + 1,
                    datatype,
                    fixture,
                    options,
                    sample,
                    mode,
                );
            }
        }
    }
}

fn print_sample<T>(
    round: usize,
    datatype: &str,
    fixture: &Fixture<T>,
    options: SnapshotWriteOptions,
    sample: Sample,
    mode: MeasurementMode,
) {
    let width = sample.frame_bytes;
    let Fixture {
        label,
        logical_bytes,
        ..
    } = fixture;
    let SnapshotWriteOptions { codec, compression } = options;
    match mode {
        MeasurementMode::Time => {
            print!(
                "{round}\t{datatype}\t{label}\t{codec:?}\t{compression:?}\t{logical_bytes}\t{width}"
            );
            for (_, phase) in sample.phases {
                let Measurement::Time(ns) = phase else {
                    unreachable!();
                };
                print!("\t{ns}");
            }
            println!();
        }
        MeasurementMode::Allocations => {
            for (name, phase) in sample.phases {
                let Measurement::Allocations(stats) = phase else {
                    unreachable!();
                };
                println!(
                    "{round}\t{datatype}\t{label}\t{codec:?}\t{compression:?}\t{logical_bytes}\t{width}\t{name}\t{}\t{}\t{}\t{}\t{}",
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
