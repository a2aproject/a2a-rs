# Generation and timeline

!!! note "A2A 1.1 is behind the `unstable-1-1` feature"
    Serving and speaking 1.1 needs the feature, as [below](#turning-it-on) says.
    The fields on this page, and the server's accounting of them, are there
    without it. It is unstable until 1.1 is declared.

A2A 1.1 gives a task two ways to tell what has happened to it. Its
**generation** is a counter that grows with every change. Its **timeline** is the
list of what the client and the agent said, in the order of those generations.
A client orders what it reads by them, notices what it missed, and tells the
server what it has seen. The guides on [conditional updates](conditional-updates.md),
[long-poll and resume](long-poll-and-resume.md) and [task views](views.md)
build on them.

The examples that these guides show are in
[`examples/`](https://github.com/a2aproject/a2a-rs/tree/main/examples). Each is a
small program that serves an agent on JSON-RPC, REST and gRPC, and drives it with
a client. A test runs every one of them against all three bindings.

## Turning it on

- **On a server**, the `unstable-1-1` feature of `a2a-server-lf` adds
  `DefaultRequestHandler::with_protocol_versions`. Without the feature a handler
  serves 1.0 alone.
- **On a client**, the same feature of `a2a-client-lf` makes the client speak 1.1
  to an interface that declares it, and adds the methods the guides use, such as
  `wait_for_change`, `subscribe_resuming` and `send_live_message`. Without it the
  client speaks 1.0.
- `a2a-grpc` and `a2a-slimrpc` have a feature of the same name that turns on
  both.
- The 1.1 fields and types in `a2a-lf`, such as `Task::generation`, are there
  either way.

The examples crate has the feature too, and its 1.1 programs are built only with
it:

```shell
cargo run --bin conditional-updates --package examples --features unstable-1-1
```

Each program serves its agent and talks to it in one process. Give it a binding
as an argument, `JSONRPC`, `HTTP+JSON` or `GRPC`, to choose the one it uses.

### Serving and connecting as 1.1

Each interface of the agent card declares the version it speaks:

```rust title="examples/src/scaffold.rs"
--8<-- "examples/src/scaffold.rs:card"
```

The handler serves the versions it is given, 1.0 alone by default. A request for
one it does not serve is refused with `VersionNotSupportedError`. A 1.0 caller of
a handler that serves both gets 1.0, as the [section below](#what-a-10-caller-sees)
says:

```rust title="examples/src/scaffold.rs"
--8<-- "examples/src/scaffold.rs:handler"
```

A client reads the card and speaks the newest version that the interface it picks
declares. A card that lists 1.0 alone gives a 1.0 client, so the example asks for
at least 1.1 and fails, with `VersionNotSupportedError`, instead of falling back
silently. The [client guide](client.md#the-version) says more:

```rust title="examples/src/scaffold.rs"
--8<-- "examples/src/scaffold.rs:connect"
```

## The generation

A task is at generation 1 when it is created, with the client's first message
as the first entry of its timeline. After that its generation goes up by exactly
one for each change to it:

- a status update from the agent, even one that only carries a progress message
  and leaves the state as it was;
- an update to an artifact of the agent's;
- a message from the client that continues the task;
- an artifact the client writes, one generation for each update of a request
  (see [user artifacts](user-artifacts.md)).

A `Task` that an executor yields counts as one status update, and a cancel as
one. A request that the agent declines changes nothing, so it takes no
generation.

Every event of a task carries the generation after its change, so no two events
share one, and a `Task` carries the generation it is at. A stream reader that
sees a gap between two events knows that it missed some.
`created_at` and `updated_at` give the times of the creation and the latest
change, but the generation, not the time, orders changes.

A task with no generation, or at 0, comes from a server that has none, or was
saved before 1.1. The client helpers then do without it.

## The timeline

`Task::timeline` records the client's messages and the agent's statuses in
generation order. Each entry has the `generation` of the task after it was
added and its `timestamp`, and is a message or a status. A status entry holds
the state and the agent's message at that point. A kind that a later version
adds is skipped when a task is read, and a match over `TimelineEntryKind` needs a
wildcard arm, as it is `#[non_exhaustive]`:

```rust title="examples/src/conditional_updates/mod.rs"
--8<-- "examples/src/conditional_updates/mod.rs:timeline"
```

For the task of the [conditional updates](conditional-updates.md) example, which
two reviewers answer, it prints:

```text
  1  message  Some("deploying v2")
  2  status   Working None
  3  status   InputRequired Some("Approve deploying v2?")
  4  message  Some("approved")
  5  status   Completed Some("Recorded: approved")
```

The generations of the entries are in order, and not always next to each other:
an artifact update takes a generation too, and is not in the timeline. An artifact
carries its own generations instead. `start_generation` is the one it was created
at and `end_generation` that of its latest update, so a reader can place it among
the entries. `role` says who wrote it, and `updated_at` when it last changed. The
[user artifacts](user-artifacts.md#what-the-task-holds) example prints them.
A status the agent sends with a time of its own keeps that time in the entry.

The task's `history` is still there, and the server keeps both. `historyLength`
limits `history` alone. An executor that yields a whole `Task` replaces `history`
with the one it gives, and not the timeline, which only the server writes.

A full read of a task has the timeline. A [summary](views.md) leaves it out, and so
does a listing unless it asks for a view.

## What a 1.0 caller sees

A caller that speaks 1.0 gets what a 1.0 server sends. The server leaves the 1.1
fields off what it returns: the task's `generation`, `timeline`, `created_at`
and `updated_at`, an artifact's `role`, `start_generation`, `end_generation` and
`updated_at`, the `generation` of a status or an artifact update, and the
`timestamp` of a status update. It sends no `TaskMessageUpdateEvent` or
`StreamError`, and a stream of a 1.0 caller ends at an interrupted state, as 1.0
says. A listing is ordered by the time of the status, not by `created_at`. The
[server guide](server.md#how-the-handler-drives-a-task) has the rest.

## Next

- [Conditional updates](conditional-updates.md) send a message only while the task
  is at the generation the client read.
- [Long-poll and resume](long-poll-and-resume.md) wait for a generation, and go on
  from one.
- [Task views](views.md) choose which fields a read returns.
