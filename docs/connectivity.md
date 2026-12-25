# Connectivity

Connectivity links a client and its datatypes to a synchronization backend. Opening a client returns its collection information. Each datatype then exchanges its transactions and progress with the backend. See [`docs/event-loop.md`](event-loop.md) for how exchanges are scheduled.

## Model

| Term | Meaning |
|------|---------|
| Backend | An implementation of the connectivity contract that a client exchanges through |
| Exchange | One call carrying what the client has and returning what the backend answers |
| Package | The value carried in both directions of an exchange, naming the datatype and holding the work |
| Resource | The datatype a package refers to, addressed by collection and key |
| Client open | Registering a client identity for a collection and returning its information |
| Registration | Attaching a datatype to the backend so it can be notified of work from elsewhere |
| Realtime | Whether the backend tells clients when work arrives, rather than waiting to be asked |
| Progress | The pair of sequence numbers describing how far a client and the backend have acknowledged each other |

A backend opens clients, handles datatype registrations, performs exchanges, and reports whether it is realtime.

```mermaid
flowchart TD
    WD["a datatype's wired layer"]
    Client["Client::open()"]
    C["connectivity contract:<br/>open_client · register · exchange · realtime?"]
    N["default backend<br/>answers this client alone"]
    L["local backend<br/>shares between in-process clients"]
    S["per-resource server state:<br/>CRDT, clock, subscribers, progress, history"]

    Client -->|open_client| C
    WD -->|exchange| C
    C -.->|implemented by| N
    C -.->|implemented by| L
    L --> S
    S -.->|notify, when realtime| WD
```

## Rules and Guarantees

**Opening a client registers its identity.** `Client::open()` sends the collection and CUID through the backend. On success, the client stores the returned `CollectionInfo` once and `Client::is_open()` returns `true`. A failed call can be retried with the same CUID. `LocalConnectivity` retains one record per collection and CUID for its lifetime. A repeated open request with the same identity returns the existing collection information. Datatype registration requires that the CUID has opened the collection and returns `ConnectivityError::ClientNotOpen` otherwise, before a Push/Pull exchange. Registration and subscription progress remain per datatype.

**An exchange carries one datatype's work.** A package names its resource, the sending client, the datatype's state and progress, and the transactions submitted for acceptance. The response carries the work the client should apply and either the new state or an error.

## Collection Policy

Call `LocalConnectivity::create_collection(name, info)` to configure a collection before opening a client for it. Use `create_collection_with_options(name, info, options)` to set server-only `LocalCollectionOptions`. Its `snapshot_write_options` selects the codec and compression for the collection. Counter snapshots always use the selected codec with no compression. `create_collection` uses the backend's default writer. Clients read the codec and compression from the snapshot header. Use `LocalCollectionOptions::new(writer)` to set a writer with both server policy checks enabled.

Opening the first client for an unconfigured collection uses default limits and server options. Opening a client returns the shared `CollectionInfo`. Both the shared information and the server options stay fixed for the lifetime of the collection. `NullConnectivity` returns default limits and does not retain client records.

| Field | Default | Meaning |
|-------|---------|---------|
| `max_state_bytes` | 0 | Inclusive logical state size per datatype, counting Map and List tombstones |
| `max_key_bytes` | 0 | Inclusive UTF-8 byte size of an individual Map key |
| `max_value_bytes` | 0 | Inclusive uncompressed JSON byte size of each Map value or List element |
| `forbidden_keys` | Empty | Map keys disallowed by exact, whole-string match |
| `max_snapshot_bytes` | 10,000,000 | Inclusive encoded snapshot size, including the header |
| `max_transmission_bytes` | 4,000,000 | Byte limit for a batch of transactions. A single transaction may exceed it |

Collection creation requires at least 1,000 bytes for the snapshot limit and the transmission batch target. The client decoder applies its own input limit to each received snapshot. Zero disables a state, key, or value limit. When enabled, state limits must be at least 10,000 bytes and key and value limits must each be at least 10 bytes. Opening the client makes this configuration available to it. The client checks keys and values on each Map Put and each value in a List insert or update. It checks logical state size at transaction commit. A datatype already over its state limit may commit a transaction that strictly reduces its size. Map reads and removes can use forbidden keys. Removes still count the resulting tombstones toward the state size.

