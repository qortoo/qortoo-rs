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
| `remove(pos)` | `remove_many(pos, count)` | Removed `QValue` or `Vec<QValue>` in visible order |

Use a slice of `serde_json::Value` to mix types. JSON null occupies one position and decodes as `None` with `list.get(pos)?.deserialize::<Option<T>>()?`. A missing position is an error. `to_json()` returns an array of all visible elements.

Inserts and updates accept the same [write inputs](q-value.md#write-inputs). For example, `insert(0, QJson(b"[1,2]"))` inserts one array and `insert_many(0, [QJson(b"1"), QJson(b"2")])` inserts two numbers. Pass a previous `Vec<QValue>` directly to either batch write to reuse the original bytes. Reads share the original bytes. Use `list.get(pos)?.as_bytes().to_vec()` if you need an independent copy.

## Atomic edits

Each batch write records one operation. The list validates all inputs and the entire range before applying the edit.

Inside a [transaction](transaction-and-rollback.md), handling a failed call lets earlier successful edits commit. Propagating the error rolls back the entire transaction. A read-only subscription permits local reads and rejects writes. Use `remove` to remove one element and `Datatype::destroy` to delete the whole datatype.

## Synchronization and storage

A local write resolves positions to [element IDs](core-types.md) while holding the write lock. If another replica inserts between two targets, the original edit still targets those two elements. The greatest logical timestamp wins between competing updates. Removal wins against any update.

Removed elements remain as tombstones so delayed insertions can reference them. List currently retains these records even after synchronization. Each retained element contributes 70 metadata bytes to `get_state_bytes()`, plus the original JSON length while visible. [Collection limits](connectivity.md) apply `max_value_bytes` to each inserted or replacement value and `max_state_bytes` to the final transaction state. Key restrictions apply only to Map.

See [operation complexity](operation-complexity.md#list) for position lookup costs and [snapshot format](snapshot-format.md) for the state transferred to a new subscriber.
