# Datatype operation complexity

## Overview

Use the tables for [Counter](#counter), [Variable](#variable) and [Map](#map) to estimate the cost of a local operation. For work that spans multiple changes or values, see [Transactions](#transactions) and [Whole-state operations](#whole-state-operations).

The API names come from the Rust SDK. The estimates exclude lock waits, tracing, callbacks and [synchronization](connectivity.md#datatype-exchange). For measured latency and throughput across SDKs, see [Performance](performance.md).

### Notation

**Time** assumes fixed-size keys and values. **Time including data size** shows how the same operation scales as keys and values grow.

| Symbol | Size in bytes |
|---|---|
| `K` | One Map key encoded as UTF-8 |
| `V_in` | New JSON value supplied by the caller |
| `V_old` | Stored JSON value being read, replaced or removed |

### Assumptions

- **Map lookups.** Fixed-size keys take expected O(1) time to look up when hashes are well distributed. Collisions can force a linear scan. Insertion costs include the cost of occasional resizing averaged over many inserts.
- **JSON conversion.** Encoding and decoding are assumed to take time proportional to the number of bytes. Custom conversions and ordered JSON objects can cost more.

## Datatype operations

All three datatypes report their logical state size in O(1) time with `get_state_bytes`. For the cost of `to_json`, see [JSON export](#json-export).

### Counter

| Operation | Rust API | Time | Time including data size |
|---|---|---|---|
| Read | `get_value` | O(1) | O(1) |
| Increment | `increase`, `increase_by` | O(1) | O(1) |

A [Counter](counter.md) stores a fixed-width integer. The size of the increment does not affect the cost.

### Variable

| Operation | Rust API | Time | Time including data size |
|---|---|---|---|
| Read | `get`, `get_raw` | O(1) | O(V_old) |
| Replace | `set`, `set_raw` | O(1) | O(V_in + V_old) |

A [Variable](variable.md) returns its previous value on replacement. Replacing 1 MiB of JSON with 10 bytes still requires processing the old 1 MiB, even if you discard the result.

### Map

| Operation | Rust API | Time | Time including data size |
|---|---|---|---|
| Check size | `len`, `is_empty` | O(1) | O(1) |
| Check for a key | `contains_key` | O(1) | O(1 + K) |
| Read | `get`, `get_raw` | O(1) | O(1 + K + V_old) |
| Insert or replace | `put`, `put_raw` | O(1) | O(K + V_in + V_old) |
| Remove | `remove`, `remove_raw` | O(1) | O(1 + K + V_old) |

Use `contains_key` when you only need to know whether a key exists. Its cost depends on the key length even when the [Map](map.md) holds very few entries. The size of the value has no effect.

Replacing or removing an entry returns its previous value. For a missing or deleted key, omit `V_old`. Removing a missing key leaves the Map unchanged.

### Typed and raw JSON calls

Typed and raw calls have the same time bounds under the JSON conversion assumption. Choose between them based on the format your application needs.

| Value | Typed calls | Raw calls |
|---|---|---|
| Incoming value | Encode as JSON and validate it for Map writes | Validate and copy JSON bytes |
| Returned value | Decode JSON | Copy JSON bytes |

## Transactions

For a [transaction](transaction-and-rollback.md) with `t` recorded writes, start with the cost of the calls you make. Add the commit cost if the transaction succeeds or the rollback cost if it aborts.

| Phase | Time | What contributes to the cost |
|---|---|---|
| Execute | Sum of the individual call costs | Reads, writes and returned values |
| Commit | O(t) | Check the size of the transaction |
| Rollback | O(t) for fixed-size keys | Undo recorded writes in reverse order |

For Map rollback, add the cost of processing the keys of the reverted writes, proportional to their total byte length. Restoring previous values requires no JSON decoding.

A transaction can retain previous values until it commits or rolls back. Replacing a large value repeatedly can increase peak memory even when the final state is small.

## Whole-state operations

Map export, garbage collection and snapshots depend on different measures of size.

| Symbol | Map size |
|---|---|
| `L` | Live entries reported by `len()` |
| `N` | All retained entries, including deletion markers (*tombstones*) |
| `C` | Allocated table capacity |

After many deletions, both `N` and `C` can be much larger than `L`.

### JSON export

`to_json` returns the current visible data. The result needs space for the complete JSON value.

| Datatype | Time (fixed sizes) | Effect of data size |
|---|---|---|
| Counter | O(1) | Fixed-width integer |
| Variable | O(1) | O(V_old) to decode the value |
| Map | O(C + L log(L + 1)) | Copy and compare live keys and decode all live values |

Map export scans the allocated capacity and builds an ordered JSON object by default. Long shared key prefixes can make comparisons more expensive. Use `get` to read just one entry.

### Garbage collection

Removing a live Map entry reduces `len()` immediately. Its tombstone prevents older writes from bringing the value back and counts toward `get_state_bytes` until [garbage collection](connectivity.md#pending-aware-gc-coordination) can safely reclaim it.

| Map cleanup condition | Time |
|---|---|
| No tombstones or the safe sequence number is zero | O(1) |
| Scan for tombstones eligible for removal | O(C) |

### Snapshots

A [snapshot](snapshot-format.md) captures the state needed to resume synchronization. The table gives encoding costs before compression.

| Datatype | Time (fixed sizes) | Effect of data size |
|---|---|---|
| Counter | O(1) | Fixed-width integer |
| Variable | O(1) | O(V_old) to validate and encode the value |
| Map | O(C + N log(N + 1)) | Compare and copy all retained keys and process all live JSON bytes |

Map snapshots sort all retained keys, including keys for tombstones. Two Maps with identical JSON exports can therefore have different snapshot sizes and encoding costs.

## References

- Local calls and value conversion — [Counter](../src/datatypes/counter.rs), [Variable](../src/datatypes/variable.rs), [Map](../src/datatypes/map.rs) and [JSON helpers](../src/utils/json.rs)
- Applying and undoing changes — [Counter](../src/datatypes/crdts/counter_crdt.rs), [Variable](../src/datatypes/crdts/variable_crdt.rs), [Map](../src/datatypes/crdts/map_crdt.rs), [conflict resolution](../src/types/operation_context.rs) and [transaction code map](transaction-and-rollback.md#code-map)
- Whole-state work — [JSON export](../src/datatypes/transactional.rs), [Map garbage collection](../src/datatypes/crdts/map_crdt.rs) and [Map snapshots](../src/datatypes/crdts/snapshot/map.rs)