By default, the local backend applies the same checks to every new transaction in its candidate state, including writes merged with changes from other clients. Set `LocalCollectionOptions::validate_writes` to `false` to skip server checks on Map Put keys and values, including forbidden keys, and on List insert and update values. Set `validate_state_size` to `false` to skip the server's logical state size check.

Client write checks and server protocol validation still apply. The backend publishes the batch only if every transaction passes the applicable checks. A rejected batch leaves the client's pending writes and sync progress in place for retry. Later transactions stay behind the rejected ones until the server can accept them. Already accepted remote transactions and snapshots bypass write admission.

The backend encodes a snapshot when a client subscribes. The complete frame must fit both `max_snapshot_bytes` and the default `SnapshotLimits::max_frame_bytes`. The raw payload must fit the default `SnapshotLimits::max_raw_bytes`. Exceeding any of these limits fails the subscription with `E307` before the server records subscription progress. Existing subscribers can continue syncing transactions while new subscriptions fail. A new subscription can succeed once the state fits again. Subscribers may enforce stricter decoder limits. Push and Pull each use `max_transmission_bytes` as a target for the sum of transaction sizes. Both send a transaction larger than the target on its own. A subscription snapshot always travels as one transaction under the separate snapshot limits.

On Push, `has_more` means the client has buffered writes beyond this batch. On Pull, it means the server has more history after this page. If either side has more work, the client applies the response and continues from its new checkpoint in the same sync call, even for a readonly client with no pending writes. A continuation must advance `sseq`. An unsubscribe retains its generation and stays `Unsubscribing` until both directions finish, then the server closes the subscription and returns `Disabled`.

## Datatype Exchange

**A resource is addressed by collection and key.** Both bundled backends look up their state by that pair, so two clients converge exactly when they use the same collection and key.

**The datatype's state drives the exchange.** A backend dispatches on the state the client declares — creating, subscribing, subscribing-or-creating, subscribed, unsubscribing — and its answer is what moves the datatype's lifecycle forward. Every backend must honor the state set defined in [`docs/datatype-state.md`](datatype-state.md).

**Progress decides what is sent and what is skipped.** A client sends the transactions the backend has not acknowledged, and the backend returns those the client has not seen. A transaction the client already applied is skipped rather than applied twice.

**The push buffer holds unacknowledged work.** After the response is successfully applied, the client advances its checkpoint and removes whole buffered transactions up to the acknowledged `cseq`, freeing their accounted buffer capacity. Partial acknowledgements retain the remaining transactions for the next request; repeated acknowledgements remove nothing twice. A lost response or failed response application does not advance the checkpoint or reclaim the batches. Snapshot replacement and error recovery retain their own reset policies; this rule does not make remote CRDT application atomic on failure.

The push buffer caches each committed transaction's size. While measuring it, the client records the positions of Map Remove and List Delete operations. Only transactions with deletions need a position list. A List batch uses one position and shares its original target IDs. This local index does not change the request or the transaction size used for capacity limits.

When acknowledging a history page, the client counts every transaction in sequence order to locate the server sequence for each indexed deletion. All deletions in the same transaction share that sequence. The buffer drops positions together with their transactions. A snapshot supplies no local deletion sequences.

An acknowledgement cannot exceed the client sequence sent in that request, including when new local writes finish during network exchange. Response checkpoints must not regress, and server progress must cover the newly acknowledged client transactions. Invalid progress is rejected before applying the response and follows the protocol-error recovery policy in [`docs/error-handling.md`](error-handling.md). The buffer retains its last accepted `cseq` when empty, so sequence checks still apply to the next enqueue.

**Registration is what makes notification possible.** A datatype registers with the backend when its event loop starts, handing over the channel the backend can use to tell it that work has arrived. A backend that is not realtime never uses it.

**The notification itself is never dropped; what it triggers can be.** Registration hands the backend a channel that does not drop what is sent to it, so a realtime backend's "a push succeeded" reaches every registered client. What each client does in response is its own decision — checking whether the notification means there is actually anything new to pull, and if so, asking its own event loop to check again — and that second, client-local step is the one allowed to be dropped if one is already pending. See [`docs/event-loop.md`](event-loop.md) for exactly which channel that is and why.

