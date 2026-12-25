# Variable

A variable holds one [JSON value](q-value.md) and resolves concurrent writes by last-writer-wins. The write with the greatest timestamp wins on every replica. See [architecture](architecture.md) for synchronization and handlers and [transactions](transaction-and-rollback.md) for local rollback.

```rust
use qortoo::{Client, QJson, QValue};

let client = Client::builder("example", "editor").build_and_open()?;
let variable = client.create_datatype("score").build_variable()?;
variable.set(QJson(" 42 "))?;
// 42
let previous: QValue = variable.set(100)?;
// 100
assert_eq!(previous.as_str(), " 42 ");
variable.set(previous)?;
// 42
let current = variable.get();
assert_eq!(current.deserialize::<u32>()?, 42);
assert_eq!(current.as_bytes(), b" 42 ");
```

## Model

| Term | Meaning |
|------|---------|
| Value contract | The rule that a stored value is always exactly one UTF-8 JSON value, unmodified end to end |
| Winning state | The value and timestamp a variable currently holds |
| Timestamp | The logical clock stamped on a write, whose total order decides which write wins |
| Set | A write that replaces the winning state if its timestamp is greater than the current one |
| Exact restore | A rollback that reinstates a captured prior winning state, rather than inverting an operation |
| Snapshot | The binary encoding of the winning state given to a new subscriber |

A variable always holds one value, even before the first write.

```mermaid
flowchart TD
    App["set(value) / set(QJson(bytes))<br/>get()"]
    VAL["value contract:<br/>encode / validate / decode"]
    OP["wire operation:<br/>opaque JSON bytes"]
    CRDT["winning state:<br/>value + timestamp"]

    App -->|encode or validate at the boundary| VAL
    VAL --> OP --> CRDT
    CRDT -->|share current or previous QValue| VAL
    VAL --> App
```

## Rules and Guarantees

