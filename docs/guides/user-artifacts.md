# User artifacts

!!! note "A2A 1.1 is behind the `unstable-1-1` feature"
    A server that takes client artifacts needs the feature on `a2a-server-lf`, and
    a client that sends them needs it on `a2a-client-lf`. See
    [Generation and timeline](generation-and-timeline.md#turning-it-on).

An artifact is how a task holds a result. In 1.0 only the agent writes them. In
1.1 the client can write them too, in `SendMessageRequest::artifact_updates`: a
draft for the agent to review, a file for it to work on, data it asked for. An
artifact the client writes is the client's, with `role` `User`, and the agent sees
it in `ExecutorContext::artifact_updates`.

## The agent opts in

A server takes client artifacts only when its card declares
`capabilities.userArtifacts`, and the handler enforces what it is given with
`with_capabilities`, so give it the card's capabilities. Without that a request
that carries artifacts is refused with `UnsupportedOperationError` before the
executor runs. The example builds the capabilities and hands them to `serve`:

```rust title="examples/src/user_artifacts/main.rs"
--8<-- "examples/src/user_artifacts/main.rs:main"
```

`serve`, which all the examples share, puts them on the card, and gives them to
the handler, which enforces them:

```rust title="examples/src/scaffold.rs"
--8<-- "examples/src/scaffold.rs:handler"
```

## Writing an artifact

An artifact travels with a message, or alone. The first request of the example
creates the task, with a message and a draft. A new task has no id yet, so the
update leaves the ids empty and the server fills them in:

```rust title="examples/src/user_artifacts/mod.rs"
--8<-- "examples/src/user_artifacts/mod.rs:send"
```

The agent reads what the request carried. This one counts the words of the draft,
and answers with an artifact of its own:

```rust title="examples/src/user_artifacts/mod.rs"
--8<-- "examples/src/user_artifacts/mod.rs:agent"
```

A request that has artifacts and no message continues a task, and every update
names it. It runs the executor as a message does, with `ExecutorContext::message`
unset. The example sends the draft again, revised, this way:

```rust title="examples/src/user_artifacts/mod.rs"
--8<-- "examples/src/user_artifacts/mod.rs:alone"
```

## What the task holds

An artifact has `role`, `start_generation`, `end_generation` and `updated_at`,
which the server sets, and which tell a reader who wrote it and where it falls in
the [timeline](generation-and-timeline.md#the-timeline). The example prints them
after each request:

```rust title="examples/src/user_artifacts/mod.rs"
--8<-- "examples/src/user_artifacts/mod.rs:describe"
```

```shell
cargo run --bin user-artifacts --package examples --features unstable-1-1
```

```text
InputRequired at generation 5
  draft  by User, generations 2 to 2: "A short draft."
  review by Agent, generations 4 to 4: "3 words."
refused: artifact review was written by the agent, which does not let the client update it
Completed at generation 9
  draft  by User, generations 2 to 6: "A short draft, revised."
  review by Agent, generations 4 to 8: "4 words."
```

The generations are those of [the task](generation-and-timeline.md#the-generation).
The new task was created at 1 with the message. The draft took 2, and the agent's
`Working` status 3, its review 4 and `InputRequired` 5. The revision of the draft
took 6, and the agent's turn after it 7, 8 and 9. An update keeps the artifact's
`start_generation` and moves its `end_generation`, and keeps its `role`.

## What the server does with them

- **They are saved with the request.** The message comes first, then the updates
  in list order, one generation each, in one write. A new task saves them with its
  first event, so an executor that answers a new task's request with a `Message`
  saves neither.
- **The ids are the task's.** An update may leave `taskId` and `contextId` empty,
  and the server fills them in. One that names another task is refused with
  `InvalidParamsError`. The client's `generation` is dropped, as the server's
  counter is the only one.
- **An update replaces, or appends.** As an agent's, an update with `append` set
  adds its parts to the artifact. Appending to an artifact that does not exist is
  refused, and so is an update with no `artifactId` or no parts. In a new task,
  only an artifact that an earlier update of the same request creates can be
  appended to.
- **Artifacts alone must name one existing task.** With no message, every update
  names the same task, and that task exists. A request that carries nothing is
  refused for its missing message.
- **They reach subscribers and webhooks** as the agent's artifacts do.
- **The parts are checked as a message's are.** A part whose media type is not
  among the handler's `with_default_input_modes` is refused with
  `ContentTypeNotSupportedError`, when the handler declares any.
- **A refused request leaves the task as it was.**

## The agent's artifacts stay the agent's

An update to an artifact that the agent wrote is refused with `InvalidParamsError`,
as the example shows:

```rust title="examples/src/user_artifacts/mod.rs"
--8<-- "examples/src/user_artifacts/mod.rs:refused"
```

The agent can allow it. `AgentExecutor::admit` is asked about each update, and
accepts the ones it wants. The update then changes the artifact, whose `role`
stays what it was. [Input the executor decides on](server.md#input-the-executor-decides-on)
says how `admit` is asked, and what it must not do. An executor that yields a
whole `Task` replaces the agent's artifacts with the ones it gives, and not the
client's.

## Limits

- It needs 1.1 on both sides. A server refuses a 1.0 caller's artifacts with
  `UnsupportedOperationError`, and a client that goes out as 1.0 refuses to send
  them, since dropping them would lose what the caller meant to write. The
  [client guide](client.md#the-fields-of-11) says how each field is treated.
- A card that does not set `userArtifacts` gets the same error.
- There is no way to remove an artifact, the agent's or the client's.
- The command line writes them with `a2acli send --artifact-id`, see
  [a2acli](../reference/a2acli.md#a2a-11). For the server side, see
  [Artifacts the client writes](server.md#artifacts-the-client-writes).