**Push/Pull refusals come back inside the package.** A backend that refuses a Push/Pull request reports the reason in the response package, so the client can distinguish the refusal from an unreachable backend. Both become typed errors with recovery actions; see [`docs/error-handling.md`](error-handling.md).

**Limits on the guarantees.** The default backend is not a network: it answers the calling client and shares nothing, so two clients built with it never converge. The local backend shares only within one process. Neither is a durable store — nothing survives the process. The backend contract is also not yet a public extension point: its error type stays internal, so an out-of-process backend is possible in shape but not yet supported as published API.

## The bundled backends

**The default backend** is what a client gets when none is supplied. It holds no state and answers from the declared state alone: a creating or subscribing-or-creating datatype becomes subscribed, a subscribing one is accepted only if it brings no transactions, an unsubscribing one becomes disabled, and a readonly client attempting to create is refused. It reports itself as realtime. It exists so that building a client works with no backend wired up, and so tests and examples that do not need sharing do not have to set one up.

**The local backend** simulates a server for clients in one process. It keeps per-resource state created the first time a datatype registers for that resource, and it can be switched between realtime and manual. Each resource groups its CRDT, maximum accepted Lamport time, server sequence, client progress, and transaction history in `SyncedState`. That state owns batch acceptance, history pulls, and snapshot generation.

`LocalDatatypeServer` manages resource identity, lifecycle, and notifications. Its DUID is nil until a creation request succeeds; creation requests with a nil DUID are rejected before changing backend state. Registration alone does not create the resource, and creation can succeed without transactions.

Active logical subscriptions are stored in `SyncedState.checkpoints`: each entry pairs accepted client `cseq` with reported applied server `sseq`. Readonly and empty subscriptions also have entries; unsubscribe removes the entry, clearing both progress boundaries together. Each subscription has a `u64` generation (`sub_gen`), allocated by a client-wide atomic counter shared by all its datatypes. New subscriptions and recovery allocate a larger generation; retries retain it.

Datatype push/pull exchanges remain independent, with one exchange in flight per datatype. A CUID belongs to one running client instance and is not reused after restart.

Each `LocalDatatypeServer` owns a `HashMap<Cuid, u64>` of maximum subscription generations for its resource, including active and ended subscriptions. The existing server lock protects this map; generation lookup and recording take no additional lock. Datatype servers decide when to reject requests or record a generation. Checkpoint presence determines whether a subscription is active.

Older requests, and newer requests that do not start a subscription, return `MissingSubscription` without changing the active subscription. A valid newer `Subscribing` request replaces it with fresh progress; `SubscribingOrCreating` does so through its snapshot subscription branch when the requested DUID differs.

On an existing resource with the same DUID, `Creating` and the creation branch of `SubscribingOrCreating` accept only retries of the same active generation. A newer generation or a CUID without an active subscription receives `MissingSubscription`, with or without transactions, and must recover through a snapshot before writing. Initial creation of an uncreated resource remains allowed; `Creating` with a different DUID still returns `CreateFailed`. Failed validation or batch application retains both the old progress and maximum generation.

Same-generation retries preserve accepted client sequences and GC progress, so accepted transactions are not applied twice.

Clients ignore responses from retired generations, including errors, before applying data or triggering recovery. Recovery discards this client's unaccepted pending work and requests a snapshot; accepted server data and other clients' transactions remain intact.

Unsubscribe removes active checkpoint, client sequence, and GC progress while keeping the maximum generation in the client record, including when its final batch fails. With no active subscription, requests at or below that bound return `MissingSubscription`; repeated unsubscribe instead succeeds with `Disabled` without accepting transactions or removing a newly registered handle. A newer valid start can establish fresh progress. An older unsubscribe cannot end a newer active subscription.

These maximum generations survive removal and recreation of the resource within the same `LocalConnectivity`. The live server, CRDT, and history are released when the last registration and subscription end. At removal, the server's generation map moves into `LocalConnectivity`; registration moves it back into the replacement server. Active servers and retained maps share one registry lock, so removal and restoration are atomic with respect to registration and request processing. Requests for an absent resource consult its retained map. These records retain one generation upper bound per resource/CUID and accumulate without expiry for the backend's lifetime. A new backend clears them: there is no durable restart fence. Generation comparison is not authentication or transport security.

New transactions are executed in server order under the resource write lock. The backend records how to undo each change and applies those records in reverse order if any transaction or collection policy check fails. It publishes the clock, history, and acknowledgement progress after the whole batch succeeds. A failed creation does not publish a resource.

