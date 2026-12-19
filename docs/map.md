# Map

A Map stores one independently versioned JSON value per key. Use `build_map()` on a
[datatype builder](client-and-datatype-builder.md) to create or subscribe to a Map.
LocalConnectivity records the server sequence of an accepted deletion on the matching
backend tombstone. The backend publishes that approval with the successful write batch.
A client records the server sequence when it applies a winning remote deletion.
Replaying the same deletion preserves the tombstone and its sequence.
After a successful Pull page, the client records the exact server sequence of each
acknowledged local Remove whose key and timestamp still match the current tombstone.
See [connectivity](connectivity.md) for the page acknowledgement contract.
A subscription snapshot carries the exact server sequence of each winning Remove.
LocalConnectivity removes a tombstone once its sequence falls within the server's GC boundary.
Subscribed clients apply the same rule after processing the final Pull page.

```rust
use qortoo::Datatype;

let map = client.subscribe_or_create_datatype("settings").build_map()?;
map.put("theme", "dark")?;
assert_eq!(map.get::<String>("theme")?.as_deref(), Some("dark"));
assert_eq!(map.to_json()?, serde_json::json!({"theme": "dark"}));
```

`put` and `remove` return the previous value as an `Option<serde_json::Value>`.
`put_raw`, `get_raw`, and `remove_raw` preserve the original JSON bytes.
`len`, `is_empty`, and `contains_key` report only live entries.
`Datatype::to_json()` returns the live entries as a JSON object. Use `get_raw` to
read an entry's original JSON bytes.
`Datatype::get_state_bytes()` includes both live entries and tombstones. Each entry
contributes its UTF-8 key length plus 42 metadata bytes. A live entry also contributes
its stored JSON byte length. The result includes pending local writes.
Use `transaction` and its callback handle to commit multiple writes together.
Datatype handlers receive a `DatatypeSet::Map` variant for Map events. Include this variant
when matching exhaustively on `DatatypeSet`.

## Model

| Term | Meaning |
|------|---------|
| Key | Any UTF-8 string, including the empty string; whitespace, embedded NUL, and Unicode are preserved |
| Live entry | A timestamp paired with immutable JSON bytes |
| Tombstone | A timestamp with no live value, preventing stale writes from resurrecting a key |
| Absent entry | A key with neither a live value nor a tombstone |
| Winning entry | The entry with the greatest timestamp for one key |

Entries use a hash map with average constant-time key lookup and updates. Keys and
payloads are immutable and shared. `Datatype::to_json()` captures the live key and payload handles
under the read lock, then decodes the values after releasing the lock. The output
follows the `serde_json` key order. Call `sort_keys()` on the returned object to
require ascending key order.

## Rules and Guarantees

- Values follow the [Variable JSON contract](variable.md): exactly one UTF-8 JSON value,
  preserved byte-for-byte. JSON `null` is a live value, distinct from deletion and absence.
- A newer timestamp wins per key. An older operation is a successful no-op. Equal timestamps
  are accepted only for identical raw bytes and entry state; conflicting payloads are errors.
- The public Map write API validates each Put before taking the write lock. The operation and the live entry share the same immutable `JsonBytes`. A network backend must validate incoming JSON when constructing a Put. Snapshot readers also validate incoming JSON before installing the state.
- Local Put always records a write. Local Remove on an absent or tombstoned key records
  nothing, consumes no operation ID, and retains any existing tombstone. Remote Remove
  creates or advances a tombstone even for a missing key.
- An accepted remote operation advances the observed Lamport clock, including stale and
  duplicate operations. An invalid operation does not advance it.
- Rollback restores the previous entry, timestamp, approval field, entry counts, and logical
  byte totals. Actions run in reverse transaction order.
- Debug and display output expose sizes and counts rather than map keys or JSON payloads.

The transactional layer provides a closure boundary under its normal transaction gate and
mutable write lock. This lets typed writes decode the previous value before mutation: raw
JSON can be valid while exceeding `serde_json::Value`'s number range or nesting limit.
A failed conversion leaves earlier successful operations in the transaction intact unless
the caller propagates the error and aborts the transaction.

## Behavior

Putting `null` at `k` creates a live entry and returns the previously stored bytes, if any.
Removing `k` replaces it with a tombstone and returns `null`'s bytes. Removing it again is a
local no-op. A delayed Put older than the tombstone cannot recreate `k`; a newer Put can.

### Collection write limits

A collection can limit the UTF-8 byte length of Map keys and the uncompressed JSON
byte length of each Put value. Raw JSON whitespace counts toward the value limit.
The collection can also disallow exact keys for Put. Reads and removes can still
access those keys if they exist.

The logical state limit applies to the final size of a committed transaction, including
tombstones. See [collection policy](connectivity.md#collection-policy).

### Snapshot format

The [Map snapshot payload](snapshot-format.md#map-payload) uses the common QTSN envelope,
a snapshot-local CUID table, and codec-encoded blocks of 32 rows. Encoding sorts
entries by key and uses that order for both the CUID table and the rows. Live entries
and tombstones retain their timestamps. A live entry can contain JSON null.
The format document specifies fields, padding, and validation.
The snapshot byte limits apply during encoding and decoding. The receiver uses the declared
entry count to validate the block layout and builds a temporary Map before replacing state.
Decoding recomputes counts and logical byte totals and preserves stored deletion sequences.
During subscription, the receiver also checks each deletion sequence against the snapshot head.
A subsequent local Put or Remove replaces that entry and its approval. Ending the subscription
or starting recovery for a new generation preserves deletion sequences in the retained Map.
A successful recovery snapshot replaces the retained Map with the server's state.

## Rationale

Per-key timestamps let unrelated writes commute. Keeping tombstones preserves deletion
ordering. Rollback restores the exact prior entry, including its timestamp and any
approved deletion sequence.

## Code Map

| Responsibility | Source |
|----------------|--------|
| Public API | `src/datatypes/map.rs` |
| Put/Remove bodies, constructors, and memory sizes | `src/operations/body/map.rs` |
| Shared timestamped node (`TimedNode`), payload, and approval metadata | `src/datatypes/crdts/timed_node.rs` |
| Entry transitions, accounting, and rollback | `src/datatypes/crdts/map_crdt.rs` |
| Snapshot codec | `src/datatypes/crdts/snapshot/map.rs` |
| Permutations, rollback, unsupported operations, malformed snapshots | `src/datatypes/crdts/tests/map_crdt.rs` |
| No-op recording and remote clock validation | `src/datatypes/mutable.rs` |
| Typed predecode boundary, commit failure, and concurrent previous-value tests | `src/datatypes/transactional.rs` |

## Related Concepts

- [Core Types](core-types.md) — timestamp ordering and identity
- [Transaction and Rollback](transaction-and-rollback.md) — operation recording and commit
- [Variable](variable.md) — shared JSON representation
- [Error Handling](error-handling.md) — caller errors and routed remote failures
