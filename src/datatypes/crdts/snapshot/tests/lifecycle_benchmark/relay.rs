//! Transfer complete SDK snapshots without interpreting their contents.
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Barrier,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use super::{SnapshotCodec, WARMUP_ROUNDS, map_fixture, track};
use crate::{
    SnapshotCodecKind, SnapshotCompression, SnapshotLimits, SnapshotWriteOptions,
    datatypes::crdts::counter_crdt::CounterCrdt,
};

const RELAY_ROUNDS: usize = 100;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let path = std::env::temp_dir().join(format!(
            "qortoo-snapshot-relay-{}-{}",
            std::process::id(),
            timestamp.as_nanos(),
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, Debug)]
enum Transport {
    Copy,
    File,
    Tcp,
}

fn process_cpu_us() -> u128 {
    // SAFETY: getrusage initializes the provided structure on success.
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    let status = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    assert_eq!(status, 0);
    // SAFETY: the successful call initialized usage.
    let usage = unsafe { usage.assume_init() };
    [usage.ru_utime, usage.ru_stime]
        .iter()
        .map(|time| time.tv_sec as u128 * 1_000_000 + time.tv_usec as u128)
        .sum()
}

fn tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let sender = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (receiver, _) = listener.accept().unwrap();
    for stream in [&sender, &receiver] {
        stream.set_nodelay(true).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
    }
    (sender, receiver)
}

fn relay(
    fixture: &str,
    compression: SnapshotCompression,
    frame: &[u8],
    transport: Transport,
    workers: usize,
    scratch: &Path,
) {
    let participants = workers * (1 + usize::from(matches!(transport, Transport::Tcp))) + 1;
    let ready = Barrier::new(participants);
    let start = Barrier::new(participants);
    let done = Barrier::new(participants);
    let checked = Barrier::new(participants);
    let failed = AtomicBool::new(false);
    let sockets: Vec<_> = (0..workers)
        .map(|_| matches!(transport, Transport::Tcp).then(tcp_pair))
        .collect();
    let (results, measured) = mpsc::channel();
    thread::scope(|scope| {
        for (worker, sockets) in sockets.into_iter().enumerate() {
            let path = scratch.join(worker.to_string());
            let ready = &ready;
            let start = &start;
            let done = &done;
            let checked = &checked;
            let failed = &failed;
            let results = results.clone();
            let mut transport_sender = match sockets {
                Some((sender, mut receiver)) => {
                    scope.spawn(move || {
                        let mut received = vec![0; frame.len()];
                        for _ in 0..WARMUP_ROUNDS + RELAY_ROUNDS {
                            ready.wait();
                            start.wait();
                            let result = receiver
                                .read_exact(&mut received)
                                .and_then(|()| receiver.write_all(&[1]));
                            done.wait();
                            if result.is_err() || received != frame {
                                failed.store(true, Relaxed);
                            }
                            checked.wait();
                            if failed.load(Relaxed) {
                                return;
                            }
                        }
                    });
                    Some(sender)
                }
                _ => None,
            };
            scope.spawn(move || {
                let mut output = match transport {
                    Transport::Tcp => Vec::new(),
                    _ => vec![0; frame.len()],
                };
                for _ in 0..WARMUP_ROUNDS + RELAY_ROUNDS {
                    ready.wait();
                    start.wait();
                    let timer = Instant::now();
                    let (result, allocation) = track(|| -> io::Result<()> {
                        match transport {
                            Transport::Copy => output.copy_from_slice(frame),
                            Transport::File => {
                                File::create(&path)?.write_all(frame)?;
                                File::open(&path)?.read_exact(&mut output)?;
                            }
                            Transport::Tcp => {
                                let socket = transport_sender.as_mut().unwrap();
                                socket.write_all(frame)?;
                                let mut ack = [0];
                                socket.read_exact(&mut ack)?;
                                if ack != [1] {
                                    return Err(io::ErrorKind::InvalidData.into());
                                }
                            }
                        }
                        Ok(())
                    });
                    let elapsed = timer.elapsed().as_nanos();
                    results
                        .send((worker, elapsed, allocation.peak_growth_bytes))
                        .unwrap();
                    done.wait();
                    if result.is_err() || (!matches!(transport, Transport::Tcp) && output != frame)
                    {
                        failed.store(true, Relaxed);
                    }
                    checked.wait();
                    if failed.load(Relaxed) {
                        return;
                    }
                }
            });
        }
        for round in 0..WARMUP_ROUNDS + RELAY_ROUNDS {
            ready.wait();
            let cpu = process_cpu_us();
            let timer = Instant::now();
            start.wait();
            done.wait();
            let wave_ns = timer.elapsed().as_nanos();
            let cpu_us = process_cpu_us() - cpu;
            checked.wait();
            assert!(
                !failed.load(Relaxed),
                "{transport:?} failed to transfer the frame"
            );
            for _ in 0..workers {
                let (worker, latency_ns, peak_growth_bytes) = measured.recv().unwrap();
                if round >= WARMUP_ROUNDS {
                    let round = round - WARMUP_ROUNDS + 1;
                    let frame_bytes = frame.len();
                    let resident_frame_bytes = (workers + 1) * frame_bytes;
                    println!(
                        "{round}\t{fixture}\t{compression:?}\t{transport:?}\t{workers}\t{worker}\t{frame_bytes}\t{resident_frame_bytes}\t{latency_ns}\t{wave_ns}\t{cpu_us}\t{peak_growth_bytes}"
                    );
                }
            }
        }
    });
}

#[test]
#[ignore = "manual snapshot relay benchmark; run in release mode"]
fn measure_snapshot_opaque_relay() {
    let scratch = Scratch::new();
    let repeated = map_fixture("repeated-map", false, false);
    let random = map_fixture("random-map", true, false);
    let mut counter = CounterCrdt::default();
    counter.increase_by(i64::MAX);
    println!(
        "\nround\tfixture\tcompression\ttransport\tworkers\tworker\tframe_bytes\tresident_frame_bytes\tlatency_ns\twave_ns\tcpu_us\tpeak_growth_bytes"
    );
    for compression in [SnapshotCompression::None, SnapshotCompression::Zstd1] {
        let options = SnapshotWriteOptions {
            codec: SnapshotCodecKind::Bitcode,
            compression,
        };
        let limits = SnapshotLimits::default();
        let cases = [
            ("counter", counter.encode_snapshot(options, limits).unwrap()),
            (
                repeated.label,
                repeated.source.encode_snapshot(options, limits).unwrap(),
            ),
            (
                random.label,
                random.source.encode_snapshot(options, limits).unwrap(),
            ),
        ];
        for (fixture, frame) in &cases {
            for transport in [Transport::Copy, Transport::File, Transport::Tcp] {
                for workers in [1, 4] {
                    relay(fixture, compression, frame, transport, workers, &scratch.0);
                }
            }
        }
    }
}