The backend ignores transactions at or below the previously accepted client sequence as retransmissions. The remaining transactions must have consecutive increasing client sequences. Duplicates, backward sequences, or gaps reject the entire batch. Responses continue to exclude the requesting client's own transactions.

When a subscription ends, its client-sequence deduplication entry is removed after the final push is processed. A fresh subscription from the same client can therefore start its local sequence at zero without inheriting the previous subscription's accepted sequence.

Push `checkpoint.sseq` acknowledges the last server boundary successfully applied by that client. Pull `checkpoint.sseq` ends the contiguous history prefix covered by this page. The prefix includes the client's own transactions, which consume no response bytes. Pull `checkpoint.cseq` acknowledges only the client's writes covered by that prefix.

Sending the page does not acknowledge client application. The backend trusts each client's reported applied boundary and tracks it monotonically per subscription, without tracking which responses it previously provided. The reported boundary must not exceed the server head before the request is processed. This bound is checked separately from identity, with the same protocol error message across creation, subscription, and active-subscription processing.

A new subscription must start with checkpoint zero. Identity, progress, and batch validation must succeed before its applied boundary advances. Clients must report only successfully applied state: an incorrect acknowledgement can advance the safe boundary prematurely and make history pruning discard transactions that client still needs.

The server's internal `sseq_history_prunable` is the minimum applied boundary across all logical subscribers, including the requesting client and readonly subscribers. With no subscribers it is the server head. Wired registration alone does not enter this calculation. A new subscription starts at the existing history boundary; resending its snapshot preserves its previous applied boundary. The history boundary is not transmitted to clients.

Unsubscribe processes the final push, removes the subscription and its active sequence metadata, retains its maximum subscription generation, and recomputes the boundary over the remaining subscribers.

`LocalDatatypeServer::process` creates the response, converts state-specific errors into Disabled responses, and sets the server-issued GC boundary. Private state-specific processors update the shared response and return `PushPullError` on rejection. Creation, subscription, and client-push validation use read-only helpers before backend mutations.

Unsubscribe cleans up its subscription even when its final push is rejected. Failed final batches retain the existing unsubscribe cleanup behavior without acknowledging that batch. Applied acknowledgements protect incremental history; they do not authorize tombstone GC.

After successful request processing, the local backend removes history transactions through `sseq_history_prunable`. It first captures the response's transaction references, so even a delayed request can receive all retained transactions it needs before this request prunes them. History uses a prefix-removable queue, and `sseq_history_pruned` records the last transaction removed. Pruning does not change the server head, CRDT, or accepted client-sequence deduplication metadata. Existing pull references remain valid after history removal. Transaction payloads are freed only when their last reference is dropped; queue capacity need not shrink immediately.

An incremental request with `checkpoint.sseq == sseq_history_pruned` can pull from the next sequence. One below `sseq_history_pruned` is rejected with `ProtocolViolation("requested server history has been pruned")` before accepting transactions or advancing applied progress. This includes creation retries and even entirely deduplicated requests. The client follows the existing `Disabled`/reset path, clearing its pending push buffer and transaction rollback record. Unaccepted edits can be lost from synchronization; reset does not roll back the local CRDT, and there is no automatic snapshot replacement, rebase, or transaction recovery API for this failure.

New and repeated snapshot subscriptions can still start at checkpoint zero after pruning. They use the backend snapshot and retain the existing safe-boundary initialization rules. Failed requests do not advance `sseq_history_pruned`. An unsubscribe failure still removes its subscription; the resulting higher safe boundary can be pruned by a later successful request. Removing the resource after its last local registration and subscription ends remains a separate lifecycle action.

Pruning runs at successful request boundaries without a background worker. `LocalConnectivity` does not expire subscriptions by TTL. Elapsed time or a pause in synchronization does not remove a subscriber from history or GC protection; an idle subscription remains protected until it explicitly unsubscribes. An idle, readonly, or manually synchronized subscriber can therefore hold either boundary indefinitely. Pruning does not guarantee a fixed memory bound.

A creation retried after a lost pull receives intervening transactions from other clients as well as its deduplicated client checkpoint. This also applies to subscribe-or-create retries of the creating client, which retain creation semantics instead of replacing local state with a subscription snapshot.

