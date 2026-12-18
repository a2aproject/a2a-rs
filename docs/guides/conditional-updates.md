# Conditional updates

!!! note "A2A 1.1 is behind the `unstable-1-1` feature"
    A server that checks the guard needs the feature on `a2a-server-lf`, and a
    client that sends it needs the feature on `a2a-client-lf`. See
    [Generation and timeline](generation-and-timeline.md#turning-it-on).

Two people read a task that waits for approval. Both answer. Without a guard the
agent takes the first answer, and then the second as a message to a task that has
moved on, which is not what its sender saw when they wrote it. A **conditional
update** says which task state the message was written for: the client names a
[generation](generation-and-timeline.md), and the server saves the message only
while the task is still at it.

## Sending the guard

A message sets `ifGenerationMatch` in its `SendMessageConfiguration`, through
`with_if_generation_match`. The generation comes from a task the client has read.
The example agent asks for approval and then waits, so the first send returns the
task at the generation where it waits. A summary is enough to read it, as a
[task view](views.md) says:

```rust title="examples/src/conditional_updates/mod.rs"
--8<-- "examples/src/conditional_updates/mod.rs:ask"
```

Two reviewers then answer, each with the generation they read. The first answer
goes in and moves the task on, so the second is refused. The refusal is
`TaskGenerationMismatchError`, and `A2AError::generation_mismatch` reads the two
generations from it:

```rust title="examples/src/conditional_updates/mod.rs"
--8<-- "examples/src/conditional_updates/mod.rs:answer"
```

The example runs on JSON-RPC, REST or gRPC, and prints the same on each:

```shell
cargo run --bin conditional-updates --package examples --features unstable-1-1
```

```text
InputRequired at generation 3
refused: sent for generation 3, the task is at 5
```

The agent that the example serves is small. It reads `ExecutorContext::stored_task`
to tell a question from an answer, and nothing in it knows of the guard, which the
handler applies before the executor runs:

```rust title="examples/src/conditional_updates/mod.rs"
--8<-- "examples/src/conditional_updates/mod.rs:agent"
```

## After a refusal

The refused reviewer reads the task again, and decides whether the message still
fits. The timeline shows what happened in between, which is the reason to keep it
([Generation and timeline](generation-and-timeline.md#the-timeline) explains its
entries):

```rust title="examples/src/conditional_updates/mod.rs"
--8<-- "examples/src/conditional_updates/mod.rs:read"
```

```text
  1  message  Some("deploying v2")
  2  status   Working None
  3  status   InputRequired Some("Approve deploying v2?")
  4  message  Some("approved")
  5  status   Completed Some("Recorded: approved")
```

To send again, take the generation from that task. A client that waits for the
task to change instead of asking again uses
[`wait_for_change`](long-poll-and-resume.md).

## What the server checks

- **The guard is part of the write.** The check and the save of the message are
  one compare-and-swap on the store, so of two clients that send the same
  generation one wins, whether they reach one server or several that share a
  store. The [server guide](server.md#how-the-handler-drives-a-task) has the
  place of the check in the handler.
- **It comes first.** A stale generation is refused as a mismatch, before the
  message could be refused because the task is busy or has ended. A task that has
  ended and is at the generation the client named is refused as ended, as a
  message to it always is.
- **It guards a message to a task that exists.** A message that creates a task is
  not checked, as there is no task for it to match, and a client cannot choose
  the id of a new task. A task that was saved before 1.1 has no generation, and
  counts as generation 0.
- **A turn that runs counts.** A message to a task whose turn is running is
  checked when it is saved, against the task as it is then, and not against what
  the turn had written when the client read it. The turn writes meanwhile, so
  such a message is refused once the turn has written since. Whether the agent
  takes a message to a running turn at all is for its `admit` to decide, as
  [Input the executor decides on](server.md#input-the-executor-decides-on) says
  and the [`admit` example](live-messaging.md) shows.
- **A 1.0 call is not checked.** A server drops the guard of a caller that speaks
  1.0, and a client that would send one as 1.0 does not: it fails with
  `UnsupportedOperationError` before anything is sent, as dropping a guard turns
  a guarded write into an unguarded one.

## How the refusal arrives

| Binding | The refusal |
| --- | --- |
| JSON-RPC | error code -32010 |
| REST | HTTP 409, with the `ABORTED` status in the error body |
| gRPC | status `ABORTED` |

[Errors and interop](../reference/errors.md) has the columns for every error. The
two generations and the task id travel with it, in the `ErrorInfo` metadata of
the error, on JSON-RPC, REST and gRPC. SLIM RPC carries the code alone, so `generation_mismatch` returns `None`
there: match `error_code::TASK_GENERATION_MISMATCH` and read the task for its
generation, as the [client guide](client.md#a-refused-guard) says.

A streaming send is refused the same way, as the error of the call, before the
stream opens. A message
that opens a [live exchange](live-messaging.md) is refused as a `StreamError` on
the downlink on gRPC, and the call ends with status OK. On JSON-RPC and REST it
is the error of the call, and no downlink opens.

The same guard is on the command line:
[`a2acli send --if-generation-match`](../reference/a2acli.md#a2a-11).

## What it does not do

- It names a generation, not a reason. A message refused because a reviewer's
  answer arrived a moment earlier is told only that the task moved, and has to
  read the task to find out how.
- It protects one message, and not a conversation. The client that wants every
  answer to follow what it read sends each with the generation of its last read.
