# Snapshot Format

Snapshots encode a complete CRDT state for replacement on a receiving replica. Counter, Variable, Map and List share a revision-one envelope. Each datatype defines its own uncompressed payload.

This document owns the binary layout. [Connectivity](connectivity.md#the-bundled-backends) describes snapshot ownership and delivery, and [Error Handling](error-handling.md) describes encoding and decoding failures.

## Encoding layers

```text
CRDT state → datatype payload → optional Zstd → QTSN header + stored payload
```

`SnapshotWriteOptions` selects Bitcode or Postcard and compression independently. The SDK writer always leaves Counter payloads uncompressed because they contain only one integer.

Cargo features determine available capabilities. Readers select the decoder from the header, independently of their own writer policy, and can still read Zstd-compressed Counter frames when `snapshot-zstd` is enabled. Unknown or disabled capabilities are rejected without fallback.

The envelope and the metadata for Map and List use fixed byte widths. Tables of codec fields describe logical schemas in declaration order, not fixed offsets or native Rust memory layouts. Bitcode (`bitcode` 0.6) and Postcard (`postcard` 1.x with Serde derives) determine their actual field encoding. In particular, an `i64` field does not imply an eight-byte payload, and codec integers do not use the fixed little-endian layout of the envelope.

### Codec boundaries

The writer selects one codec per snapshot. Each call to Bitcode or Postcard encodes one complete unit from the table below. For Map and List, `N` counts all retained entries, including tombstones.

| Datatype | Input to one codec call | Calls per snapshot |
|---|---|---|
| Counter | `SnapshotCounter` | 1 |
| Variable | `SnapshotVariable` | 1 |
| Map | `[SnapshotMapRow; 32]` | ⌈N / 32⌉ |
| List | `[SnapshotListRow; 32]` | ⌈N / 32⌉ |

An empty Map or List needs no codec calls. With 33 retained entries, the writer encodes two blocks independently. Each block length gives the size in bytes of the encoded block that follows it.

```text
Map or List snapshot with 33 entries
├── QTSN header                               Fixed format
└── Payload                                   Optional Zstd over all fields below
    ├── Entry count                           Fixed format
    ├── CUID count                            Fixed format
    ├── CUID table                            Fixed format
    ├── Block 1 length                        Fixed format
    ├── Block 1 (32 entries)                  Bitcode or Postcard
    ├── Block 2 length                        Fixed format
    └── Block 2 (1 entry + 31 padding rows)   Bitcode or Postcard
```

## Common envelope

The header is exactly 24 bytes. All multibyte integers in this header are unsigned and little-endian. Offsets are relative to the beginning of the snapshot.

```text
Offset      +0        +1        +2        +3        +4        +5        +6        +7
        +---------+---------+---------+---------+---------+---------+---------+---------+
     0  |                  QTSN                 | Revision|   Kind  |  Codec  |Zstd flag|
        +-------------------------------------------------------------------------------+
     8  |                                 Stored length                                 |
        +-------------------------------------------------------------------------------+
    16  |                                   Raw length                                  |
        +-------------------------------------------------------------------------------+
    24  |                        Stored payload (variable length)                       |
        + - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - +
```

| Offset | Bytes | Field | Value or meaning |
|--------|-------|-------|------------------|
| 0 | 4 | Magic | ASCII `QTSN` |
| 4 | 1 | Revision | `1` |
| 5 | 1 | Datatype | `1` Counter, `2` Variable, `3` Map, `4` List |
| 6 | 1 | Codec | `1` Bitcode, `2` Postcard |
| 7 | 1 | Compression | `0` none, `1` Zstd |
| 8 | 8 | Stored length | Bytes after the header |
| 16 | 8 | Raw length | Payload bytes before compression |
| 24 | Stored length | Stored payload | Raw payload or one Zstd frame |

Without compression, stored and raw lengths must match. With compression, the whole raw payload is compressed once, including the counts, CUID table and block lengths for Map and List. There is no per-block compression.

The writer emits one ordinary Zstd frame at level 1 with checksum and content size. The reader accepts one ordinary frame with or without those optional fields, verifies a checksum when present, and requires exactly the declared raw output size. It rejects concatenated frames, skippable frames, trailing bytes, and dictionary IDs; it supplies no external dictionary. Both sides use a maximum reference window of 8 MiB.

## Shared value conventions

A CUID is the 16 ASCII bytes of the Qortoo identifier, using letters, digits, `-`, or `_`. It is not a UUID or a binary integer. The nil CUID is ASCII `0000000000000000`, not sixteen zero bytes.

Lamport clocks are logical `u64` values.

JSON values are stored as UTF-8 text containing exactly one valid JSON value. Validation preserves the original text, including whitespace and number spelling; it does not parse and reserialize a JSON object. A live JSON `null` is distinct from an absent Map value.

Variable, Map and List writers borrow the original text from each validated `QValue` without parsing it again. Readers validate every live value before installing the decoded state.

## Counter payload

Kind `1` encodes one `SnapshotCounter` using the selected codec.

| Field | Logical type | Meaning |
|-------|--------------|---------|
| `value` | `i64` | Current cumulative counter value |

Every `i64` value is valid. No timestamp or per-client contribution table is included. The codec must consume the complete raw payload.

## Variable payload

Kind `2` encodes one `SnapshotVariable` using the selected codec.

| Field | Logical type | Meaning |
|-------|--------------|---------|
| `lamport` | `u64` | Winning timestamp's Lamport clock |
| `cuid` | `[u8; 16]` | Winning timestamp's CUID |
| `value` | String | Original JSON text |

The timestamp preserves LWW ordering after snapshot installation. A normal state requires `lamport > 0`; a nil CUID is allowed. The sole zero-Lamport state is the initial state: nil CUID and exactly the four bytes `null`. Whitespace around `null` does not satisfy that initial-state exception.

Encoding and decoding check this timestamp invariant. The decoder validates the incoming JSON before constructing a `QValue`. The codec must consume the complete raw payload.

## Map payload

Kind `3` uses fixed metadata followed by independently codec-encoded blocks. Entry counts include both live entries and tombstones.

```text
entry_count: u64 little-endian
cuid_count:  u32 little-endian
cuids:       cuid_count × 16 raw ASCII bytes
repeat ceil(entry_count / 32) times:
    block_length: u64 little-endian
    block:        block_length bytes encoded with the selected codec
```

An empty Map has `entry_count = 0`, `cuid_count = 0`, and no blocks: its raw payload is 12 bytes. It still has the common envelope and may be compressed.

### CUID table

Many entries can share the same writer. Map and List snapshots store each 16-byte CUID once and use zero-based indices in the rows to avoid repeating it.

The Map writer visits entries in ascending key order and adds each distinct timestamp CUID to the snapshot-local table at its first occurrence. The table is not sorted by CUID or frequency. Both live entries and tombstones contribute CUIDs.

The reader requires unique, valid CUIDs and `cuid_count <= entry_count`; every used row must reference an existing table entry. It does not require the writer's first-occurrence order or require every table entry to be referenced.

### Blocks and rows

Every block encodes a fixed array `[SnapshotMapRow; 32]`, including the final partial block. Each row has this logical schema:

| Field | Logical type | Meaning |
|-------|--------------|---------|
| `key` | String | UTF-8 Map key |
| `lamport` | `u64` | Entry timestamp's Lamport clock |
| `cuid_index` | `u32` | Index into the CUID table |
| `value` | `Option<String>` | `Some(JSON text)` for live entries; `None` for tombstones |
| `tombstone_sseq` | `Option<u64>` | Exact positive server sequence of the winning Remove, when known. Live entries and unapproved local deletions carry `None`. |

For example, `Some("null")` is a live JSON null; `None` is a deletion tombstone. No separate live/deleted byte is defined by this format: the selected codec encodes the option.

Rows are strictly ascending by Rust string key order across all blocks. Duplicate or unsorted keys are invalid. Each used row requires a positive Lamport clock, a valid CUID index, and valid JSON when live. The snapshot decoder imposes no additional key naming rule.

Unused rows in the final block must exactly equal this padding row:

```text
key = "", lamport = 0, cuid_index = 0, value = None, tombstone_sseq = None
```

Padding is not an entry and its CUID index is not resolved. A full block holds 32 entries. The example below shows how a Map or [List](#list-payload) with 33 retained entries and two distinct CUIDs fills a second block. Read the raw payload from left to right after decompression.

```mermaid
flowchart LR
    counts["Entry count = 33<br/>CUID count = 2"] --> table["CUID table<br/>2 × 16 bytes"]
    table --> first["Block 1 length<br/>8 bytes"]
    first --> full["Block 1<br/>32 entries"]
    full --> second["Block 2 length<br/>8 bytes"]
    second --> last["Block 2<br/>1 entry<br/>31 padding rows"]
    classDef meta fill:#e2edfa,stroke:#4773a8,color:#16395e
    classDef data fill:#dcf5ec,stroke:#30816b,color:#124c3c
    class counts,table,first,second meta
    class full,last data
```

The entry count determines the number of blocks and used rows; there is no separate block count or used-row count. Each codec must consume exactly its block's bytes, and no bytes may follow the last block.

Decoding rebuilds the live and tombstone counts and preserves any stored deletion sequences. Decoding bytes alone leaves those sequences unverified against a server checkpoint.

In a subscription response, every tombstone must carry a deletion sequence in `1..=checkpoint.sseq` and every row's Lamport time must be at most the envelope clock. A zero server head requires zero entries and a zero clock. The receiver installs the state after the complete candidate passes validation.

## List payload

Kind `4` stores List in RGA link order, including tombstones. It uses the [Map payload](#map-payload) layout for counts, CUID bytes and length-prefixed blocks. An empty List has a 12-byte raw payload.

The writer walks each element's creation CUID and then its last modification CUID, assigning each distinct CUID an index on first use. A List can therefore have up to two CUIDs per retained element.

Each block encodes 32 rows in the following field order. Unused rows in the last block have zero in every integer field and `None` in both option fields.

| Field | Logical type | Meaning |
|---|---|---|
| `lamport` | `u64` | Positive insertion Lamport clock |
| `cuid_index` | `u32` | Inserting writer's CUID index |
| `ordinal` | `u32` | Zero-based position in the original insertion batch |
| `current_lamport` | `u64` | Lamport clock of the current value or winning deletion |
| `current_cuid_index` | `u32` | Modifying writer's CUID index |
| `value` | `Option<String>` | Original JSON text for a live value, or `None` for a tombstone |
| `tombstone_sseq` | `Option<u64>` | Highest accepted deletion sequence for this element, when known |

The first three fields identify an element uniquely across all blocks. Both CUID indices must resolve. Only an initial live value can have equal creation and modification clocks, and then both writers must match. Updates and deletions require a later clock. Concurrent deletions can supply the winning timestamp and the highest accepted sequence independently.

Live rows require valid JSON and no deletion sequence. A local tombstone may lack approval. A stored sequence must be positive and a subscription tombstone must have a sequence at or below the server head.

The subscription clock bounds every timestamp. The clock and server sequence must either both be positive or both be zero. A zero head requires an empty List.

The receiver rebuilds links, the ID index, live count and logical byte count from the rows. Arena indices and free space stay local. Retaining deleted predecessors lets subsequent inserts resolve the same IDs as history replay. The receiver takes its clock from the snapshot transaction even if no elements remain.

## Receiver validation and state replacement

`SnapshotLimits` bounds complete frame bytes (including the header) and raw payload bytes during encoding and decoding. Limits are inclusive. Encoding and decoding can require additional heap memory. See [Snapshot Receiver Policy](client-and-datatype-builder.md#snapshot-receiver-policy) for configuration.

Readers reject truncated fields, inconsistent lengths, malformed codec data, invalid domain values, and excess input. Unknown revisions or kinds are unsupported; a known kind that differs from the target CRDT is invalid.

Decoding builds and validates a candidate before `Crdt::restore_snapshot` replaces the existing state. A failed decode leaves that state intact.

## Implementation and format checks

| Concern | Source |
|---------|--------|
| Shared snapshot encoding and decoding | `src/datatypes/crdts/snapshot/mod.rs` |
| Header, fixed lengths and compression dispatch | `src/datatypes/crdts/snapshot/wire.rs` |
| Bitcode and Postcard dispatch and complete consumption of each encoded unit | `src/datatypes/crdts/snapshot/payload.rs` |
| Zstd framing and bounded output | `src/datatypes/crdts/snapshot/compression.rs` |
| Counter / Variable / Map / List schemas | `src/datatypes/crdts/snapshot/{counter,variable,map,list}.rs` |
| Capability IDs and snapshot byte limits | `src/types/snapshot.rs` |
| Candidate installation and operation-specific errors | `src/datatypes/crdts/crdt.rs` |
| Map and List CUID tables | `src/datatypes/crdts/snapshot/cuid_table.rs` |
| Map and List timestamp, JSON and deletion sequence validation | `src/datatypes/crdts/snapshot/timed_node.rs` |
| Golden Map bytes for 0, 1, and 33 entries, both codecs without compression | `src/datatypes/crdts/snapshot/tests/fixtures/` |
| Golden comparison, malformed input, domain validation, and JSON preservation | `src/datatypes/crdts/snapshot/tests/mod.rs` |