A subscription receives a snapshot serialized from the backend's accepted CRDT, with its server `sseq` and Lamport clock captured under the same resource lock. Snapshot bytes are created on subscription, not on every push. The boundary includes successfully accepted transactions even if their originating client lost its response. It excludes edits that have not been sent. The snapshot transaction's envelope CUID is nil; originating CUIDs inside CRDT conflict metadata are preserved, and the subscriber retains its own local identity.

The receiver requires a non-nil response DUID, a single Snapshot operation with transaction cseq zero, a snapshot sseq matching the response checkpoint, and an empty transaction tail. Successful installation restores the envelope clock and the response checkpoint's cseq. Envelope or decode failure preserves the previous state and pending writes until recovery runs.

`LocalConnectivity::new_arc()` uses `SnapshotWriteOptions::default()`: native bitcode and Zstd level 1. Both APIs require `snapshot-bitcode` and `snapshot-zstd`. `new_arc_with_snapshot_options(options)` sets the backend's default writer options. Each collection uses its own fixed options to write snapshots for subscribers. Writer enum variants exist only for enabled Cargo features.

All datatypes use the revision-one `QTSN` envelope: a 24-byte header carries the revision, datatype kind, codec, compression, stored length, and raw length. Payloads use bitcode or Postcard, followed by optional whole-payload Zstd compression. Map metadata uses a snapshot-local CUID table and fixed 32-row blocks; JSON bytes and live-null/tombstone distinctions are preserved. The reader requires complete input consumption. Zstd permits one ordinary frame, no dictionary, and at most an 8 MiB reference window. There is no legacy-format fallback. See [Snapshot Format](snapshot-format.md) for header offsets and each datatype's payload schema.

Capture is fallible. A failure returns `SnapshotUnavailable` without publishing a snapshot, advancing subscription progress or generation, or pruning history. Existing subscription checkpoints are restored when a new-generation subscription fails. Other already accepted pushes remain accepted. On the client, limits and candidate validation run before replacing the CRDT or clock. Snapshot failures disable the datatype and clear its push buffer and transaction record through the existing recovery policy, without automatic retry.

Snapshot generation never acquires a client's transaction gate, invokes client callbacks, or looks for a live provider. Registrations hold weak wired references, so dropping client handles preserves backend state and history without retaining client runtime ownership. Explicitly removing all subscriptions and registrations discards the resource. See [Runtime Resources](runtime-resources.md#shutdown-and-backend-ownership).

A test-only interceptor can wrap a single datatype's exchanges, inspecting or altering what goes out and injecting an error on what comes back. It is reachable only from test builds.

### Datatype deletion

LocalConnectivity accepts a `Destroying` request from an active read-write subscription. The request carries the target DUID and subscription generation. It leaves transactions, snapshots, pagination, checkpoints, and GC progress at their default values.

The backend removes the resource from the active registry and records completion under the same registry lock. Earlier writes may be accepted into the deleted resource. Connected peers receive an `Event::Notify` carrying `Notification::DatatypeDeleted` for their subscription generation. If a peer misses the notification, its next Push/Pull returns `ResourceDeleted`, ending the old subscription without snapshot recovery. Registration for a retired DUID also returns `ResourceDeleted`, stopping automatic recovery before another Push/Pull.

The backend retains one receipt per deleted DUID for its in-memory lifetime. A retry by the original requester and generation receives the same success even if another resource now uses the key. Deletion also retires registered provisional DUIDs, so a delayed first request cannot revive a handle registered before deletion. A new creation on that key requires a fresh matching registration and a new DUID. Snapshot bootstrap gives a new subscriber the replacement DUID and its state.

The default backend, NullConnectivity, always acknowledges a `Destroying` request with `Disabled`. The client detaches its own handle.


## Behavior

**Two clients sharing a datatype.** Both build a datatype with the same collection and key against the same local backend. The first to push creates the backend resource. The second receives its accepted-state snapshot. From there each new transaction reaches the other client either on notification or at the next exchange.

**A datatype with the default backend.** Every exchange succeeds and moves the lifecycle forward, so the datatype reaches subscribed and stays writable, but nothing it pushes reaches another client and nothing arrives. This is the shape most surprising to a new reader: the datatype looks fully functional and shares nothing.

