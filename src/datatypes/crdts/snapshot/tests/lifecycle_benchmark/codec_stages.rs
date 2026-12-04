//! Separate the Map codec from frame handling on production snapshot data.
use std::{hint::black_box, time::Instant};

use super::{ROUNDS, SnapshotCodec, WARMUP_ROUNDS, map_fixture_with, track};
use crate::{
    SnapshotCodecKind, SnapshotCompression, SnapshotLimits, SnapshotWriteOptions,
    datatypes::crdts::{
        MapCrdt,
        snapshot::{
            WINDOW_LOG,
            wire::{decode_frame, encode_frame},
        },
    },
};

#[test]
#[ignore = "manual Map codec phase benchmark; run in release mode"]
fn measure_map_snapshot_codec_stages() {
    let limits = SnapshotLimits::default();
    let scenarios = [
        ("repeated", false, 10_000, 1, ""),
        ("random", true, 10_000, 1, ""),
        ("many-writers", true, 10_000, 1000, ""),
        ("long-keys", true, 10_000, 1, "collection/snapshot/record/"),
        ("large", true, 50_000, 1, ""),
    ];
    let codec = SnapshotCodecKind::Bitcode;
    let mut cases = Vec::new();
    for (label, random, entries, writers, prefix) in scenarios {
        let fixture = map_fixture_with(label, random, false, entries, writers, prefix);
        if let Some(dir) = std::env::var_os("QORTOO_SNAPSHOT_RAW_OUTPUT") {
            let raw = fixture.source.encode_raw(codec).unwrap();
            let path = std::path::Path::new(&dir).join(format!("{label}.raw"));
            std::fs::write(path, raw).unwrap();
        }
        cases.push((fixture, writers, prefix.len()));
    }

    println!(
        "\nround\tfixture\twriters\tprefix_bytes\tcompression\traw_bytes\tframe_bytes\tphase\tns\trequested_bytes\tpeak_growth_bytes"
    );
    for round in 0..WARMUP_ROUNDS + ROUNDS {
        for offset in 0..cases.len() {
            let (fixture, writers, prefix_bytes) = &cases[(round + offset) % cases.len()];
            for compression in [SnapshotCompression::None, SnapshotCompression::Zstd1] {
                let options = SnapshotWriteOptions { codec, compression };
                let (raw, encode_raw) = timed(|| fixture.source.encode_raw(codec).unwrap());
                let (frame, encode_frame) = timed(|| {
                    encode_frame(MapCrdt::KIND, options, black_box(&raw), limits, WINDOW_LOG)
                        .unwrap()
                });
                let raw_bytes = raw.len();
                let frame_bytes = frame.len();
                drop(raw);
                let ((decoded_codec, decoded), decode_frame) = timed(|| {
                    decode_frame(black_box(&frame), MapCrdt::KIND, limits, WINDOW_LOG).unwrap()
                });
                let (state, decode_raw) = timed(|| {
                    MapCrdt::decode_raw(decoded_codec, black_box(&decoded), Some(fixture.head))
                        .unwrap()
                });
                drop(decoded);
                drop(frame);
                assert_eq!(state, fixture.source);

                if round >= WARMUP_ROUNDS {
                    let round = round - WARMUP_ROUNDS + 1;
                    let label = fixture.label;
                    for (phase, (ns, stats)) in [
                        ("encode_raw", encode_raw),
                        ("encode_frame", encode_frame),
                        ("decode_frame", decode_frame),
                        ("decode_raw", decode_raw),
                    ] {
                        println!(
                            "{round}\t{label}\t{writers}\t{prefix_bytes}\t{compression:?}\t{raw_bytes}\t{frame_bytes}\t{phase}\t{ns}\t{}\t{}",
                            stats.requested_bytes, stats.peak_growth_bytes
                        );
                    }
                }
            }
        }
    }
}

fn timed<T>(work: impl FnOnce() -> T) -> (T, (u128, super::Allocations)) {
    let start = Instant::now();
    let (value, stats) = track(work);
    (value, (start.elapsed().as_nanos(), stats))
}
