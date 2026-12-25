# Qortoo rust SDK

[![codecov](https://codecov.io/gh/qortoo/qortoo-rs/branch/main/graph/badge.svg)](https://codecov.io/gh/qortoo/qortoo-rs)
[![CI](https://github.com/qortoo/qortoo-rs/actions/workflows/build-test-coverage.yml/badge.svg)](https://github.com/qortoo/qortoo-rs/actions/workflows/build-test-coverage.yml)
[![GitHub commit activity](https://img.shields.io/github/commit-activity/w/qortoo/qortoo-rs)](https://github.com/qortoo/qortoo-rs/graphs/commit-activity)
[![GitHub Actions Workflow Status](https://img.shields.io/github/actions/workflow/status/qortoo/qortoo-rs/build-test-coverage.yml)](https://github.com/qortoo/qortoo-rs/actions/workflows/build-test-coverage.yml)

Qortoo is a Rust SDK for conflict-free replicated datatypes (CRDTs) with atomic
transactions and a pluggable connectivity trait for synchronization. This is a pre-release
crate (`0.1.0`, not yet published to crates.io) consumed by pinning a commit as a git or path
dependency; `qortoo-go`'s CI does exactly this.

## Features

- **CRDT Datatypes**: [`Counter`](docs/counter.md), [`Variable`](docs/variable.md) for a JSON value, [`Map`](docs/map.md) for JSON values by key, and [`List`](docs/list.md) for ordered JSON elements
- **Transaction Support**: Atomic transactions with automatic rollback on failure
- **Read-Only Mode**: Create read-only datatypes for observation without modification
- **Event Loop System**: Priority-based event processing with graceful shutdown
- **Connectivity Abstraction**: A `Connectivity` trait for synchronization backends. The two
  bundled backends are in-process only — the default backend answers a single client and shares
  nothing, and the local backend simulates a server for clients sharing one process (see
  [`docs/connectivity.md`](docs/connectivity.md)); nothing ships yet for syncing across a network.
- **Push Buffer Management**: Memory-managed operation buffering with configurable limits
- **Checkpoint Tracking**: Sequence synchronization for distributed state
- **Enhanced Error Handling**: Structured stack traces with typed error codes for better debugging
- **Observability**: `tracing` instrumentation with application-owned logs, traces, metrics, and profiling exporters
- **Code Coverage**: CI gates merges at 80% minimum; `make tarpaulin` runs a stricter 90% check locally

## Requirements

- The SDK uses Rust 2024 and requires Rust `1.92.0` or newer. CI checks the minimum version and runs the full test suite with `1.97.1`. Some [development dependencies](CONTRIBUTING.md#prerequisites) require a newer compiler than the SDK.

## Quick Start

This example uses two clients in one process with the default Cargo features.

```rust
use qortoo::{Client, Datatype, LocalConnectivity};

let connectivity = LocalConnectivity::new_arc();
connectivity.set_realtime(false);

let client = Client::builder("my-collection", "writer")
    .with_connectivity(connectivity.clone())
    .build_and_open()
    .unwrap();

// Create a writable counter
let counter = client
    .create_datatype("my-counter")
    .build_counter()
    .unwrap();

counter.increase().unwrap();           // increment by 1
counter.increase_by(5).unwrap();       // increment by delta
assert_eq!(counter.get_value(), 6);

// Atomic transaction — all-or-nothing; rolled back on error
counter.transaction("batch", |c| {
    c.increase_by(10)?;
    c.increase_by(5)?;
    Ok(())
}).unwrap();
assert_eq!(counter.get_value(), 21);

// Write a Map entry and sync it before the second client subscribes
let settings = client.create_datatype("settings").build_map().unwrap();
settings.put("theme", "dark").unwrap();
settings.sync().unwrap();

let reader = Client::builder("my-collection", "reader")
    .with_connectivity(connectivity)
    .build_and_open()
    .unwrap();
let observed = reader
    .subscribe_datatype("settings")
    .with_readonly()
    .build_map()
    .unwrap();
observed.sync().unwrap();

let theme = observed.get("theme").unwrap();
assert_eq!(theme.deserialize::<String>().unwrap(), "dark");
assert!(observed.put("theme", "light").is_err());
```

## Feature Flags

| Flag | Description |
|------|-------------|
| `snapshot-bitcode` | Enables the revision-one native bitcode snapshot codec |
| `snapshot-postcard` | Enables the revision-one Postcard snapshot codec |
| `snapshot-zstd` | Enables single-frame Zstd snapshot compression and decompression |
| `observability-log` | Exports `QortooLogLayer` — Qortoo's compact stdout formatter with automatic ANSI terminal detection |
| `observability-trace` | Enables managed stdout logging and OTLP/gRPC trace export, including the unit-test subscriber |
| `observability-metrics` | Enables opt-in process-global metrics export through Prometheus |
| `observability` | Umbrella enabling both managed exporter features |

Snapshot capabilities are additive. `snapshot-bitcode` and `snapshot-zstd` are enabled
by default; the default writer uses native bitcode followed by Zstd level 1.
Enable `snapshot-postcard` to read or write Postcard payloads. At least one of
`snapshot-bitcode` or `snapshot-postcard` must be enabled; builds with neither codec
are rejected at compile time. When using `--no-default-features`, select a codec explicitly.
Writer option variants exist only for enabled features, so unsupported choices cannot be
constructed. `SnapshotWriteOptions::default()` and `LocalConnectivity::new_arc()` require
both `snapshot-bitcode` and `snapshot-zstd`; reduced-feature builds use the infallible
`LocalConnectivity::new_arc_with_snapshot_options(options)` constructor. Readers accept any
enabled codec regardless of the writer policy. There is no automatic fallback.

`ClientBuilder::with_snapshot_decode_limits` configures independent inclusive input, raw
payload, and Map entry caps. Defaults are 129 MiB of complete input, 128 MiB of raw payload,
and 1,000,000 Map entries including tombstones. These limits do not bound peak heap usage.
See [Connectivity](docs/connectivity.md) for the snapshot format and failure behavior.

## Observability

Qortoo emits `tracing` spans, metrics, and logs. The crate installs nothing globally by default; applications can own the exporter setup or opt into only the managed exporter they need. The `observability` umbrella remains available when both are required.

Start the local observability stack (Grafana, Prometheus, Tempo, Loki, Pyroscope):

```shell
make obs-up
# Grafana: http://localhost:3000  (admin / qortooAdmin)
```

Run the bundled examples:

```shell
cargo run --features observability-trace --example trace    # OpenTelemetry traces → Tempo
cargo run --example log      # structured logs → Loki  (add --features observability-log for QortooLogLayer)
cargo run --features observability-metrics --example metrics  # Prometheus metrics scrape endpoint
cargo run --example profile  # pprof CPU profiles → Pyroscope
```

See [`docs/observability.md`](docs/observability.md) for the full reference.

## Documentation

[`docs/README.md`](docs/README.md) indexes every concept document by reading path — first use,
how a datatype works, and operating it. `cargo doc --no-deps --open` generates the API
reference from source.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for the full build, test, lint, coverage, and
documentation procedure — runnable with only `cargo`, `make`, and `git`.