**A backend that is switched to manual.** Nothing is pushed until the application asks for a synchronization. This is what makes an ordering deterministic in a test — with realtime on, a push can happen before a handler is registered.

**A client that leaves.** Existing clients may unsubscribe or lose their wired instances. Later subscriptions still receive the backend snapshot while the resource remains retained. No client is promoted to snapshot provider.

**A refusal.** The backend rejects a push — a type mismatch, a client that is not subscribed, a protocol violation — and returns the reason in the package. The client turns it into a typed error whose recovery action disables the datatype.

## Rationale

**The backend is a contract, not a fixed set of choices.** Synchronization is the part most likely to be replaced: a different transport, a different server, a test double. Expressing it as something to implement rather than as a closed set of alternatives means adding one does not touch the datatype layers at all.

**The whole exchange is one call.** A backend that could be asked several questions per synchronization would have to define what happens when only some of them succeed. One call with one package makes an exchange atomic from the client's point of view: it either has an answer to apply or an error to route.

**Refusals travel inside the package rather than as call failures.** "The backend said no" and "the backend could not be reached" need different recoveries — one is permanent, the other is worth retrying. Keeping them in different channels means the client does not have to reverse-engineer which happened from an error string.

**The backend owns subscription state.** A client's current value can contain unsent edits. Maintaining one accepted CRDT per backend resource provides consistent subscription snapshots without keeping a second CRDT per client, echoing self transactions, or replaying the entire history on each subscription. During a Push, the backend holds one rollback record per changed operation. These records preserve prior values by sharing immutable payloads and are released when the batch ends.

**A client is allowed to drop its own follow-up check, not the notification that caused it.** Queuing every follow-up would turn a burst of notifications into unbounded memory on the receiving client for no benefit, since one pending check already promises the next exchange will happen. Because progress is compared on every exchange rather than trusted from the notification's payload, a dropped follow-up delays convergence but cannot break it.

**The interceptor is reachable only from tests.** Nothing in production has a reason to alter an exchange in flight. Gating the way to obtain it, rather than the type, keeps the wired layer free of conditional compilation while still keeping the capability out of production builds.

## Code Map

| Concern | Location |
|---------|----------|
| The backend contract: open clients, register datatypes, exchange, realtime | `src/connectivity/mod.rs` |
| The package exchanged in both directions, and how a resource is addressed | `src/types/push_pull_pack.rs` |
| The default backend | `src/connectivity/null_connectivity.rs` |
| The local backend and its per-resource map | `src/connectivity/local_connectivity.rs` |
| Per-resource state: CRDT, clock, subscribers, progress, history, and the per-state handling | `src/connectivity/local_datatype_server.rs` |
| The test-only exchange interceptor | `src/datatypes/wired_interceptor.rs` |
| The caller: building the outgoing package and applying the response | `src/datatypes/wired.rs`, `src/datatypes/pull_handler.rs` |

