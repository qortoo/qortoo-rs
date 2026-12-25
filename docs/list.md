# List

A List stores JSON values in order. Use [`build_list()`](client-and-datatype-builder.md) with `create_datatype`, `subscribe_datatype`, or `subscribe_or_create_datatype`. A new List starts empty. Registration returns a local handle. Synchronization resolves the request against the backend.

```rust
use qortoo::{Client, Datatype, QJson};
use serde_json::json;

let client = Client::builder("example", "editor").build_and_open()?;
let list = client.create_datatype("queue").build_list()?;
list.insert_many(0, ["first", "last"])?;
// ["first", "last"]
list.transaction("edit queue", |items| {
    items.insert(1, QJson(b"[2, 3]"))?;
    // ["first", [2, 3], "last"]
    assert_eq!(items.update(2, "end")?.to_value()?, json!("last"));
    // ["first", [2, 3], "end"]
    Ok(())
})?;
assert_eq!(list.to_json()?, json!(["first", [2, 3], "end"]));
```

## Positions and return values

Positions start at zero and count visible elements. Insertion accepts any position through `len()`, including the end. Every other operation requires the entire range to exist. Empty batches and invalid positions or counts return `DatatypeError::InvalidArgument`. One insert can assign at most 2³² element ordinals.

| Single element | Consecutive elements | Result on success |
|---|---|---|
| `insert(pos, value)` | `insert_many(pos, values)` | `()` |
| `get(pos)` | `get_many(pos, count)` | `QValue` or `Vec<QValue>` from one local view |
| `update(pos, value)` | `update_many(pos, values)` | Previous `QValue` or `Vec<QValue>` in visible order |
| `delete(pos)` | `delete_many(pos, count)` | Deleted `QValue` or `Vec<QValue>` in visible order |

Use a slice of `serde_json::Value` to mix types. JSON null occupies one position and decodes as `None` with `list.get(pos)?.deserialize::<Option<T>>()?`. A missing position is an error. `to_json()` returns an array of all visible elements.

Inserts and updates accept the same [write inputs](q-value.md#write-inputs). For example, `insert(0, QJson(b"[1,2]"))` inserts one array and `insert_many(0, [QJson(b"1"), QJson(b"2")])` inserts two numbers. Pass a previous `Vec<QValue>` directly to either batch write to reuse the original bytes. Reads share the original bytes. Use `list.get(pos)?.as_bytes().to_vec()` if you need an independent copy.

## Atomic edits

Each batch write records one operation. The list validates all inputs and the entire range before applying the edit.

Inside a [transaction](transaction-and-rollback.md), handling a failed call lets earlier successful edits commit. Propagating the error rolls back the entire transaction. A read-only subscription permits local reads and rejects writes. Use `delete(pos)` for one element and `Datatype::destroy()` for the whole list.

## Synchronization and storage

A local write resolves positions to [element IDs](core-types.md) while holding the write lock. If another replica inserts between two targets, the original edit still targets those two elements. The greatest logical timestamp wins between competing updates. Deletion wins against any update.

Deleted elements remain as tombstones so delayed insertions can reference them. For example, if one writer deletes `a` from `[a, b]` while another inserts `x` after `a`, the delayed insertion still produces `[x, b]`. LocalConnectivity keeps the ID until every protected subscriber has acknowledged the deletion with its pending writes drained. The client applies [garbage collection](connectivity.md#pending-aware-gc-coordination) after the final Pull page. The [candidate index](operation-complexity.md#garbage-collection) tracks an arena index under each new maximum deletion sequence. An earlier group can reach the safe boundary while a later deletion still protects the element.

Each retained element contributes 62 metadata bytes (28 for the creation ID and 34 for [node metadata](core-types.md)) to `get_state_bytes()`, plus the original JSON length while visible. [Collection limits](connectivity.md) apply `max_value_bytes` to each inserted or replacement value and `max_state_bytes` to the final transaction state. Key restrictions apply only to Map.

A local B+ tree tracks visible positions across edits. Each leaf keeps a block of arena indices in RGA order, including tombstones. Subtree counts let the List find a position without a prior full read. See [operation complexity](operation-complexity.md#list) for lookup and memory costs and [snapshot format](snapshot-format.md) for the state transferred to a new subscriber.
