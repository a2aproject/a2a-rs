# Task views

!!! note "A2A 1.1 is behind the `unstable-1-1` feature"
    A server that honors views needs the feature on `a2a-server-lf`. The `view`
    and `task_view` fields are in `a2a-lf` either way, and a client needs the
    feature on `a2a-client-lf` to send them as 1.1. See
    [Generation and timeline](generation-and-timeline.md#turning-it-on).

A task grows. A long conversation has a long `history`, and a long `timeline`,
and a task that wrote many artifacts is mostly those. A client that only has to
know where the task is, as a loop that waits for it does, should not receive all
of that each time. A **view** says which fields of a `Task` a call returns:

| `TaskView` | The task has |
| --- | --- |
| `Full` | Every field. |
| `Summary` | Every field except `artifacts`, `history` and `timeline`. |
| `Unspecified` | No view was chosen. The default of the call applies. |

A summary still has the `id`, the `context_id`, the `status` with the agent's
message, the `generation`, the times and the metadata. The specification allows a
summary to leave out fields that later versions add, so a client that needs one of
them asks for the full view.

## Where a view is set

| Call | Field | Without a view |
| --- | --- | --- |
| `GetTask` | `GetTaskRequest::with_view` | The full task. |
| `ListTasks` | `ListTasksRequest::with_view` | The 1.0 shape: no `timeline`, and `artifacts` only when `include_artifacts` is true. |
| `SendMessage` and `SendStreamingMessage` | `SendMessageConfiguration::with_task_view` | The full task. |
| `SendLiveMessage` | `task_view` of each request's configuration | The full task. |
| `SubscribeToTask` | none | The task it opens with is the full task. |

On a read of one task, the view is applied to the task after a [long-poll](long-poll-and-resume.md)
has returned it. The view of a send applies to the `Task` that the call returns,
or that a stream carries as an event, such as the one a stream opens with, and the
view of a request of a live exchange applies the same way to that request.
Status and artifact updates are not tasks, and are as they were.

## Reading a summary

The example agent of [conditional updates](conditional-updates.md) asks a
question, and the client needs to know only the generation it waits at, so its
first send asks for a summary:

```rust title="examples/src/conditional_updates/mod.rs"
--8<-- "examples/src/conditional_updates/mod.rs:ask"
```

A read of one task says it the same way:

```rust title="examples/src/conditional_updates/mod.rs"
--8<-- "examples/src/conditional_updates/mod.rs:summary"
```

A long-poll that asks for a summary is the cheap form of "tell me when it changes":

```rust title="examples/src/long_poll/mod.rs"
--8<-- "examples/src/long_poll/mod.rs:poll-summary"
```

The tests of these examples check what a summary leaves out, on JSON-RPC, REST and
gRPC: the task it returns has the state and the generation, and no artifacts, no
history and no timeline.

## Listing with a view

`ListTasks` is where the default differs. A request that sets no view gets the
shape it had before 1.1: no timeline, and artifacts only when the request sets
`include_artifacts`. A view replaces that: `Full` returns the timeline and the
artifacts, and a `Summary` neither, and `include_artifacts` is ignored once a
view is set. The example reads the same task twice:

```rust title="examples/src/conditional_updates/mod.rs"
--8<-- "examples/src/conditional_updates/mod.rs:list"
```

`history_length` still caps the history of a full view, and of a list that sets no
view. A summary has no history for it to cap. The proto marks `history_length` and
`include_artifacts` deprecated in favour of the view, but they work as they did.

A 1.1 server orders a listing by creation time, newest first, and a 1.0 caller's
by the time of the status, as the [server guide](server.md#task-listing-and-pagination)
says.

## 1.0 callers

A server ignores the view of a caller that speaks 1.0, so such a caller gets the
shape it had before. A client that goes out as 1.0 leaves the field off the request
and does not fail, as a view is only a hint. The [client guide](client.md#the-fields-of-11)
lists the fields of 1.1 and how each is treated at 1.0.

`a2acli` has `--view full|summary` on `send`, `task get` and `task list`, see
[a2acli](../reference/a2acli.md#a2a-11).