| Verified by | Tests |
|-------------|-------|
| Invalid operation batches leave backend state and progress unchanged | `can_reject_a_late_batch_failure_without_advancing_backend_state`, `can_keep_a_failed_creation_unpublished` in `src/connectivity/local_datatype_server.rs` |
| Subscription is independent of client lifetime and transaction gates | `can_serve_a_snapshot_without_accessing_client_state` in `src/connectivity/local_datatype_server.rs` |
| Subscription includes accepted work before its creator applies the response | `can_subscribe_before_the_creator_applies_its_accepted_response` in `src/connectivity/local_datatype_server.rs` |
| Unsent edits do not leak into new subscriptions | `tests/snapshot_state.rs` |
| Two clients converge over a shared backend | `can_sync_bidirectionally_between_two_clients` in `src/connectivity/local_datatype_server.rs` |
| Each declared state is handled | `can_process_creating`, `can_process_subscribing`, `can_process_subscribe` in `src/connectivity/local_datatype_server.rs` |
| Refusals: unsubscribed pusher, type mismatch, disabled client, readonly with work | `can_reject_subscribed_push_from_unsubscribed_client`, `can_reject_type_mismatch_in_subscribed_push`, `can_reject_push_from_disabled_client`, `can_reject_readonly_unsubscribing_with_transactions` in `src/connectivity/local_datatype_server.rs` |
| Unsubscribing a client that was never subscribed is not an error | `can_unsubscribe_not_subscribed_client_gracefully` in `src/connectivity/local_datatype_server.rs` |
| Backend snapshots survive removal of client registrations | `can_subscribe_from_backend_state_after_clients_are_removed` in `src/connectivity/local_datatype_server.rs` |
| A creator can unsubscribe without changing snapshot ownership | `can_keep_serving_snapshots_after_the_creator_unsubscribes` in `src/connectivity/local_connectivity/tests.rs` |
| Live resource state is discarded when the last client leaves | `can_remove_server_when_last_client_unsubscribes` in `src/connectivity/local_connectivity/tests.rs` |
| Same-DUID creation in a new generation requires snapshot recovery | `can_require_a_snapshot_before_recreating_an_existing_resource` in `src/connectivity/local_datatype_server/tests/protocol.rs`, `can_recover_a_new_creation_generation_with_a_snapshot` in `src/connectivity/local_datatype_server/tests/client_sync.rs` |
| Retired generations fence delayed starts across resource recreation | `can_preserve_client_generation_bounds_across_resource_recreation` in `src/connectivity/local_connectivity/tests.rs`, `can_fence_retired_generations_and_accept_a_fresh_subscription` in `src/connectivity/local_datatype_server/tests/protocol.rs` |
| Realtime and manual differ in when work moves | `can_compare_manual_and_realtime_local_connectivity` in `src/connectivity/local_connectivity/tests.rs` |
| A realtime push notifies the other clients | `can_notify_other_clients_after_realtime_push` in `src/connectivity/local_connectivity/tests.rs` |
| The default backend's answers, including its edge cases | `can_deal_with_edge_cases_in_null_connectivity` in `src/connectivity/null_connectivity.rs` |

## Related Concepts

- [`docs/architecture.md`](architecture.md) — where the exchange sits and which lock is held around it
- [`docs/event-loop.md`](event-loop.md) — what schedules an exchange and how notifications are consumed
- [`docs/datatype-state.md`](datatype-state.md) — the states a backend dispatches on and the transitions it may answer with
- [`docs/error-handling.md`](error-handling.md) — how a refusal and an unreachable backend become different recoveries
- [`docs/transaction-and-rollback.md`](transaction-and-rollback.md) — the transactions an exchange carries
- [`docs/core-types.md`](core-types.md) — the identities and sequence numbers a package carries


### Recovering a missing subscription

When a request is rejected with `MissingSubscription`, the client discards pending transactions and its old checkpoint, then requests a backend snapshot on the same instance. The local lifecycle uses `SubscribingOrCreating`, but the recovery packet uses the existing transaction-free `Subscribing` request. This keeps same-DUID recovery separate from normal creation retries. Recovery allocates a new subscription generation while retaining the server identity checks. The client applies the recovery snapshot even when its DUID is unchanged. Local writes made while waiting for that snapshot are replaced along with the old local state.

The event loop restores its local registration and makes one immediate recovery attempt, including when realtime synchronization is disabled. The original `sync()` succeeds if that attempt succeeds. A repeated missing subscription disables the datatype; a transient transport failure retains the existing backoff policy. A missing resource is not automatically recreated. This recovery uses the completed request/response ordering of `LocalConnectivity`; it does not establish a remote transport cancellation guarantee or implement subscription expiry.


### Pending-aware GC coordination

History retention and tombstone GC use separate progress boundaries:

| Field | Direction or owner | Meaning |
|---|---|---|
| `checkpoint.sseq` | client request / server response | Applied server progress |
| `sseq_history_prunable` | server only | Minimum applied progress across logical subscriptions |
| `sseq_history_pruned` | server only | Last transaction removed from retained history |
| `sseq_gc_safe` | client request | Client acknowledgement from `MutableDatatype.sseq_gc_ack` |
| `sseq_gc_safe` | server response | Server boundary computed from internal `sseq_gc_safe` |

`PushPullPack` uses the same `sseq_gc_safe` field in both directions. Its meaning is determined by the exchange direction; request acknowledgements are never reflected as response authority. The server keeps history pruning internal. Clients discard accepted push-buffer transactions using the response's `checkpoint.cseq`, independently of other subscribers' applied progress.

