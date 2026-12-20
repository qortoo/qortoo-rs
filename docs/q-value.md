# QValue

Reads share the current JSON as a `qortoo::QValue`. Successful replacements and removals return the previous value in the same form. You can keep the original bytes, decode them when needed, or ignore the result. Replacing a large value does not require parsing it into a Rust object.

## Write inputs

Variable, Map and List use [`IntoQValue`](../src/types/value.rs) for each input. A plain `"123"` stores a JSON string and `b"123".as_slice()` stores the array `[49,50,51]`. Both `QJson("123")` and `QJson(b"123")` store the number `123`.

| Input | What the write does |
|---|---|
| `T` or `&T` where `T: Serialize` | Encode the Rust value and validate the resulting JSON |
| `QJson(input)` or a reference to it | Validate the JSON and copy its exact bytes into shared storage |
| `QValue` or `&QValue` | Move the handle or clone its shared reference without parsing or copying the bytes |

Pass values directly, as in `list.update(0, 42)?`. For a non-`Copy` value such as a `String`, use `list.update(0, &name)?` to keep using `name` after the call. Passing `name` by value moves it into the write.

Use `QValue::try_from(bytes)` with a byte slice or an `Arc<[u8]>` to validate before calling a write. The latter shares the existing allocation. `QJson<T>` accepts any `T: AsRef<[u8]>`, including `&str`, `String`, `&[u8]` and `Vec<u8>`. Wrapping the input defers validation until the write.

List batches accept an iterable with an exact length. Pass an array, vector or slice of serializable values, an array of raw inputs, or a vector of previous values. Use the same input type throughout a batch. For byte literals of different lengths, use `QJson(b"1".as_slice())` and `QJson(b"true".as_slice())` to give both elements the type `QJson<&[u8]>`. Each batch prepares every element before editing the list. An invalid input rejects the entire batch.

```rust
use qortoo::{Client, QJson};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::builder("example", "writer").build_and_open()?;
    let list = client.create_datatype("scores").build_list()?;
    list.insert_many(0, [1, 2])?;
    let previous = list.update_many(0, [QJson(" 3 "), QJson("4")])?;
    list.insert_many(2, previous)?;
    let scores = list.get_many(0, 4)?.iter()
        .map(qortoo::QValue::deserialize::<u32>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(scores, [3, 4, 1, 2]);
    Ok(())
}
```

## Read results

| Call | Return type | Behavior |
|---|---|---|
| `variable.get()` | `QValue` | Initially JSON `null` |
| `map.get(key)` | `Option<QValue>` | `None` for a missing key, `Some` for a stored JSON `null` |
| `list.get(pos)` | `Result<QValue, DatatypeError>` | A missing position returns `InvalidArgument` |
| `list.get_many(pos, count)` | `Result<Vec<QValue>, DatatypeError>` | One local view in visible order. Empty or out-of-bounds ranges return `InvalidArgument` |

Reads share the stored buffers without decoding or copying the JSON. You can pass a read result directly to another write, as in `map.put("backup", variable.get())?`. A later edit leaves the handle unchanged. A type mismatch surfaces when you call `deserialize`.

## Write results

| Datatype | Methods | Result on success |
|---|---|---|
| [Variable](variable.md) | `set` | `QValue` containing the previous value, initially JSON `null` |
| [Map](map.md) | `put`, `remove` | `Option<QValue>` with `None` for a missing key and `Some` for any stored value, including JSON `null` |
| [List](list.md) | `update`, `remove` | `QValue` at the requested position before the edit |
| [List](list.md) | `update_many`, `remove_many` | `Vec<QValue>` in visible order before the edit |

List inserts return `()` because they leave existing values in place. An invalid List position or range produces an error.

## JSON representation

Each value contains exactly one UTF-8 JSON value. Raw writes preserve the accepted bytes, including whitespace, property order, string escapes and number formatting. Typed writes use `serde_json` to encode a `Serialize` input. For example, integer map keys become JSON strings and non-finite floating-point values become JSON `null`. A tuple used as a map key fails to encode. Encoding errors and invalid raw JSON produce `DatatypeError::ValueConversion` before the write changes local state.

A handle owns a share of an immutable buffer. Cloning the handle shares that buffer, which remains available after later edits and after the datatype handle is dropped. Equality compares the bytes, so `1` and `1.0` are distinct.

## Accessing a value

| Method | Result |
|---|---|
| `as_bytes()` | Borrow the original bytes as `&[u8]` |
| `as_str()` | Borrow the original JSON text as `&str`, including quotes around JSON strings |
| `to_value()` | Decode into `serde_json::Value` |
| `deserialize::<T>()` | Decode directly into an owned Rust type implementing `DeserializeOwned` |

Both borrowing methods avoid copying. Each decoding call parses the original bytes independently. If you know the destination type, you can deserialize directly.

```rust
use qortoo::{Client, QValue, QJson};
use serde::Deserialize;

#[derive(Deserialize)]
struct Profile {
    score: u32,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::builder("example", "writer").build_and_open()?;
    let variable = client.create_datatype("profile").build_variable()?;
    let original = br#" { "score": 42 } "#;
    variable.set(QJson(original))?;
    let previous: QValue = variable.set("ready")?;

    assert_eq!(previous.as_bytes(), original);
    assert_eq!(previous.as_str(), r#" { "score": 42 } "#);
    assert_eq!(previous.to_value()?["score"], 42);
    assert_eq!(previous.deserialize::<Profile>()?.score, 42);
    assert_eq!(variable.get().deserialize::<String>()?, "ready");
    Ok(())
}
```

## Conversion errors and rollback

Valid JSON can exceed the limits of a destination type. For example, `1e400` is valid JSON but exceeds the default number range of `serde_json::Value`. Calling `to_value()` on that handle returns `DatatypeError::ValueConversion`. The original bytes remain accessible and the successful write stays in place.

To make decoding a condition of committing a [transaction](transaction-and-rollback.md), propagate the error from the callback. In this example the previous score is a string, so decoding it as a number fails and the transaction restores the string. Handling the error and returning `Ok(())` would allow the replacement to commit.

```rust
use qortoo::Client;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::builder("example", "writer").build_and_open()?;
    let score = client.create_datatype("score").build_variable()?;
    score.set("pending")?;
    let result = score.transaction("replace score", |v| {
        let previous = v.set(7)?;
        previous.deserialize::<u32>()?;
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(score.get().deserialize::<String>()?, "pending");
    Ok(())
}
```

See the [value implementation](../src/types/value.rs) and [cross-datatype tests](../tests/datatype_json.rs) for validation, storage sharing and conversion behavior.
