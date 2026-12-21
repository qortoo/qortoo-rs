# Datatype operation complexity

## Overview

Use the tables for [Counter](#counter), [Variable](#variable), [Map](#map) and [List](#list) to estimate the cost of a local operation. For work that spans multiple changes or values, see [Transactions](#transactions) and [Whole-state operations](#whole-state-operations).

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

All four datatypes report their logical state size in O(1) time with `get_state_bytes`. For the cost of `to_json`, see [JSON export](#json-export).

### Counter

| Operation | Rust API | Time | Time including data size |
|---|---|---|---|
| Read | `get_value` | O(1) | O(1) |
| Increment | `increase`, `increase_by` | O(1) | O(1) |

A [Counter](counter.md) stores a fixed-width integer. The size of the increment does not affect the cost.

### Variable

| Operation | Rust API | Time | Time including data size |
|---|---|---|---|
| Read | `get` | O(1) | O(1) |
| Replace | `set` | O(1) | O(V_in) |

A [Variable](variable.md) shares the previous JSON buffer with the caller. Replacing 1 MiB of JSON with 10 bytes does not require decoding or copying the old 1 MiB.

### Map

| Operation | Rust API | Time | Time including data size |
|---|---|---|---|
| Check size | `len`, `is_empty` | O(1) | O(1) |
| Check for a key | `contains_key` | O(1) | O(1 + K) |
| Read | `get` | O(1) | O(1 + K) |
| Insert or replace | `put` | O(1) | O(K + V_in) |
| Remove | `remove` | O(1) | O(1 + K) |

Use `contains_key` when you only need to know whether a key exists. Its cost depends on the key length even when the [Map](map.md) holds very few entries. The size of the value has no effect.

Replacing or removing an entry returns a shared handle to its previous JSON. A missing or deleted key returns `None`. Removing a missing key leaves the Map unchanged.

### List

[List](list.md) uses a linked sequence. Let `S` count the nodes visited while locating the position and walking the requested range, including skipped tombstones. The search starts at the nearer visible end. Even a single lookup can visit all retained nodes. Let `B` be the number of elements in the call. ID lookups take expected constant time and insertion costs include amortized growth.

| Local operation | Time | Time including data size |
|---|---|---|
| `len`, `is_empty` | O(1) | O(1) |
| `get`, `get_many` | O(S + B) | O(S + B) |
| `delete`, `delete_many` | O(S + B) | O(S + B) |
| `insert`, `insert_many` | O(S + B) | Add the total incoming JSON size |
| `update`, `update_many` | O(S + B) | Add the total incoming JSON size |

### JSON conversion costs

The tables above include JSON preparation for typed inputs and `QJson`. Passing an existing [QValue](q-value.md#write-inputs) takes O(1) per value for input preparation because the write reuses the validated buffer. Key processing, list traversal and transaction costs still apply.

Reads and writes return shared [QValue handles](q-value.md#read-results). Sharing a handle or borrowing its bytes or text takes O(1). Calling `to_value()` or `deserialize::<T>()` adds O(V_old) per decoded value under the JSON conversion assumption. Retaining a handle keeps its buffer alive.

## Transactions

For a [transaction](transaction-and-rollback.md) with `t` recorded writes, start with the cost of the calls you make. Add the commit cost if the transaction succeeds or the rollback cost if it aborts.

| Phase | Time | What contributes to the cost |
|---|---|---|
| Execute | Sum of the individual call costs | Reads, writes and returned values |
| Commit | O(t) | Measure the transaction and record deletion positions for acknowledgement |
| Rollback | O(t) for fixed-size keys | Undo recorded writes in reverse order |

For List, add the total number of elements edited across the recorded writes to the commit and rollback bounds. One batch counts as one write but can contain many elements.

For Map rollback, add the cost of processing the keys of the reverted writes, proportional to their total byte length. Restoring previous values requires no JSON decoding.

The [push buffer](connectivity.md) stores one size per queued transaction and one position per deletion operation. A single List deletion covering many IDs uses one position. During sync, processing the acknowledged prefix visits each transaction and only its indexed deletion operations. List still checks every deletion target. Map still checks the current key and timestamp. Recording eligible deletions adds the [candidate registration cost](#garbage-collection).

A transaction can retain previous values until it commits or rolls back. Replacing a large value repeatedly can increase peak memory even when the final state is small.

## Whole-state operations

Map and List exports and snapshots depend on how many entries remain after deletion. Map garbage collection also depends on table capacity.

| Symbol | Map or List size |
|---|---|
| `L` | Live entries reported by `len()` |
| `N` | All retained entries, including deletion markers (*tombstones*) |
| `C` | Allocated Map table capacity |

After many deletions, both `N` and `C` can be much larger than `L`.

### JSON export

`to_json` returns the current visible data. The result needs space for the complete JSON value.

| Datatype | Time (fixed sizes) | Effect of data size |
|---|---|---|
| Counter | O(1) | Fixed-width integer |
| Variable | O(1) | O(V_old) to decode the value |
| List | O(N) | Walk the linked sequence and decode all visible JSON values |
| Map | O(C + L log(L + 1)) | Copy and compare live keys and decode all live values |

Map export scans the allocated capacity and builds an ordered JSON object by default. Long shared key prefixes can make comparisons more expensive. Use `get` to read just one entry.

### Garbage collection

Removing a live Map entry reduces `len()` immediately. Its tombstone prevents older writes from bringing the value back and counts toward `get_state_bytes` until [garbage collection](connectivity.md#pending-aware-gc-coordination) can safely reclaim it.

Map and List group candidates by approved deletion sequence in a B-tree. With `G` groups, registering a candidate takes amortized O(log(G + 2)) time. Checking the earliest group or removing one group costs O(log(G + 2)) at most. Collection stops at the first group above the safe boundary. It checks only candidates in the groups it removes.

| Datatype | Expected work per candidate | Stored reference |
|---|---|---|
| Map | O(1) for fixed-size keys, plus hashing and comparing variable-length keys | Shared key |
| List | O(1) to check the slot and unlink an eligible node, including ID removal | Slot number |

A later edit can leave a stale candidate until its group reaches the safe boundary. Memory therefore grows with registrations awaiting collection, including superseded approvals. A rejected batch removes its own registrations during rollback. Restoring a snapshot registers each retained approved deletion once. Each reclaimed List tombstone releases 62 logical bytes and leaves a slot available for reuse.

### Snapshots

A [snapshot](snapshot-format.md) captures the state needed to resume synchronization. The table gives encoding costs before compression.

| Datatype | Time (fixed sizes) | Effect of data size |
|---|---|---|
| Counter | O(1) | Fixed-width integer |
| Variable | O(1) | O(V_old) to encode the value |
| List | O(N log(W + 1)) for W distinct writers | Index creation and modification writers and copy live JSON bytes in link order |
| Map | O(C + N log(N + 1)) | Compare and copy all retained keys and process all live JSON bytes |

Map snapshots sort all retained keys, including keys for tombstones. Two Maps with identical JSON exports can therefore have different snapshot sizes and encoding costs.

## References

- Local calls and value conversion — [Counter](../src/datatypes/counter.rs), [Variable](../src/datatypes/variable.rs), [Map](../src/datatypes/map.rs), [List](../src/datatypes/list.rs) and [QValue](../src/types/value.rs)
- Applying and undoing changes — [Counter](../src/datatypes/crdts/counter_crdt.rs), [Variable](../src/datatypes/crdts/variable_crdt.rs), [Map](../src/datatypes/crdts/map_crdt.rs), [List](../src/datatypes/crdts/list_crdt.rs), [conflict resolution](../src/types/operation_context.rs) and [transaction code map](transaction-and-rollback.md#code-map)
- Whole-state work — [JSON export](../src/datatypes/transactional.rs), [Map garbage collection](../src/datatypes/crdts/map_crdt.rs), [List garbage collection](../src/datatypes/crdts/list_arena.rs), [Map snapshots](../src/datatypes/crdts/snapshot/map.rs) and [List snapshots](../src/datatypes/crdts/snapshot/list.rs)
