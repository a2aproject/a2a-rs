# The server

A server is three pieces: your executor (the agent's logic), the handler that
orchestrates it, and a store that keeps the tasks. The [quickstart](../quickstart/agent/index.md)
walks through writing an executor; this page covers the other two and the
lifecycle they implement.

## The executor and the handler

The executor is the agent's logic: an
[`AgentExecutor`](https://docs.rs/a2a-server-lf/latest/a2a_server/executor/trait.AgentExecutor.html)
has two methods, `execute` and `cancel`, and both return a stream of events over
an
[`ExecutorContext`](https://docs.rs/a2a-server-lf/latest/a2a_server/executor/struct.ExecutorContext.html)
describing the message, the task and context ids, the stored task, and the
caller. The [quickstart](../quickstart/agent/executor.md) writes one.

[`DefaultRequestHandler`](https://docs.rs/a2a-server-lf/latest/a2a_server/handler/struct.DefaultRequestHandler.html)
runs the executor and applies what it emits to the store. Construct it once with
the executor and the task store and share it:

```rust title="examples/src/quickstart/server.rs"
--8<-- "examples/src/quickstart/server.rs:main"
```

Both routes take a clone of the same handler, so one task table serves every
binding you mount. Nothing in the executor knows which binding a request arrived
on.

## The task lifecycle

[`TaskState`](https://docs.rs/a2a-lf/latest/a2a/types/enum.TaskState.html) has
nine values. Four are terminal: the handler refuses to change a task once it
reaches one.

| State | Terminal | Meaning |
| --- | --- | --- |
| `Submitted` | no | The task exists and has not started. |
| `Working` | no | The executor is running. |
| `InputRequired` | no | The task is waiting for the client to send more. |
| `AuthRequired` | no | The task needs the caller to authenticate. |
| `Completed` | yes | The task finished and its output is final. |
| `Failed` | yes | The executor reported a failure. |
| `Canceled` | yes | A cancel request was honored. |
| `Rejected` | yes | The agent declined the task. |
| `Unspecified` | no | No state was set. |

`TaskState::is_terminal` is the check the server uses; it returns true for
`Completed`, `Failed`, `Canceled` and `Rejected`. For the protocol-level
description of how a task moves between these states, including what a client
sees at each step, see
[Life of a task](https://a2a-protocol.org/latest/topics/life-of-a-task/) on the
A2A site.

### How the handler drives a task

The table is the protocol's model. What the handler does with an executor's
events is narrower, and worth knowing before you write one:

- **The executor's first event decides whether there is a task.** A `Task`,
  status or artifact event creates it, from a `Submitted` task that holds the
  client's message, and saves the push config the request carried. A `Message`
  answers the request and nothing is saved. Until that first event the task is
  not found, and a stream that ends with no event is an invalid agent response.
- **The first terminal event ends the run.** When an emitted event is terminal,
  the handler stops reading the stream, so a later event from the same execution
  is discarded rather than applied.
- **A failure makes the task `Failed`.** An error from the executor's stream, a
  failed store write, or a stream that mixes a `Message` with task events all end
  the same way: the handler persists `Failed` with a sanitized message and
  publishes it to subscribers. Before the first event there is no task to fail,
  and only the caller sees the error. A streaming response is one `Message` or a
  `Task` and its updates, never both ([section 3.1.2 of the specification](https://a2aproject.github.io/A2A/latest/specification/)).
- **A terminal task takes no new message.** `SendMessage` for a task that has
  already reached a terminal state is refused with "has already reached a
  terminal state" instead of restarting it.
- **A follow-up can name the generation it expects.** A 1.1 caller may set
  `ifGenerationMatch` on a message that continues a task. If the task is at
  another generation, the message is refused with `TaskGenerationMismatchError`
  (JSON-RPC -32010, HTTP 409, gRPC `ABORTED`) before its turn runs, and before
  it could be refused as busy or ended. The check is part of the write that
  saves the message, so of two clients that send the same generation one wins,
  on one server or on several sharing a store. A message that creates a task,
  or comes from a 1.0 caller, is not checked.
- **A stream follows the task, not one turn.** `SendStreamingMessage` and
  `SubscribeToTask` share one channel per task, open while a turn runs or a
  stream listens. A 1.1 caller's stream closes only at a terminal state, so it
  carries the turns after `InputRequired`, each client message as a
  `TaskMessageUpdateEvent`, and a new task's stream opens with the task as
  saved, generation included. A `Message` answer ends the stream of the
  request it answers and no other 1.1 stream. A 1.0 caller's stream closes at
  an interrupted state, as the 1.0 specification says, or when its turn ends.
  A stream more than 32 events behind ends with an error.
- **A 1.1 caller can wait for a change, and resume a stream.** `GetTask` with
  `currentGeneration` holds the request until the task's generation passes it
  or the task ends, then returns the task. It waits 30 seconds at most by
  default (`with_long_poll_timeout`), and returns a second before a gRPC
  caller's deadline when that comes first. Only this server's writes end the
  wait early: with several servers on one store, another's write is seen at
  the timeout. `SubscribeToTask` with `lastSeenGeneration` goes on from that
  generation with no `Task` snapshot when the caller is at the task's
  generation, or when the task's channel still keeps every event since: it
  keeps the last 64 while a turn runs or a stream listens. Otherwise the
  stream opens with the task, as without the field. A stream that fell behind
  and ended can resume this way.

[`InMemoryTaskStore`](https://docs.rs/a2a-server-lf/latest/a2a_server/task_store/struct.InMemoryTaskStore.html)
keeps every task it is given for the life of the process.
`InMemoryTaskStore::with_terminal_task_limit` bounds how many finished ones it
retains; that is retention, not a limit on work in flight.

### Artifacts the client writes

An A2A 1.1 client may send artifacts of its own in
`SendMessageRequest::artifact_updates`. The handler takes them only from a 1.1
caller, and only when the card sets `capabilities.userArtifacts`
(`AgentCapabilities::with_user_artifacts(true)`). Otherwise it refuses the
request with `UnsupportedOperationError`, before the executor runs. Serving 1.1
needs the `unstable-1-1` feature and `DefaultRequestHandler::with_protocol_versions`.

- **They are saved with the request.** The message comes first, then the
  updates in list order, one generation each, in one write. A new task saves
  them with its first event, so a `Message` answer saves neither.
- **They are the client's.** An artifact the client creates has `role` `User`.
  The server sets each update's `taskId`, `contextId` and `generation`, whatever
  the client sent.
- **Artifacts alone continue a task.** A request with no message must name an
  existing task on every update. It runs the executor as a message does, with
  `ExecutorContext::message` unset.
- **The executor sees them** in `ExecutorContext::artifact_updates`, bound to
  the task.
- **They reach streams and webhooks** as the agent's artifacts do, on a new
  task and on a later turn.
- **The agent's artifacts stay the agent's.** An update to an artifact the
  agent wrote is refused with `InvalidParamsError`, and nothing of the request
  is saved, its push config included. A snapshot from the executor replaces the agent's artifacts, not the
  client's.

## The store

Every task the server keeps lives in a
[`TaskStore`](https://docs.rs/a2a-server-lf/latest/a2a_server/task_store/trait.TaskStore.html).
The trait is small, and a custom implementation must provide all of it:

```rust title="a2a-server/src/task_store/store.rs"
--8<-- "a2a-server/src/task_store/store.rs:task-store"
```

Three things in that signature are worth more than a skim:

- **Writes are compare-and-swap.** `get` returns the task with its
  `TaskVersion`, and `update` names the version it read. A store refuses a
  stale one with `task_store::conflict`, in the same atomic step as the write,
  and refuses a second `create` of an id the same way. The handler writes over
  the version it last saw, so two servers sharing a store cannot overwrite each
  other. On a conflict it reads the task again and applies its change once
  more, over the other server's. A message that continues a task is the
  exception: it was accepted for the task as read, so it fails with the
  conflict, or with the generation mismatch when it named a generation, before
  its turn runs. The version is the store's own, such as a row version, not the
  task's `generation`.
- **`begin_cancel` closes a race.** Checking that a task is not terminal and
  then writing the transition is a check-then-act race between two concurrent
  cancels. The method must perform both under one lock or one transaction, and
  move the version; `InMemoryTaskStore` holds its write lock across both.
  `DefaultRequestHandler` no longer calls it, and cancels with `update`.
- **`get` returns `Option`, not an error, for a missing task.** Absence is a
  normal answer; an error means the store itself failed.

`task_store::contract::check` runs these rules, a race between two writers
among them, against a store; call it from a test of your own.

### Migrating a store from 0.6

The trait changed so that a store without compare-and-swap no longer compiles:

- `create` and `update` take `&Task`, and `update` also takes the `expected`
  version. Return `conflict(task_id)` for a stale version or an existing id.
- `get` returns `StoredTask::new(task, version)`.
- `TaskVersion` is opaque: build one with `TaskVersion::new(u64)` and read it
  with `get()`.
- `begin_cancel` keeps its signature, and must now move the version.

`list` also takes a `TaskOrder`, the order to list in; see
[Task listing and pagination](#task-listing-and-pagination).

[`InMemoryTaskStore`](https://docs.rs/a2a-server-lf/latest/a2a_server/task_store/struct.InMemoryTaskStore.html)
is the one to start with: it is correct, and it loses every task when the process
ends. Reach for a custom store when tasks must outlive a restart, or when more
than one instance must see the same tasks.

## Task listing and pagination

Task listing is the part of the trait easiest to get subtly wrong. The server
bounds every page before it reaches the store:

```rust title="a2a-server/src/pagination.rs"
--8<-- "a2a-server/src/pagination.rs:page-size"
```

A store that ignores `req.page_size` does not merely return a large page: it
**loses tasks**. The handler clamps the request to
[`MAX_PAGE_SIZE`](https://docs.rs/a2a-server-lf/latest/a2a_server/pagination/constant.MAX_PAGE_SIZE.html)
and truncates whatever comes back to that bound, because it cannot synthesise a
continuation token for a paging scheme it does not own. Honor `page_size`, and
set `next_page_token` whenever more tasks remain.

The handler also names the order, newest first either way:
`StatusTimestampDesc` for a 1.0 caller, as A2A 1.0.1 requires, and
`CreatedAtDesc` for a 1.1 caller, as A2A 1.1 recommends. `created_at` never
changes, so a task keeps its place while a client pages; a task saved without
one sorts last. Page with a cursor on the sort key and the task id, not an
offset, and refuse a token issued for the other order with `INVALID_PARAMS`.

## API reference

| Type | Crate | Reference |
| --- | --- | --- |
| `AgentExecutor`, `ExecutorContext` | `a2a-server-lf` | [`a2a_server::executor`](https://docs.rs/a2a-server-lf/latest/a2a_server/executor/index.html) |
| `DefaultRequestHandler` | `a2a-server-lf` | [`a2a_server::handler`](https://docs.rs/a2a-server-lf/latest/a2a_server/handler/index.html) |
| `TaskStore`, `InMemoryTaskStore` | `a2a-server-lf` | [`a2a_server::task_store`](https://docs.rs/a2a-server-lf/latest/a2a_server/task_store/index.html) |
| `TaskState` | `a2a-lf` | [`a2a::types`](https://docs.rs/a2a-lf/latest/a2a/types/index.html) |

## What this page leaves out

A worked custom store (a SQLite or Postgres `TaskStore`, including a `list`
that honors `page_size`) is not here; [#530](https://github.com/a2aproject/a2a-rs/issues/530)
stays open for it. The executor's own walkthrough, including the events it
returns, is in the [quickstart](../quickstart/agent/executor.md).
