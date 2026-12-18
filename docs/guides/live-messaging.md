# Live messaging

!!! note "A2A 1.1 is behind the `unstable-1-1` feature"
    The server side needs the feature on `a2a-server-lf` and on the transport
    crate that serves it. The client needs it on `a2a-client-lf`, and a gRPC or
    SLIM RPC client on `a2a-grpc` or `a2a-slimrpc` too: without that,
    `send_live_message` fails at run time with "this transport does not support
    live messaging". See
    [Generation and timeline](generation-and-timeline.md#turning-it-on).

A task that works is not always ready to take more input. With `SendMessage`, a
client that has more to say to a running task sends it as another call, and the
agent has to decide what to do with a message that arrives mid-turn. A
**live exchange** (`SendLiveMessage`, section 3.1.12 of the specification) puts
the client's requests and the task's events on one session. The client writes to
the task and reads from it at once, the way two people talk.

This page shows the agent first, with the plain calls that reach it, and then the
same agent on one session.

## The agent decides

The specification leaves to the agent what happens to a message that arrives
while a turn runs. `AgentExecutor::admit` is where it says so. It is asked about
each message and each artifact update the client sends, and answers
`Admission::Accept(delivery)` or `Admission::Decline(error)`. A `Delivery::Live`
puts the input in front of the turn that runs, which reads it from
`ExecutorContext::inputs`. A `Delivery::NextTurn` saves it and runs it after.
`default_admission` gives the answers a server without `admit` gives, so an
override decides what it wants to, and returns that for the rest.

The example agent researches topics. It takes more of them while it works, from a
message that starts with `also:`, and writes its report once none has come for a
while:

```rust title="examples/src/admit/mod.rs"
--8<-- "examples/src/admit/mod.rs:agent"
```

Everything about `admit` is in [Input the executor decides on](server.md#input-the-executor-decides-on):
it must be quick, it must not do I/O, and it may be asked again about the same
input. The agent above records what it takes when `execute` reads it, as that
section asks.

The agent works with no live exchange at all. A client that sends the topics in
separate calls gets the same answers:

```rust title="examples/src/admit/mod.rs"
--8<-- "examples/src/admit/mod.rs:send"
```

```shell
cargo run --bin admit --package examples --features unstable-1-1
```

```text
declined: task execution is already in progress: 01a2839f-3789-742e-a0be-5b8288e958d4
report: rust, go
```

The example sends three messages: `rust`, which creates the task, `also: go` and
`hurry up`. The second is in the report and the third is not, as the agent
declined it. The task's id differs from run to run.

## One session

`A2AClient::send_live_message` opens the exchange with its first request, which
creates the task or attaches to one, and returns a `LiveSession`. The session is a
`Stream` of the task's events, its downlink. It opens with the task, and the later
requests are read once it has:

```rust title="examples/src/live_messaging/mod.rs"
--8<-- "examples/src/live_messaging/mod.rs:open"
```

`ended` is a one-line helper of the example, the error for a downlink that ends
before it opens.

`LiveSession::send` writes a later request. The agent decides on each, as it does
on a message of its own call. `close_uplink` says that the client has nothing more
to send, and the downlink goes on until the task ends:

```rust title="examples/src/live_messaging/mod.rs"
--8<-- "examples/src/live_messaging/mod.rs:send"
```

```rust title="examples/src/live_messaging/mod.rs"
--8<-- "examples/src/live_messaging/mod.rs:read"
```

A request that the agent declines does not end the session. It arrives on the
downlink as a `StreamResponse::Error`, a `StreamError`, whose `code` is the
`google.rpc.Code` of the error a unary call would have returned, and the task does
not change. A reader
tells the kinds of event apart:

```rust title="examples/src/live_messaging/mod.rs"
--8<-- "examples/src/live_messaging/mod.rs:describe"
```

```shell
cargo run --bin live-messaging --package examples --features unstable-1-1
```

```text
task Submitted
status Working
message "also: go"
declined INVALID_ARGUMENT: Some("task execution is already in progress: 01a2839f-483f-779a-8752-6ad336060d94")
artifact report Some("rust, go")
status Completed
```

The message that the agent took shows as a `message` event, as the messages of a
task do on any stream. The task id in the declined line differs from run to run.

## What to know

- **The first request binds the exchange to a task.** A later request goes to that
  task, and one that names another task, or is a `subscribe`, is declined as a
  `StreamError`. The configuration of a later request applies to it alone, and
  `returnImmediately` is ignored.
- **Read the downlink.** The requests after the first are read once the downlink
  has yielded its first event, and a client that sends faster than it reads is
  slowed down, so a caller that never reads never gets its requests sent.
- **A first request that the agent declines opens no session.** On JSON-RPC and
  REST `send_live_message` fails with the error a unary call would have. On gRPC
  and SLIM RPC the session opens, with that one `StreamError`, and then ends.
- **The session ends when the task does.** The server ends the call at a terminal
  state with status OK. A request sent just before may not be applied.
- **It needs 1.1 and a streaming agent.** A 1.0 caller is refused, with
  `VersionNotSupportedError` by a server and `UnsupportedOperationError` by a
  client. An agent card that declares `streaming: false` is refused too.
- **A `subscribe` as the first request** attaches to a task that exists, and reads
  it as a [subscription](long-poll-and-resume.md#resuming-a-stream) does.
- **A view applies to the task in a response.** A request's `task_view` shapes the
  `Task` it opens with or answers with, as [task views](views.md) say.

### The bindings

gRPC and SLIM RPC carry the exchange as one duplex call. JSON-RPC and REST have no
duplex stream, so the client makes the session of calls: the downlink is the
response to the call that opens it, and each later request is a `SendMessage` of
its own that returns at once, sent in order. A request the server refuses is the
error of its call there, which the session shows as the same `StreamError`,
whatever the error. The
same `LiveSession` code works on all of them, and the example's test runs it on
JSON-RPC, REST and gRPC.

The server guide lists where the bindings differ, which is not repeated here: see
"Where these bindings differ from gRPC" in
[Live messaging](server.md#live-messaging) there. The
[client guide](client.md#live-messaging) has the client's side of it: what the
session does on each binding, and what it refuses.

## Several servers

Live input is handed to the turn that runs the task, and that turn runs on one
server. Live input cannot reach a turn that runs on another server, even when the
servers share a store.

Until that changes, send every request of a task to one server, chosen by the task
id, as [Long-poll and resume](long-poll-and-resume.md#several-servers) says for
its waits. [Issue #666](https://github.com/a2aproject/a2a-rs/issues/666) tracks
it.