**Value comparison.** The timestamp determines which write wins. For equal timestamps, the variable compares the [original JSON bytes](q-value.md#json-representation) to detect conflicting payloads.

**The initial value and the reserved zero timestamp.** A variable starts holding JSON `null` paired with a synthetic timestamp older than any real write can produce. That reservation is enforced on every execution path, local and remote, so no real write can ever collide with the initial one. An explicit set of `null` is a distinct, real write with a real timestamp; reading cannot tell the two apart, so a reader that must distinguish "still initial" from "explicitly set to null" needs its own signal outside the value.

**Applying a set.** Comparing an incoming timestamp against the current winning one has four outcomes: a strictly greater timestamp replaces the value; a strictly lesser one is ignored as stale; an equal timestamp with the same payload is ignored as a duplicate delivery; an equal timestamp with a different payload is an error, because two different real writes can never share a timestamp — reaching that case means something is corrupt, not merely conflicting. A local write is held to a stricter version of the first rule: it must strictly advance the timestamp, or it indicates the local clock itself is broken.

**Rollback restores, it does not invert.** A set's rollback action is a copy of the winning state from immediately before it, because the new value alone carries no trace of what it replaced. Undoing a transaction's sets in reverse returns both the value and its timestamp exactly to where they were before the transaction opened, including back to the initial state if the transaction contained the first-ever set. See [`docs/transaction-and-rollback.md`](transaction-and-rollback.md) for the mechanism this plugs into.

**Reads are always allowed.** A local `get()` returns a shared `QValue` in every lifecycle state, including on read-only handles. It creates no operation and changes no version. Decoding the returned value can fail if the requested type cannot represent it.

**A snapshot carries the timestamp, not just the value.** Handing a new subscriber only the current value and stamping it with catch-up metadata would let an old write that arrives after the snapshot incorrectly win, because the snapshot's own timestamp would look newest. Carrying the real winning timestamp keeps a late-arriving stale write correctly recognized as stale. A snapshot that fails to decode leaves the existing state untouched. The [Variable snapshot payload](snapshot-format.md#variable-payload) carries the Lamport clock, CUID, and JSON text inside the common QTSN envelope. Variable and Map share framing and JSON validation. JSON validation checks UTF-8 even inside strings and preserves the original bytes without converting numbers or nested values into a Rust JSON value.

## Behavior

### Previous values

`Variable::set` returns the previous [`QValue`](q-value.md). The first write returns JSON `null`.

### Reads and writes

**Distinguishing initial from explicitly null.** Both the untouched initial value and an explicit `set(&Value::Null)` read back as `null` through a nullable destination; a non-nullable destination fails to decode either one the same way. The value alone cannot tell them apart.

**Working in raw bytes.** Use `variable.set(QJson(bytes))` to store pre-encoded JSON and `variable.get().as_bytes()` to borrow the exact bytes.

**A transaction of several sets.** `variable.transaction("tag", |v| { v.set(&a)?; v.set(&b)?; Ok(()) })` applies both sets as one local transaction. If the closure returns an error, both are undone and the variable is exactly as it was before the transaction opened — including its timestamp.

**Two clients converging.** Client A sets a value and synchronizes; client B, sharing the same backend, receives it and reads the same value with the same timestamp. If both set concurrently before either synchronizes, the write with the greater timestamp wins on both sides once they exchange — deterministically, because ties are broken by client identity rather than left ambiguous.

**A late write that turns out to be stale.** A transaction created before a newer write reaches the backend, but delivered after it. Applying it finds its timestamp already behind the current winning one and ignores it; the newer value is undisturbed.

**A new subscriber catching up.** A client subscribes after the variable has already been set several times. Instead of replaying every write, it receives one snapshot carrying the current value and its timestamp, and is caught up in one step.

**A value that fails to encode.** `variable.set(&map_with_a_tuple_key)` fails before any operation exists; the variable is untouched and the caller receives the encoding error directly, with no handler involved.

## Rationale

**Each call chooses its own type.** Successive writes can store different JSON types. `set` accepts any [supported input](q-value.md#write-inputs), and the caller can decode the previous `QValue` independently. `get().deserialize::<T>()` decodes the current value.

**The wire payload is opaque bytes.** The operation that carries a set across the wire never interprets its payload — it only measures its size for memory accounting and hides its content from logs. Validation happens exactly once, at the public boundary, rather than being repeated by every consumer of the operation.

**The rollback action never travels with the operation.** The previous state a rollback needs is data only the client that produced it can use; putting it on the wire would grow every operation by the size of a value nobody else needs, for the sole benefit of a rollback that might never happen.

**Byte-for-byte storage, not canonical JSON.** Last-writer-wins never compares payloads for precedence, and detecting a duplicate relies on comparing bytes from the same wire operation rather than independently produced ones. Canonicalizing would spend work solving a problem this datatype does not have.

**No delete operation.** JSON `null` is a first-class, ordinary value and also the value a variable starts with. A concept of deletion is a different guarantee — it needs its own way to tell "there was never a value" apart from "the value is null" — and overloading `null` to mean both would erase that distinction rather than provide it.

## Code Map

| Concern | Location |
|---------|----------|
| Public API: `set`, `get`, `transaction` | `src/datatypes/variable.rs` |
| QValue, encoding, validation and decoding | `src/types/value.rs` |
| The LWW state machine, timestamp comparison, and rollback | `src/datatypes/crdts/variable_crdt.rs` |
| The wire operation body | `src/operations/body/variable.rs` |
| Timestamp construction and total order | `src/types/timestamp.rs` |
| Snapshot encoding and decoding | `src/datatypes/crdts/snapshot/variable.rs` |

| Verified by | Tests |
|-------------|-------|
| Typed round trip, including a value that changes shape between sets | `can_round_trip_typed_values`, `can_return_the_previous_value_across_json_types` in `src/datatypes/variable.rs` |
| Initial and explicit null are indistinguishable when read | `can_read_initial_and_explicit_null_into_nullable_destinations` in `src/datatypes/variable.rs`, `can_apply_an_explicit_null_over_the_initial_null_value`, `can_preserve_the_real_timestamp_of_an_explicit_null_set` in `src/datatypes/crdts/tests/variable_crdt.rs` |
| A non-nullable destination rejects null | `can_reject_null_for_a_non_nullable_destination` in `src/datatypes/variable.rs`, `can_reject_null_for_non_nullable_destination` in `src/types/value.rs` |
| A failed encode leaves the variable untouched | `can_keep_the_variable_unchanged_when_encoding_fails` in `src/datatypes/variable.rs` |
| A composite map key fails to encode; a primitive-keyed map does not | `can_reject_value_that_fails_to_encode` in `src/types/value.rs` |
| Raw bytes round-trip without reformatting, and invalid raw input is rejected before write access is even checked | `can_round_trip_raw_json_bytes_without_reformatting`, `can_reject_raw_json_that_is_not_exactly_one_value`, `can_validate_raw_json_before_consulting_write_access` in `src/datatypes/variable.rs` |
| Reading creates no operation and is allowed in every state | `can_read_without_changing_state_version_or_push_buffer` in `src/datatypes/variable.rs` |
| The four outcomes of applying a set | `can_apply_a_newer_variable_set_and_return_the_previous_state`, `can_ignore_a_stale_variable_set`, `can_ignore_a_duplicate_variable_set`, `can_reject_different_values_for_the_same_variable_timestamp` in `src/datatypes/crdts/tests/variable_crdt.rs` |
| A local set must strictly advance the timestamp | `can_reject_a_local_variable_set_without_a_newer_timestamp` in `src/datatypes/crdts/tests/variable_crdt.rs` |
| Ties are broken by client identity | `can_break_variable_set_ties_by_cuid` in `src/datatypes/crdts/tests/variable_crdt.rs`, `can_converge_via_cuid_tie_break_regardless_of_sync_order` in `src/datatypes/variable.rs` |
| Rollback restores value and timestamp, including back to the initial state | `can_execute_and_rollback_local_variable_sets_in_reverse_order` in `src/datatypes/crdts/tests/variable_crdt.rs` |
| A transaction of several sets commits or undoes as a unit | `can_use_transaction` in `src/datatypes/variable.rs` |
| A stale write arriving late is still ignored | `can_ignore_a_stale_transaction_that_arrives_after_a_newer_value` in `src/datatypes/variable.rs` |
| A late subscriber catches up via snapshot | `can_catch_up_a_late_subscriber_to_the_current_value_and_timestamp` in `src/datatypes/variable.rs`, `can_round_trip_a_variable_snapshot_with_its_winning_timestamp` in `src/datatypes/crdts/tests/variable_crdt.rs` |
| A malformed snapshot is rejected without disturbing existing state | `can_reject_malformed_variable_snapshots` in `src/datatypes/crdts/tests/variable_crdt.rs` |
| Two clients converge over a real exchange | `can_propagate_a_sequential_set_between_two_clients` in `src/datatypes/variable.rs` |

## Related Concepts

- [`docs/architecture.md`](architecture.md) — the layer stack every datatype shares
- [`docs/core-types.md`](core-types.md) — the timestamp's total order and the identity it is built from
- [`docs/transaction-and-rollback.md`](transaction-and-rollback.md) — the rollback mechanism exact restore plugs into
- [`docs/client-and-datatype-builder.md`](client-and-datatype-builder.md) — obtaining a variable via `build_variable()`
- [`docs/error-handling.md`](error-handling.md) — the conversion error's place in the error taxonomy
- [`docs/go-binding.md`](go-binding.md) — how a non-Rust binding produces and consumes the same JSON bytes
