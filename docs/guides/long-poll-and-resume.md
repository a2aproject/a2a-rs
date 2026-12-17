# Long-poll and resume

!!! note "A2A 1.1 is behind the `unstable-1-1` feature"
    The server side needs the feature on `a2a-server-lf`, the client helpers
    `wait_for_change` and `subscribe_resuming` need it on `a2a-client-lf`. See
    [Generation and timeline](generation-and-timeline.md#turning-it-on).

A client that watches a task has two ways to wait for it, and both rest on the
task's [generation](generation-and-timeline.md). A **long-poll** is a `GetTask`
that the server holds until the task changes, which suits a client that checks
now and then. A **resumed subscription** is a stream that goes on from the last generation the client saw,
so a connection that drops costs it nothing.

The examples on this page watch a task whose agent writes a report in three
pieces. Each step of it is one change of the task, so one generation: `Working`
is at generation 2, the three pieces at 3, 4 and 5, and `Completed` at 6.

```rust title="examples/src/long_poll/mod.rs"
--8<-- "examples/src/long_poll/mod.rs:agent"
```

## Waiting for a change

`GetTaskRequest::with_current_generation` names the generation the client has.
The server answers once the task is past it, and at once if it already is. It
also answers when the task is terminal, as there is nothing left to wait for.
`A2AClient::wait_for_change` makes that call in a loop, and returns the task each
time it has changed:

```rust title="examples/src/long_poll/mod.rs"
--8<-- "examples/src/long_poll/mod.rs:long-poll"
```

A poll returns the task as it is when it returns, so a client that is slower
than the task sees generations skipped: it reads the latest, not each. A client
that must see every change follows a stream, as [below](#resuming-a-stream).

The wait is bounded:

- A server holds a request for 30 seconds by default, and answers with the task
  unchanged when that passes. `DefaultRequestHandler::with_long_poll_timeout`
  sets it. `wait_for_change` asks again, so the caller sees a change, the end of
  the task, or its own cancel: `wait_for_change` takes a `CancellationToken`, and
  returns `Ok(None)` when it is cancelled.
- Over gRPC the caller's deadline cuts the wait too. The server answers a second
  before it, or after half the time left, if that is less.
- The client's own HTTP timeout must be longer than the server's wait, or every
  call ends in a timeout error.

The [client guide](client.md#waiting-for-a-change) says how `wait_for_change`
retries, and what it does with a server that answers an unchanged task at once.

A poll can ask for a [summary](views.md). That suits a loop that only needs to
know that the task changed and where it is, and not to carry its artifacts and
history on each round:

```rust title="examples/src/long_poll/mod.rs"
--8<-- "examples/src/long_poll/mod.rs:poll-summary"
```

## Resuming a stream

`A2AClient::subscribe_resuming` is `subscribe_to_task` that goes on after the
connection drops. It passes the last generation it delivered as
`lastSeenGeneration`, skips an event it already delivered, and ends after the
task's terminal state:

```rust title="examples/src/long_poll/mod.rs"
--8<-- "examples/src/long_poll/mod.rs:follow"
```

The same can be done by hand over `subscribe_to_task`, which shows what the
server does. The example reads the task that a stream opens with, and one change,
and then drops the stream, as a lost connection would. It needs the generation of
each event, which `generation_of` reads. `ended_early` is a one-line helper of the
example, the error for a stream that ends before it is cut:

```rust title="examples/src/long_poll/mod.rs"
--8<-- "examples/src/long_poll/mod.rs:cut"
```

```rust title="examples/src/long_poll/mod.rs"
--8<-- "examples/src/long_poll/mod.rs:generation-of"
```

It then subscribes again, with the generation it saw:

```rust title="examples/src/long_poll/mod.rs"
--8<-- "examples/src/long_poll/mod.rs:resume"
```

`lastSeenGeneration` is a hint, and the server answers it in one of three ways:

1. **The client is at the task's generation.** It missed nothing, so the stream
   carries what comes next, and has no `Task` in front of it.
2. **The client is behind, and the task's channel still has what it missed.** The
   stream carries those events, then goes on. The example resumes this way: the
   events it prints are the ones after the generation it saw, and no `Task`.
3. **Otherwise**, the stream opens with the task as it is, as it does without the
   field, and the client takes that as its new state. So can a `Task` appear
   after a resume, and a reader must accept one.

A task that ended before the subscription is refused, whatever the client has
seen, with `UnsupportedOperationError` and the message "has already reached a
terminal state". One that ends while the subscription is made opens the stream
with the task, and the stream ends. When the connection of `subscribe_resuming`
drops and the task ends meanwhile, the stream delivers the task as it is and
ends.

## What the server keeps

The replay in the second case has limits:

- A task's channel keeps the latest 64 events, within 1 MiB of them as JSON. A
  whole `Task` in the channel replaces the events before it, and an event too big
  to keep is not kept, so a resume past it opens with the task.
- The channel exists while a turn of the task runs or a stream listens to it.
  While a turn runs it keeps the events even if no stream listens. A task that
  waits for input, with no stream open, has no channel, and a client that
  resumes it behind the task's generation gets the task.
- A stream that falls more than 32 events behind ends with an error, and can
  resume the same way. See the [server guide](server.md#how-the-handler-drives-a-task).

A reader must therefore take a `Task` after a resume as its new state, as the
third case says.

## Several servers

A store that two servers share keeps every write correct: the writes are
compare-and-swaps, and a [conditional update](conditional-updates.md) is safe
between them. What does not cross servers is the wake-up. A long-poll and a stream
are woken by the writes of the server that holds them, and the replay is kept by
the channel of the server that ran the turn.

So, until a task's events reach every server that watches it, send a task's
requests to one server, chosen by the task id:

- A long-poll or a subscription on a server that does not run the task learns of
  a change only at a timeout, and not when it happens.
- Live input cannot reach a turn that runs on another server, as
  [live messaging](live-messaging.md#several-servers) says.

[Issue #666](https://github.com/a2aproject/a2a-rs/issues/666) tracks lifting the
limit.

## Output

The example runs the three reads at once against one task, and a resume of a
second. The lines of the first three interleave differently from run to run, and a
poll can skip a generation. The resume prints the generations after the one it
saw:

```shell
cargo run --bin long-poll --package examples --features unstable-1-1
```

```text
poll    generation 3, Working
follow  artifact report, generation 3
follow  artifact report, generation 4
poll    generation 4, Working
follow  artifact report, generation 5
poll    generation 5, Working
follow  status Completed, generation 6
poll    generation 6, Completed
resume  artifact report, generation 4
resume  artifact report, generation 5
resume  status Completed, generation 6
```

## From a 1.0 caller

A server ignores `currentGeneration` and `lastSeenGeneration` from a caller that
speaks 1.0, so its `GetTask` returns at once and its `SubscribeToTask` opens with
the task. A client that speaks 1.0 leaves them off, and `wait_for_change` and
`subscribe_resuming` then do without the generation, as the
[client guide](client.md#generation-0-is-a-10-task) says. On the command line,
the `--wait-generation` of `a2acli task get` and the `--last-seen-generation` of
`a2acli task subscribe` make the same two requests, see
[a2acli](../reference/a2acli.md#a2a-11).
