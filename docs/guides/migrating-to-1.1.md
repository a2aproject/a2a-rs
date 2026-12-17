# Migrating to 1.1

This page is for a deployment that runs on the crates released for A2A 1.0
(`a2a-lf` 0.4, `a2a-server-lf` 0.6, `a2a-client-lf` 0.3) and moves to the
release that adds A2A 1.1. It lists what stops compiling and how to port it,
what behaves differently without a compile error, and what a 1.0 peer sees on
either side of the upgrade. The [server guide](server.md) and the
[client guide](client.md) describe the features of 1.1 themselves; this page
does not repeat them.

Two things are independent, so the upgrade can go in two steps:

- **The Rust API changes are not behind a feature.** The task store, the call
  context, the non-exhaustive types, push delivery and the executor change
  whether or not you serve 1.1. Take the new crates, fix what no longer
  compiles, and the server still answers A2A 1.0.
- **Serving and speaking A2A 1.1 is behind `unstable-1-1`**, unstable until
  1.1 is declared. Turn it on later, when the code compiles and the tests
  pass. Without it a server answers 1.0 alone and a client speaks 1.0 alone.

The examples crate behind this page has one feature for both sides:

```toml title="examples/Cargo.toml"
--8<-- "examples/Cargo.toml:features"
```

Every code sample below is compiled, and has its tests beside it, in
`examples/src/migration` of the repository.

## What to expect