After applying an entire successful response and removing acknowledged transactions, the client advances `sseq_gc_ack` to its applied checkpoint only if the push buffer is empty. This observation and update run under the transaction gate and mutable lock. A size-limited push may leave older transactions pending even after remote changes have been applied; those pending transactions prevent GC acknowledgement advancement. New local writes do not regress an existing acknowledgement because they use the already-applied logical clock. The updated acknowledgement is sent as `sseq_gc_safe` in the next request, not retroactively in the current one. Errors, response loss, and failed application do not advance GC progress.

Each active server subscription stores its accepted/applied checkpoint and an effective GC protection boundary in one record. A new snapshot subscription starts at the last issued `sseq_gc_safe`, while its client's acknowledgement still starts at zero. Snapshot delivery or retry does not advance that protection. Subsequent successful requests advance it with the maximum of the stored boundary and the reported acknowledgement. Readonly subscriptions participate in the minimum. Registration-only handles do not. With no active subscriptions, the server retains its last issued GC boundary instead of automatically advancing to the head.

Before accepting transactions, the server validates `request.sseq_gc_safe <= checkpoint.sseq <= pre-request head` along with the existing state-specific checks. Failed requests do not publish acknowledgement progress or advance the issued GC boundary. Response stubs initialize `sseq_gc_safe` to zero; the server supplies its own response value. Successful responses must keep `sseq_gc_safe` within their response checkpoint. The client does not retain the received GC boundary or compare it with previous responses; monotonic GC issuance is maintained and tested on the server.

Automatic snapshot recovery resets the client GC acknowledgement along with the checkpoint. The server bootstraps the new subscription from its current GC floor. Snapshot replacement still discards writes committed while waiting for the snapshot. `NullConnectivity` returns zero GC progress and performs no collection.

LocalConnectivity records each accepted Map deletion's server sequence only on the current tombstone with the matching key, Lamport time, and writer. A rejected write batch discards its candidate approvals along with its state changes. For a successful Pull without a snapshot, the client validates the response identity and checks that remote transactions have strictly increasing positive server sequences within the response checkpoint. It skips the prefix at or below its applied checkpoint. The remaining count must equal the server sequence advance minus the acknowledged client sequence advance, since the server omits the client’s own writes.

When applying the remaining transactions, the client records each winning Remove’s server sequence on its tombstone. A stale or duplicate Remove leaves the current entry unchanged. If a later operation fails, earlier deletions keep their approvals. The checkpoint, push buffer, and GC acknowledgement advance only after successful response processing.

On a successful page without a snapshot, the client pairs the acknowledged local transactions in buffer order with the server sequences missing from the new remote suffix. Each local Map Remove in a transaction receives that transaction's sequence if its key, Lamport time, and writer still identify the current tombstone. A later Put or Remove therefore keeps its own state across a retry.

Each Map tombstone in a subscription snapshot carries its winning Remove's exact server sequence D. The client checks `0 < D ≤ checkpoint.sseq` before installing the snapshot.

When the server advances the global GC boundary, it removes current Map tombstones with an accepted sequence D at or below that boundary. After successfully applying a final Pull page in the Subscribed state, the client uses the boundary in that response to do the same under the transaction gate. Intermediate pages retain tombstones because later history pages can contain older writes that lost to the deletion. Collection reduces the Map's tombstone count and byte totals and preserves its Lamport clock.

A List deletion permanently hides its target IDs. Each ID keeps the greatest accepted deletion sequence independently of the greatest deletion timestamp. The server and remote replicas record the sequence of the applied transaction. The originating client uses the same validated gaps in history as Map, including when a concurrent deletion has a greater timestamp. A subscription snapshot supplies its own deletion sequences and never assigns its checkpoint to discarded local edits.

Once the global boundary covers that sequence, every protected writer has applied the deletion and drained edits that could still reference the ID. Later local edits resolve positions against visible elements. The server can then unlink the tombstone, remove its ID from the index and reuse the arena index without changing the order of surviving elements or resetting the clock. Clients wait for the final Subscribed page because a later page can still contain an insertion after that ID. Pruning history alone does not allow collection.

Map and List [group deletion candidates by server sequence](operation-complexity.md#garbage-collection). Each replica drains only groups at or below the safe boundary and checks that the current node still carries the group's sequence before removing it. Snapshot restore rebuilds the groups from the decoded nodes.

Subscription expiry belongs to a future server backend. A GC boundary is not by itself permission to delete arbitrary CRDT metadata.
