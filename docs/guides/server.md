# The server

A server is three pieces: your executor (the agent's logic), the handler that
orchestrates it, and a store that keeps the tasks. The [quickstart](../quickstart/agent/index.md)
walks through writing an executor; this page covers the other two and the
lifecycle they implement.

## The executor and the handler

The executor is the agent's logic: an
[`AgentExecutor`](https://docs.rs/a2a-server-lf/latest/a2a_server/executor/trait.AgentExecutor.html)
has two methods, `execute` and `cancel`, that return a stream of events over
an
[`ExecutorContext`](https://docs.rs/a2a-server-lf/latest/a2a_server/executor/struct.ExecutorContext.html)
describing the message, the task and context ids, the stored task, and the
caller. A third, `admit`, is optional: it decides which input to take
while a turn runs ([below](#input-the-executor-decides-on)). The
[quickstart](../quickstart/agent/executor.md) writes one.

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
  saved, generation included. A `Message` answer ends the streams of the
  requests whose input its run took, a blocking call's as well as a stream's,
  and no other 1.1 stream. A 1.0 caller's stream closes at an interrupted
  state, as the 1.0 specification says, or when the run that took its request
  ends. A stream more than 32 events behind ends with an error.
- **A 1.1 caller can wait for a change, and resume a stream.** `GetTask` with
  `currentGeneration` holds the request until the task's generation passes it
  or the task ends, then returns the task. It waits 30 seconds at most by
  default (`with_long_poll_timeout`), and returns a second before a gRPC
  caller's deadline when that comes first, or half the time left if that is
  less. Only this server's writes end the
  wait early: with several servers on one store, another's write is seen at
  the timeout. `SubscribeToTask` with `lastSeenGeneration` goes on from that
  generation with no `Task` snapshot when the caller is at the task's
  generation, or when the task's channel still keeps every event since: it
  keeps the last 64, and a megabyte of them as JSON at most, while a turn runs
  or a stream listens, a whole `Task` replacing the events before it.
  Otherwise the
  stream opens with the task, as without the field. A stream that fell behind
  and ended can resume this way.

[`InMemoryTaskStore`](https://docs.rs/a2a-server-lf/latest/a2a_server/task_store/struct.InMemoryTaskStore.html)
keeps every task it is given for the life of the process.
`InMemoryTaskStore::with_terminal_task_limit` bounds how many finished ones it
retains; that is retention, not a limit on work in flight.

### Input the executor decides on

A 1.1 client may send a message while a turn runs, and an update to an artifact
the agent wrote. The specification leaves the answer to the agent, so
`AgentExecutor::admit` is where the agent gives it. The method is optional, and
the default gives the answers the handler gave before it existed, to a
well-formed request. One that names the wrong context, an artifact that is not
the task's, or a webhook the agent does not support is now refused for that, as
it would be to a task between turns, before `admit` is asked.

`admit` gets an `InputView`: the stored task, whether a turn is running, and
one message or one artifact update (with the `role` the artifact was created
with). It answers `Admission::Accept(delivery)` or `Admission::Decline(error)`.
The handler asks for each input of a request, under the task's lock and before
the input is saved. The method must be quick and do no I/O. It must also be a pure
decision: it may be asked again about the same input when the turn it was
judged against ends first, and an input it accepts is still declined if a later
input of the request is. Record what was accepted when it arrives, in
`execute`.

- **A decline saves nothing.** The task is as it was, the turn keeps running,
  and the caller gets the error.
- **An input is saved for a caller that waits.** The turn takes it between its
  events. One whose caller has gone, or passes its deadline, before that is
  not saved. Once the turn has taken it, the caller is told it was saved,
  however long that takes. A push config sent with it is saved first, so its
  webhook gets the input's own artifact events. If the input is then refused,
  a config the request did not name is deleted; one it named stays, as another
  call may have set it meanwhile. A message to a task between turns does the
  same.
- **`Delivery::Live` puts the input in front of the running turn.** The input
  is saved, in the order it arrived, and the executor reads it from
  `ExecutorContext::inputs` while it works. The caller's response is the task
  as saved, then follows the task like a subscriber's; a blocking call returns
  when the turn ends, and `returnImmediately` returns at once.
- **`Delivery::NextTurn` saves it and runs it after.** The input is saved at
  once, and when the turn ends the executor runs again with it as
  `ExecutorContext::message` or `artifact_updates`, if the task is still open.
  Of several saved during one turn, the first is that run's message and the rest
  arrive on `ExecutorContext::inputs`, in the order saved.
- **Input the executor has not read rolls over.** Live input still unread when
  the turn ends goes to the next turn with the `NextTurn` input, in the order
  saved, so a message is never saved and dropped. The executor runs again within
  the same turn, so a 1.1 stream sees no end of turn in between. A 1.0 caller,
  and a blocking call, are answered when the run that took their request ends,
  and a `Message` a later run yields answers the requests whose input it took.
  A turn that ends the task, fails it or is canceled leaves the later inputs
  saved and unrun; a task canceled meanwhile takes no further run.
- **With no turn running, either delivery starts one.** `admit` is asked for
  messages to an idle task too, with `turn_running` false, and a `Live`
  answer then has no turn to reach.
- **A `Task` the executor yields replaces the task's `history`.** As for a 1.0
  server, so an executor that yields whole tasks while it reads live input puts
  that input in the history it yields. The saved input stays in the task's
  `timeline` either way.
- **The executor still may not yield a `MessageUpdate`.** The handler writes
  the client's messages and publishes them as updates; an executor that emits
  one is an invalid agent response, as before.
- **A 1.0 caller's message to a running task is not offered.** It is refused as
  in progress without asking `admit`, as before.
- **A reply to a turn that asked for input waits first.** A turn that has
  yielded `InputRequired` or `AuthRequired` may still be running its last
  events. The handler waits for it to stop, up to the grace period, before it
  asks `admit`.

The default declines any input to a running turn as in progress, declines an
update to an artifact the agent wrote with `InvalidParamsError`, and accepts
anything else for the next turn. An override decides what it wants to and
returns `default_admission(input)` for the rest, as the ITK agent does for
`tck-hold-working` (live) and `tck-artifact-shared` (a client update to the
agent's artifact).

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
  An update may leave `taskId` and `contextId` empty, and the server fills in
  the task's; one that names another task is refused with `InvalidParamsError`.
  The client's `generation` is dropped.
- **Artifacts alone continue a task.** A request with no message must name an
  existing task on every update. It runs the executor as a message does, with
  `ExecutorContext::message` unset.
- **The executor sees them** in `ExecutorContext::artifact_updates`, bound to
  the task.
- **They reach streams and webhooks** as the agent's artifacts do, on a new
  task and on a later turn.
- **The agent's artifacts stay the agent's, unless it says otherwise.** An
  update to an artifact the agent wrote is refused with `InvalidParamsError`,
  and nothing of the request is saved, its push config included, unless the
  executor's `admit` accepts it ([below](#input-the-executor-decides-on)). An
  accepted update keeps the artifact's `role`. A snapshot from the executor
  replaces the agent's artifacts, not the client's.

### Live messaging

`RequestHandler::send_live` serves `SendLiveMessage` (A2A 1.1, section 3.1.12):
one exchange that the caller writes to and reads from at once. The gRPC and SLIM
RPC bindings serve it when the handler does, and `DefaultRequestHandler` does,
for a 1.1 caller. It is refused when the card declares `streaming: false`:
unlike section 3.3.4, which asks for the capability to be declared true, an
undeclared one is served, as it is for every other streaming operation. A 1.0
caller is refused with `VersionNotSupportedError`.

- **The first request binds the exchange to one task.** A `request` sends a
  message, and the downlink opens with a snapshot that covers it. A `subscribe`
  attaches to a task. The call fails only for what is wrong with the call: a
  task that does not exist, an operation or a version the server does not
  serve. A first request that the agent declines, or that a guard such as
  `ifGenerationMatch` refuses, is one `StreamError`, and the call then ends with
  status OK. One that cannot be read, or is of a kind the server does not know,
  is a `StreamError` too, and the call waits for a request that binds it.
- **The downlink follows the task** as a subscription does, across its turns,
  and the call ends with status OK when the task is terminal. A client's
  half-close ends only what it sends, so the downlink goes on to that point; a
  half-close before any request ends the call at once. A request sent just
  before the task ends may not be applied.
- **A later request goes to the task, the executor's `admit` decides on it**,
  and `ExecutorContext::inputs` carries it to the running turn. Its
  configuration applies to it alone, and `returnImmediately` is ignored. The
  requests after the first are read once the downlink has yielded its first
  event, which is when the task exists, so the caller must read the downlink. A
  caller that sends faster than it reads is slowed down: a request waits for
  room in what the downlink holds, instead of the exchange being cut off.
- **A request the agent declines is a `StreamError`**, not the end of the call:
  a `subscribe` after the first request, a request naming another task, a
  payload kind the server does not know, and any request `admit` or the store
  refuses. Its `code` is the `google.rpc.Code` of the equivalent unary error, its
  `referenceId` the message's `messageId` (or the first artifact's id), and the
  task does not change. It reaches the caller of that request alone: it is
  queued in the exchange, so no other stream and no webhook sees it. Sixteen
  unread are kept; the next is answered once with `RESOURCE_EXHAUSTED`, and
  those after it are dropped until the caller has read the queue empty.

A `Message` that answers a later request is not delivered on the downlink.

JSON-RPC (`SendLiveMessage`) and REST (`POST /message:live`) have no duplex
stream (section 5.9), so each call carries one `StreamRequest`, and every call
opens a downlink: the response is the stream of the task's events, under the
rules above. A `request` that names a task continues it, as on gRPC, and the
downlink opens with the task with the request applied. Input to the task goes
in a `SendMessage` of its own, with `returnImmediately`. The server decides on
it before it responds: the response is the `Task` as the request left it, or
the ordinary error, and the events it causes go to the downlinks. Nothing about
it is a `StreamError`. What the first bullet above leaves to the call (a task
that does not exist, an operation or a version the server does not serve) is the
binding's own error response, and so is everything else that refuses the first
request: the call opens no downlink.

Where these bindings differ from gRPC:

- A first request that the agent declines, or that a guard refuses, fails the
  call with the error a unary call would have. On gRPC it is a `StreamError`.
- A payload that is missing or of a kind the server does not know, and a
  `request` that does not convert, such as one with no `message`, are bodies that
  cannot be read: the call fails with an invalid-params error. On gRPC each is a
  `StreamError`.
- Input to a task that is already terminal fails with
  `UnsupportedOperationError`, as for any `SendMessage`. On gRPC a later request
  to such a task is a `StreamError`, and the client's session shows the error of
  that call as one.
- A `SendMessage` with `returnImmediately` to a task that exists, at 1.1, is
  answered with the task as the request left it, before the agent's first event
  of the turn it starts. A 1.0 caller's waits for that event.
- Nothing paces input against the downlinks: a downlink whose reader falls
  behind its task by more than the execution buffer ends with an internal error,
  as a `SubscribeToTask` stream does. The reader resumes with a `subscribe` and
  `lastSeenGeneration`. The client's session paces its own requests.
- The default admission declines input to a task that runs with
  `InvalidRequestError`. A2A#2592 asks for the temporary-unavailability error
  of section 3.3.2 (HTTP 503, JSON-RPC -32603, gRPC `UNAVAILABLE`), which this
  crate has no error for. An executor's `admit` decides on any input, and
  declines with the error it chooses.
- The route and the method exist in a default build too: a 1.0 caller is
  refused with `VersionNotSupportedError` (JSON-RPC -32009, REST 400), not with
  method not found.

`RequestHandler::open_live` serves the call that opens a downlink, with the same
checks as `send_live`. A handler that wraps another forwards it, as it forwards
`send_live`; `DefaultRequestHandler` serves both. Input is the `send_message` of
the handler: no method of its own.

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
| `AgentExecutor`, `ExecutorContext`, `InputView`, `Admission`, `Delivery` | `a2a-server-lf` | [`a2a_server::executor`](https://docs.rs/a2a-server-lf/latest/a2a_server/executor/index.html) |
| `DefaultRequestHandler` | `a2a-server-lf` | [`a2a_server::handler`](https://docs.rs/a2a-server-lf/latest/a2a_server/handler/index.html) |
| `TaskStore`, `InMemoryTaskStore` | `a2a-server-lf` | [`a2a_server::task_store`](https://docs.rs/a2a-server-lf/latest/a2a_server/task_store/index.html) |
| `TaskState` | `a2a-lf` | [`a2a::types`](https://docs.rs/a2a-lf/latest/a2a/types/index.html) |

## What this page leaves out

A worked custom store (a SQLite or Postgres `TaskStore`, including a `list`
that honors `page_size`) is not here; [#530](https://github.com/a2aproject/a2a-rs/issues/530)
stays open for it. The executor's own walkthrough, including the events it
returns, is in the [quickstart](../quickstart/agent/executor.md).