| If your deployment has | You will see | Read |
| --- | --- | --- |
| A custom `TaskStore` | Four of its five methods fail to compile, and the fifth fails the contract suite | [The task store](#the-task-store) |
| A `RequestHandler` of your own, or direct calls to a handler | `&ServiceParams` is now `&CallContext` | [The call context](#the-call-context) |
| Struct expressions or exhaustive matches on `a2a` types | `E0639`, `E0063`, `E0004` | [Non-exhaustive types](#non-exhaustive-types) |
| `HttpPushSenderConfig { fail_on_error, .. }` | `E0560`, and a webhook that no longer fails a call | [Push notifications](#push-notifications) |
| An executor that wraps another | Nothing, until the wrapped `admit` is ignored | [The executor](#the-executor) |
| Several servers on one store | Nothing, until a request lands on the wrong one | [Running several replicas](#running-several-replicas) |
| 1.0 clients | Stricter version negotiation, another list order, other errors | [What a 1.0 client sees](#what-a-10-client-sees-from-a-11-server) |

## The task store

### What changed

Writes to the store are now compare-and-swap, so that two servers sharing a
store cannot overwrite each other. The whole trait, as it is now:

```rust title="a2a-server/src/task_store/store.rs"
--8<-- "a2a-server/src/task_store/store.rs:task-store"
```

| | 1.0 | 1.1 |
| --- | --- | --- |
| Version | `type TaskVersion = u64` | `struct TaskVersion(u64)`: `TaskVersion::new(n)`, `.get()` |
| `create` | `create(&self, task: Task)` | `create(&self, task: &Task)`; an id that exists is `conflict(&task.id)` |
| `update` | `update(&self, task: Task)` | `update(&self, task: &Task, expected: TaskVersion)` |
| `get` | `Result<Option<Task>, _>` | `Result<Option<StoredTask>, _>`, built with `StoredTask::new(task, version)` |
| `list` | `list(&self, req)` | `list(&self, req, order: TaskOrder)` |
| `begin_cancel` | Checks and cancels | The same signature; it must also move the version |

`conflict` and `is_conflict` are in `a2a_server::task_store`. A conflict is an
`INTERNAL_ERROR` whose `ErrorInfo` has the reason `TASK_VERSION_CONFLICT`.
`TaskVersion` is `Copy`, `Eq` and `Hash`, and `TaskOrder` is `Copy` and `Eq`.

A 1.0 store compiled against the new trait stops at these errors, listed here
by cause and not in the order the compiler prints them: `E0195` on `create` (the
signature takes `&Task`, so its lifetimes no longer match), `E0050` on `update`
and `list` (a parameter fewer than the trait), `E0053` on `get` (the return
type), `E0308` where a plain number stands for a `TaskVersion`, and `E0639`
where a `ListTasksResponse` is built with a struct expression. `begin_cancel`
compiles as it was, and what it must now do is only found by the contract suite.

`update` has rules the 1.0 trait did not state. It compares and writes in one
atomic step:

- the stored version is not `expected`: `conflict`;
- there is no such task: `TASK_NOT_FOUND`;
- the stored task is terminal and the new one has another state:
  `INVALID_REQUEST`. A terminal state never changes; the same terminal state
  again is accepted;
- on success the version moves to a different value. The handler treats it as
  opaque, and it is not the task's `generation`: a row version or a counter
  will do.

A 1.0 store that wrote `update` as "find the row, overwrite it" breaks the
first rule, and one that did not look at the state breaks the third.

### Porting a store

The store below is the port of a 1.0 store that keeps a table with one row per
task: the task is a JSON column, with the columns a SQL store would index
beside it. The map behind a mutex stands for the database, and the lock for
a transaction; a real store has the same shape.

The methods of `TaskStore` sit in one `#[async_trait] impl TaskStore for
TableStore`, in the order the samples show them. The helpers they use (`sort_by`,
`Place`, `to_token`, `from_token`) are free items beside it, and `Row` and the
handle come first. The handle is `Clone`, which the contract does not need: it
lets two handlers share one table, as [replicas](#running-several-replicas) do.

Keep the task whole in one column. The handler now stamps `generation`,
`timeline`, `created_at` and `updated_at` on every task it writes, a server
that answers 1.0 alone included, and strips them on the way out for a 1.0
caller. A store that rebuilds the task from columns loses them, and the
[contract suite](#checking-the-store) does not notice. The version is one more
column, and `created_at` another, since listing in 1.1 is by creation time. A
live table gets both: a row can take any version to start from, such as 1, and
the rows that exist have no `created_at`. A store that keeps artifacts or
history in tables of its own must keep the new fields the same way: what `get`
returns is what `update` was given.

```rust title="examples/src/migration/store.rs"
--8<-- "examples/src/migration/store.rs:imports"

--8<-- "examples/src/migration/store.rs:row"
```

`create` and `update` are the compare-and-swap. Whatever the store, the check
and the write must not be separable:

```rust title="examples/src/migration/store.rs"
--8<-- "examples/src/migration/store.rs:create"

--8<-- "examples/src/migration/store.rs:update"
```

`get` returns the version beside the task, and `begin_cancel` moves it. The
handler no longer calls `begin_cancel`, since it cancels with `update` like
every other write, but the trait still requires it, with no default, and the
contract suite checks it:

```rust title="examples/src/migration/store.rs"
--8<-- "examples/src/migration/store.rs:get"

--8<-- "examples/src/migration/store.rs:begin-cancel"
```

### Listing

`list` is where a port goes wrong, because the contract suite does not look at
it. The handler asks for one of two orders, newest first either way:
`StatusTimestampDesc` for a 1.0 caller (A2A 1.0.1) and `CreatedAtDesc` for a 1.1
caller. Write both, even if you serve 1.0 alone for now. Without
`unstable-1-1` the handler only passes `StatusTimestampDesc`, and turning 1.1
on later should not need a change to the store. `TaskOrder` is non-exhaustive,
so a store says what it does with an order it does not know.

- **Page with a cursor, not an offset.** A token names the last task of the page
  by its sort key, so a task written between two pages cannot shift the next
  one. A store that paged by counting rows has tokens that will not parse as
  cursors: refuse a token you did not issue, and one issued for the other
  order, with `INVALID_PARAMS`.
- **Place a task without the timestamp last.** A task with no `created_at`
  sorts after every task that has one, and ties break by task id, ascending.
- **Honor `page_size`.** `resolve_page_size` in `a2a_server::pagination` applies
  the default (50) and the maximum (100). The handler truncates what a store
  returns beyond it, and the tasks it cuts are lost: see
  [Task listing and pagination](server.md#task-listing-and-pagination).
- **The handler applies the view.** It trims `history_length`, `include_artifacts`
  and `view` itself; the store returns whole tasks.
- **Build the response with its constructor.** `ListTasksResponse` is
  [non-exhaustive](#non-exhaustive-types):
  `ListTasksResponse::new(tasks, next_page_token, page_size, total_size)`, where
  an empty token marks the last page.

```rust title="examples/src/migration/store.rs"
--8<-- "examples/src/migration/store.rs:order"

--8<-- "examples/src/migration/store.rs:list"
```

The cursor type of the in-memory store is private to the crate, so a store
writes its own, as above.

### Checking the store

`a2a_server::task_store::contract::check` runs the rules of `TaskStore`
against your implementation. It is part of `a2a-server-lf`, with no feature to
turn on; the test needs `tokio` with the `macros` and `rt-multi-thread`
features among your dev-dependencies. It takes a function that makes a store,
calls it once per check, and gives each check task ids of its own, so a store
over a shared database works. Run it from a test of your crate with
`cargo test`:

```rust title="examples/src/migration/store.rs"
--8<-- "examples/src/migration/store.rs:contract"
```

Use the multi-thread runtime, as above: the last check races two writers on a
task, for 200 rounds, and only parallel threads can interleave them.

A failure is a panic inside the suite, and not every one says which rule broke:
an assertion that expects an error and gets success reads only `called
Result::unwrap_err() on an Ok value`, with the line in `contract.rs`. Run the
test with `RUST_BACKTRACE=1`: the frame above `check` is the function of the
check that failed, and its name is the rule. The checks, in order, with their
function names:

- `a_created_task_reads_back`: a created task reads back as it was, and an
  absent id reads as `None`;
- `a_second_create_conflicts`: a second `create` of an id is a conflict;
- `an_update_names_the_version_it_read`: an update moves the version, and one
  that names an older version is a conflict that changes nothing;
- `an_update_of_a_missing_task_is_not_found`: `TASK_NOT_FOUND`;
- `a_terminal_state_never_changes`: a terminal state does not change, and the
  same one again is accepted;
- `a_cancel_moves_the_version`: `begin_cancel` moves the version, so an update
  from before it conflicts; it refuses a terminal task with
  `TASK_NOT_CANCELABLE` and an unknown one with `TASK_NOT_FOUND`;
- `two_writers_have_one_winner`: two writers that update from the same read
  have one winner.

A 1.0 store ported by changing the signatures, with `conflict` for an id that
exists, fails the third check at the stale update, which it accepts, and then
the fifth, where it changes a terminal state.

What it does not check, so write the tests yourself. They sit in the same test
module, with `use super::*;`, and share these helpers: a timestamp from
seconds, a task with the two timestamps listing sorts by (creation first,
then status), and a function that pages through a listing and returns the ids
of each page:

```rust title="examples/src/migration/store.rs"
--8<-- "examples/src/migration/store.rs:helpers"
```

The two tests:

- **`list`.** Nothing about order, cursors, filters or `page_size`. This test
  makes tasks with equal and missing timestamps, pages through both orders,
  and tries a token of the other order:

  ```rust title="examples/src/migration/store.rs"
  --8<-- "examples/src/migration/store.rs:list-test"
  ```

- **The fields 1.1 added.** The suite's tasks have none of `generation`,
  `timeline`, `created_at`, `updated_at`, or an artifact's `role` and
  generations, so a store that drops them passes. Store a task that has all of
  them and read it back:

  ```rust title="examples/src/migration/store.rs"
  --8<-- "examples/src/migration/store.rs:round-trip"
  ```

### Tasks stored by 1.0

A task a 1.0 server saved has no `generation`, `timeline` or `created_at`, and
loads without them. The first change the handler makes to it gives it a
generation, counting from 1, and a timeline. `created_at` is the exception:
nothing fills it in for a task that has none, so a 1.1 caller who lists by
creation time finds these tasks last, in id order. If you want them in place,
set `created_at` on those rows yourself.

```rust title="examples/src/migration/store.rs"
--8<-- "examples/src/migration/store.rs:saved-by-1-0"
```

## The call context

Every method of `RequestHandler` takes `ctx: &CallContext` where it took
`params: &ServiceParams`. What the old argument held is `ctx.service_params`.
`CallContext` itself is not new, but it has two fields more:

| Field | Holds |
| --- | --- |
| `method` | The name of the method being called. |
| `version` | New. The `A2AVersion` the caller negotiated: the call is served with that version's semantics. |
| `service_params` | The headers or gRPC metadata, as before. |
| `tenant`, `user` | Empty as a transport builds the context; an interceptor or your own code may fill them. |
| `deadline` | New. When the caller stops waiting, if it said so (gRPC sets it from `grpc-timeout`). |

It is [non-exhaustive](#non-exhaustive-types): build one with
`CallContext::new(method, params)`, which is a 1.0 call, then `.with_version(..)`
and `.with_deadline(..)`, or with `CallContext::default()`, and assign `tenant`
and `user` directly. `RequestAuthorizer` and `ExtendedAgentCardResolver` still
take `&ServiceParams`. The hooks of a `CallInterceptor` already took the
context, and are unchanged.

A handler of your own that wraps another is ported method by method:

```rust title="examples/src/migration/handler.rs"
--8<-- "examples/src/migration/handler.rs:method"
```

Four methods of the trait are new, and have defaults, so a wrapper compiles
without them and **silently serves less**:

- `supported_versions` is the list of versions the handler serves, `[1.0]` by
  default. Transports refuse any other version before calling the handler. A
  wrapper that does not forward it makes the handler it wraps look like a 1.0
  server, whatever the inner handler was told to serve.
- `send_live` opens a `SendLiveMessage` exchange on gRPC and SLIM RPC, which
  carry the whole exchange on one stream. The default is `METHOD_NOT_FOUND`. A
  wrapper that does not forward it hides the exchange of the handler inside
  from those two transports.
- `open_live` and `live_input` serve `SendLiveMessage` on JSON-RPC and REST,
  where each request of the exchange is a call of its own: `open_live` for the
  call that opens the downlink, `live_input` for a call that carries input.
  Their defaults are `METHOD_NOT_FOUND` too, so a wrapper that forwards only
  `send_live` serves live messaging on gRPC and answers `METHOD_NOT_FOUND` to it
  on JSON-RPC and REST.

```rust title="examples/src/migration/handler.rs"
--8<-- "examples/src/migration/handler.rs:forward"
```

### The version header

Version negotiation moved from a check of the header to a function that picks
a version. `middleware::check_a2a_version(params)` is gone, and a transport
calls `negotiate_version(params, supported)`. A test that calls a handler
directly does the same:

```rust title="examples/src/migration/handler.rs"
--8<-- "examples/src/migration/handler.rs:context"
```

It is stricter than the check it replaces. A 1.0 server took any `1.x` as 1.0,
so `A2A-Version: 1.1` and `1.7` were both served as 1.0. The versions are exact
now: `1`, `1.0` and `1.0.1` are 1.0, and `1.1` is 1.1 once the handler serves
it. Anything else, including a header that is absent (read as `0.3`), is
`VERSION_NOT_SUPPORTED`, which is `-32009` and HTTP 400. The name of the header
is matched without regard to case. So a server that has not turned on 1.1 now
refuses a client that asks for it, where the 1.0 server answered it as 1.0.

Without `unstable-1-1`, `DefaultRequestHandler` serves 1.0 alone. With it,
`with_protocol_versions` chooses:

```rust title="examples/src/migration/versions.rs"
--8<-- "examples/src/migration/versions.rs:server"
```

## Non-exhaustive types

Every public struct and enum of the `a2a` crate is `#[non_exhaustive]`, bar
`JsonRpcId`, so a later release can add a field or a variant without breaking
you again. So are `A2AVersion`, and in `a2a-server` `CallContext`,
`ExecutorContext`, `StoredTask`, `TaskOrder`, `Admission`, `Delivery` and
`Input`. Nothing on the wire changes. What stops compiling:

| You wrote | The compiler says | Write instead |
| --- | --- | --- |
| `Task { id, context_id, status, .. }` as an expression | `E0639`, cannot create a non-exhaustive struct using a struct expression | `Task::new(id, context_id, status)`, then `with_*` for the optional fields |
| `let Task { id, status, context_id, artifacts, history, metadata } = task;` | `E0638`, `..` required, and `E0027`, fields not mentioned | Add `..` to the pattern |
| A `match` on `TaskState`, `StreamResponse` or another enum that names every variant | `E0004`, non-exhaustive patterns | Add a `_` arm |
| `request.message.text()` on a `SendMessageRequest` | `E0599`, no method on `Option<Message>` | `request.message` is an `Option<Message>`: a request can now carry artifact updates alone |

Most types have a `new` that takes the required fields and a `with_*` for each
optional one, and a type with no required field implements `Default`. Fields
stay public: you read them, and assign them to change a value you hold.

```rust title="examples/src/migration/types.rs"
--8<-- "examples/src/migration/types.rs:build"
```

A pattern that names fields needs `..`, and a `match` needs the arm for what a
later release adds. `StreamResponse` has two variants more than it had in 1.0,
`MessageUpdate` and `Error`, which a match that listed the four of 1.0 does not
cover. A 1.0 client never receives them, and a 1.1 client does:

```rust title="examples/src/migration/types.rs"
--8<-- "examples/src/migration/types.rs:read"

--8<-- "examples/src/migration/types.rs:match"
```

The prost types of `a2a-pb` come from the 1.1 proto, so they gained fields
(`Task` has `generation`, `timeline`, `created_at` and `updated_at`), and a
struct expression of one that does not end in `..Default::default()` fails with
`E0063`, missing fields.

## Push notifications

`HttpPushSenderConfig::fail_on_error` is gone, with the behaviour it switched.
An expression that sets it fails with `E0560`; the fields now are `timeout`,
`validate_urls`, `max_consecutive_failures`, `queue_capacity` and
`max_concurrent_deliveries`. The struct is not non-exhaustive, so end the
expression in `..Default::default()`:

```rust title="examples/src/migration/push.rs"
--8<-- "examples/src/migration/push.rs:sender"
```

In 1.0 the handler delivered a push inside the write that caused it, so a push
that failed could fail the call and the task:

| A push that could not be delivered | 1.0 | 1.1 |
| --- | --- | --- |
| The endpoint refuses the connection, `fail_on_error` unset | The call succeeds, the failure is logged | The call succeeds |
| The same, with `fail_on_error: true` | `INTERNAL_ERROR`, and the task is `Failed` | The call succeeds, the task is unaffected |
| The URL is one `validate_urls` blocks, such as a loopback address | `INVALID_PARAMS`, "push URL targets blocked host", and the task is `Failed`, whatever `fail_on_error` said | The call succeeds, the task is unaffected |

A push that fails is now logged at `WARN` ("push delivery failed") and counted;
no setting makes it fail a call. This test sends a message that asks for pushes
to a loopback address, with the guard on and off:

```rust title="examples/src/migration/push.rs"
--8<-- "examples/src/migration/push.rs:test"
```

Delivery is off the write path:

- **After a write, in order.** The handler persists, publishes to subscribers,
  and then queues the push. Each (task, config) pair has its own lane, so one
  webhook's pushes arrive in order, and webhooks are delivered concurrently.
- **Bounded.** A lane holds `queue_capacity` events (64); when it is full the
  writer waits. At most `max_concurrent_deliveries` (64) are in flight.
- **Sent again if the endpoint was not reached.** A push that failed to connect
  is tried up to three times, 200 ms and then 400 ms apart, unless the attempt
  timed out or met a redirect. Any HTTP reply ends it: a non-2xx status is a
  failed delivery, and is not sent again. So a webhook can receive a push twice.
- **Stopped after repeated failures.** After `max_consecutive_failures` failed
  deliveries in a row (5; 0 never stops) the handler stops pushing to that
  config, until it is set again or the task ends. Where you used `fail_on_error`
  to find out that a webhook was down, the warnings in the log are the signal now.
- **Shaped for the config.** A webhook gets the payloads of the
  `protocol_version` its config names, which defaults to the version of the call
  that created it. A webhook never receives a `StreamError`.

On graceful shutdown, wait for the queues to empty. Without it, queued
deliveries go on in the background for as long as the runtime runs:

```rust title="examples/src/migration/push.rs"
--8<-- "examples/src/migration/push.rs:drain"
```

`HttpPushSender::send_push`, which you can still call yourself, returns the
error of a failed attempt; in 1.0 it did so only with `fail_on_error`.

## The executor

`execute` and `cancel` are unchanged, and an executor of 1.0 compiles as it is,
bar a test that builds an `ExecutorContext` with a struct expression. The
context is non-exhaustive, with fields added for 1.1: use
`ExecutorContext::new(task_id, context_id)` and assign what the test needs.

`admit` is new, with a default. It is where the agent decides about input that
arrives while a turn runs, and the default gives the answers the handler gave
without it:

- a message to a task whose turn is running is declined with `INVALID_REQUEST`,
  "task execution is already in progress", the error a 1.0 server returned;
- an update to an artifact the agent wrote is declined with `INVALID_PARAMS`;
- anything else is accepted for the next turn.

A 1.0 caller's message to a running task is declined that way without asking
`admit`. See [Input the executor decides on](server.md#input-the-executor-decides-on)
for what an override can do.

**A wrapper must forward `admit`.** The default is on the trait, so an
executor that wraps another and forwards `execute` and `cancel` compiles, and
then declines every input to a running task, hiding the override of the
executor inside:

```rust title="examples/src/migration/executor.rs"
--8<-- "examples/src/migration/executor.rs:forward"
```

To take a message while a turn runs, override it. `admit` is quick, does no I/O
and decides the same way if asked again; `default_admission` is there to decide
the inputs you leave alone:

```rust title="examples/src/migration/executor.rs"
--8<-- "examples/src/migration/executor.rs:admit"
```

One behaviour of the handler changed with the executor in mind. In 1.0 the
handler saved a `Submitted` task before it ran the executor. In 1.1 the
executor's first event decides: a task, status or artifact event creates the
task, a `Message` answers and stores nothing, and a stream that ends with no
event is an invalid agent response. Until the first event, `GetTask`,
`CancelTask` and `SubscribeToTask` find no task. See
[How the handler drives a task](server.md#how-the-handler-drives-a-task).

## What a 1.0 client sees from a 1.1 server

A server built on the new crates answers 1.0 callers as a 1.0 server did, so a
1.0 client does not have to change. What it sees depends on whether the server
serves 1.1.

**A server that does not serve 1.1**, the default and any build without
`unstable-1-1`, serves 1.0 and nothing else. Compared with the 0.6 server:

- a client that sends `A2A-Version: 1.1`, or any `1.x` other than `1.0`, gets
  `VERSION_NOT_SUPPORTED` (`-32009`, HTTP 400), where 0.6 served it as 1.0;
- `ListTasks` is ordered by status timestamp, newest first, as A2A 1.0.1 says;
  0.6 sorted by task id. A page token from 0.6 is an offset and is refused
  with `INVALID_PARAMS`: a client in the middle of a listing starts it again;
- a streaming response whose first event from the executor is a status or
  artifact update begins with the `Task`;
- REST error bodies are `application/a2a+json`; 0.6 sent them as
  `application/json`, and the successful ones as `application/a2a+json`.

**A server that serves 1.0 and 1.1**, as the server example above does, takes
the `A2A-Version` the caller sent as the version of the call, and answers a 1.0
call with what a 1.0 server sends. It removes, for a 1.0 caller:

- from a `Task`: `generation`, `timeline`, `createdAt`, `updatedAt`;
- from an `Artifact`: `role`, `startGeneration`, `endGeneration`, `updatedAt`;
- from a status update: `generation` and `timestamp`; from an artifact update:
  `generation`;
- from a push config: `protocolVersion`;
- the events a 1.0 stream has no kind for: `TaskMessageUpdateEvent` and
  `StreamError`, in streams and in webhooks.

Python `a2a-sdk` clients from 1.0.0 to 1.2.3 reject JSON fields they do not
know, which is why the removal matters. The repository's
`a2a-server/tests/compat_1_0.rs` checks it against the 1.0.1 proto; this test
reads a task back the way a 1.0 caller does:

```rust title="examples/src/migration/versions.rs"
--8<-- "examples/src/migration/versions.rs:test"
```

A 1.0 caller cannot send the request fields of 1.1, and one that does anyway is
ignored: `view` and `taskView`, `ifGenerationMatch`, `currentGeneration`
(`GetTask` returns at once, with no long-poll) and `lastSeenGeneration`
(`SubscribeToTask` opens with the task). Two requests have no 1.0 form and are
refused: `artifactUpdates` is `UNSUPPORTED_OPERATION`, or `INVALID_PARAMS`
"message: is required" when the request has no message, and `SendLiveMessage`
is `VERSION_NOT_SUPPORTED`. `TASK_GENERATION_MISMATCH` (`-32010`, HTTP 409, gRPC
`ABORTED`) is new and never reaches a 1.0 caller: `ifGenerationMatch`, which it
cannot send, is what raises it.

Two more behaviours follow the version. A 1.0 caller's stream closes at an
interrupted state (`INPUT_REQUIRED`, `AUTH_REQUIRED`), or when its turn ends, as
the 1.0 specification says; a 1.1 stream stays open for the next turn and
closes at a terminal state. And `ListTasks` is ordered by `created_at` for a 1.1
caller, and by status timestamp for a 1.0 one.

## What a 1.0 server sees from a 1.1 client

Without `unstable-1-1` a client built on the new crates speaks 1.0 to every
interface and sends `A2A-Version: 1.0`, as `a2a-client-lf` 0.3 did. With it, the
factory chooses a version for each interface it connects to: the newest it
knows that is not newer than the `protocolVersion` the interface declares on
the card. `1.2` becomes `1.1`, and a declaration that does not parse is `1.0`.
The client sends the chosen version as `A2A-Version` on every call, over each
binding. So a 1.0 server, whose card declares 1.0, receives 1.0 calls.

`minimum_version` and `maximum_version` on the factory builder bound the choice.
A minimum refuses an agent that would make the client fall back to 1.0, and a
maximum pins a client to a version, for an agent whose card declares an
interface it does not serve:

```rust title="examples/src/migration/versions.rs"
--8<-- "examples/src/migration/versions.rs:client"
```

A call that goes out as 1.0, because the interface is 1.0 or the client was
pinned, leaves off what a 1.0 server would reject or ignore: `view`,
`currentGeneration`, `lastSeenGeneration`, `taskView` and the `protocolVersion`
of a push config. It refuses `ifGenerationMatch`, `artifactUpdates` and
`SendLiveMessage` with `UNSUPPORTED_OPERATION` before sending anything, since
dropping the first would turn a guarded write into an unguarded one, and the
other two have no 1.0 form. What the client reads back from a 1.0 server is a
task with no generation, which the helpers of the [client guide](client.md)
read as "no generation": they do not long-poll or resume.

An `a2a-server-lf` 0.6 accepts any `1.x` in `A2A-Version` and ignores request
fields it does not know, so a client forced to 1.1 with `with_version` against
one would be served as 1.0, and a guard such as `ifGenerationMatch` would be
dropped without a word. That is why the factory picks 1.1 only for an interface
whose card says so. A server of another SDK that follows section 3.6.2 of the
specification refuses a version it does not serve with `VERSION_NOT_SUPPORTED`,
and the client returns that error to the caller.

`a2acli` goes through the same factory; its flags for 1.1 are in the
[reference](../reference/a2acli.md#a2a-11).

## Running several replicas

A deployment of several servers behind one load balancer, over one task store,
works with one rule: **route every request that names a task to the same
replica**, by the task's id. That is how the handler is meant to be run until it
has the optional durable event log of
[issue #666](https://github.com/a2aproject/a2a-rs/issues/666), which is not
part of it yet. The store is shared, and so is anything else you put in shared
storage. What the replicas do not share is what lives in each process.

The id is minted by the replica that receives the first message, and says
nothing of that replica, so the router learns the pair from the first
response, or from a table the replicas share. Each replica is built over a
handle to the same store:

```rust title="examples/src/migration/replicas.rs"
--8<-- "examples/src/migration/replicas.rs:handler"
```

### What stays correct without it

The store's compare-and-swap does the work, so these hold on any replica, and a
request that lands on the wrong one does not corrupt a task:

- **No write is lost.** Every write the handler makes names the version it
  read. When two replicas write one task at once, one write conflicts; the
  handler reads the task again and applies its change over the winner's, once.
  A second conflict fails the call with `INTERNAL_ERROR` and the reason
  `TASK_VERSION_CONFLICT`.
- **One answer wins.** Two clients that answer the same `INPUT_REQUIRED`
  question on two replicas: the message saved first is taken, and the other
  fails with the conflict, or with `TASK_GENERATION_MISMATCH` if it named a
  generation, before its turn runs. The handler's own test of this runs two
  handlers on one store for 200 rounds.
- **A terminal state is final.** The store refuses to change it, so a turn that
  finishes after its task was canceled elsewhere cannot overwrite the cancel.
- **Reads come from the store.** `GetTask` without `currentGeneration`, and
  `ListTasks`, are right on any replica, as of the last committed write.

### What degrades

Each of these is checked by a test in `examples/src/migration/replicas.rs`, with
two handlers on one store. The common cause is that the running turn, the
channel that carries its events and the waiters on its task are in the memory
of the replica that runs it:

- **A long-poll on another replica returns at its timeout.** `GetTask` with
  `currentGeneration` on a replica that is not running the task is not woken by
  the other's write. It returns when `with_long_poll_timeout` runs out (30
  seconds by default), with the task read from the store then, so it is
  current. Lower the timeout to bound the delay.
- **A subscriber on another replica hears nothing more.** `SubscribeToTask` on
  a replica that does not run the task opens with the task as stored, and the
  stream then stays open and silent: the events of the turn are on the other
  replica. A client that resubscribes with `lastSeenGeneration` is sent the
  task as stored if it has moved on since, which is how it catches up.
- **Live input cannot reach a turn that runs elsewhere.** The replica that gets
  a message has no turn of the task, so it asks `admit` with `turn_running`
  false, and the answer is the one for an idle task. `Delivery::Live` has
  nothing to deliver to and starts a turn, as `NextTurn` does. The task then has
  two turns running on two replicas, each writing through the compare-and-swap.
  Nothing is lost, but they interleave. The replica that runs the turn would
  have declined the message as in progress, or delivered it live.
- **A cancel is stored but does not reach the turn.** `CancelTask` on another
  replica moves the stored task to `CANCELED` and runs `AgentExecutor::cancel`
  there. The turn on the other replica is not told to stop: `ctx.cancel` does not
  fire. It runs on, and its next write is refused because the task is terminal.
- **Push state is per process.** `InMemoryPushConfigStore` keeps the configs of
  one replica; give the replicas a `PushConfigStore` of your own over shared
  storage. A replica sends the pushes of the writes it makes, and counts failed
  deliveries for `max_consecutive_failures` by itself.

An executor that keeps what it knows of a task in process memory loses it when a
message lands elsewhere: keep it in the task, or in storage the replicas share.
Issue #666 is for the log that would let a replica learn of another's writes, and
so wake long-polls and subscribers across replicas.

## Also changed

- **Gone from the API:** `middleware::check_a2a_version` (see
  [the version header](#the-version-header)) and
  `HttpPushSenderConfig::fail_on_error`.
- **`DefaultRequestHandler` is `Clone`.** A clone shares the executor, the
  stores and the running turns: it is one server, not a second replica.
- **The SLIM RPC server negotiates `A2A-Version`.** It checked no version before,
  so a caller that sent none now gets `VERSION_NOT_SUPPORTED`, as on the other
  bindings. `a2a-client-lf` always sent one.
- **An undeclared extended card.** `GetExtendedAgentCard` on an agent that
  configured none and did not declare one is `UNSUPPORTED_OPERATION`; it was
  `EXTENDED_CARD_NOT_CONFIGURED`.
