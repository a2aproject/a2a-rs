# The client

What if the connection drops while an agent is working? Once you have a task
ID, you can check the task and follow it on a new stream. Sending the same
message again could start a second task.

Start the [quickstart server](../quickstart/agent/start-the-server.md), then
run `cargo run -p examples --bin reconnect-client` in another terminal. Look
for the ID after `Disconnecting from` on the last line of output too. The
example deliberately drops its first stream and recovers the same
task. It uses these imports:

```rust title="examples/src/quickstart/reconnect.rs"
--8<-- "examples/src/quickstart/reconnect.rs:imports"
```

## Add a header to each call

Implement [`CallInterceptor`](https://docs.rs/a2a-client-lf/latest/a2a_client/middleware/trait.CallInterceptor.html)
to inspect the method or change its [`ServiceParams`](https://docs.rs/a2a-client-lf/latest/a2a_client/transport/type.ServiceParams.html).
Each call starts with a fresh map of names to lists of values, including the
protocol version. The HTTP bindings send the entries as headers.

```rust
--8<-- "examples/src/quickstart/reconnect.rs:interceptor"
```

The client runs `before` hooks in registration order. An error here stops
the call before it reaches the transport. After the transport returns,
`after` hooks run in reverse order. For streaming calls this covers opening
the stream. Handle errors from later events in the stream loop.

## Resolve the card and choose a transport

[`AgentCardResolver`](https://docs.rs/a2a-client-lf/latest/a2a_client/agent_card/struct.AgentCardResolver.html)
fetches the [`AgentCard`](https://docs.rs/a2a-lf/latest/a2a/agent_card/struct.AgentCard.html)
from `/.well-known/agent-card.json` under the base URL. Discovery uses its
own HTTP client. The interceptors below apply to subsequent agent calls.

```rust
--8<-- "examples/src/quickstart/reconnect.rs:connect"
```

[`AuthInterceptor`](https://docs.rs/a2a-client-lf/latest/a2a_client/auth/struct.AuthInterceptor.html)
adds `Authorization: Bearer …` by default in this example. Append
`-- --api-key` to the command to use a custom header instead. The greeter
ignores both placeholders. Before supplying real credentials, verify that
the card's candidate endpoints are trusted destinations for them.

[`A2AClientFactory`](https://docs.rs/a2a-client-lf/latest/a2a_client/factory/struct.A2AClientFactory.html)
matches each [`AgentInterface`](https://docs.rs/a2a-lf/latest/a2a/agent_card/struct.AgentInterface.html)
to a [`TransportFactory`](https://docs.rs/a2a-client-lf/latest/a2a_client/transport/trait.TransportFactory.html)
by binding and major protocol version. JSON-RPC and REST are built in.
Use `register` to add [other transports](transports.md) and `no_defaults`
to omit the built-ins.

The factory tries preferred bindings first (here REST), keeping card order
for ties. If creating a transport fails it tries the next candidate. Once
created, the [`A2AClient`](https://docs.rs/a2a-client-lf/latest/a2a_client/client/struct.A2AClient.html)
uses that transport for subsequent calls. Use `create_from_card` if you
don't need the selected interface back.

The factory calls `with_tenant` for a nonempty tenant on the selected
interface. That value replaces any tenant on outgoing requests. If you
construct a client directly, use `with_tenant` to set the interface's routing
tenant yourself. Without a configured tenant the request value passes through.

## Send a message

Pass a [`SendMessageRequest`](https://docs.rs/a2a-lf/latest/a2a/types/struct.SendMessageRequest.html)
to `send_message`. The user message below sets the
[`Role`](https://docs.rs/a2a-lf/latest/a2a/types/enum.Role.html)
to `User` and includes one text
[`Part`](https://docs.rs/a2a-lf/latest/a2a/types/struct.Part.html). Match both variants of
[`SendMessageResponse`](https://docs.rs/a2a-lf/latest/a2a/types/enum.SendMessageResponse.html).
A [`Message`](https://docs.rs/a2a-lf/latest/a2a/types/struct.Message.html)
can be the entire answer. For a [`Task`](https://docs.rs/a2a-lf/latest/a2a/types/struct.Task.html),
check its state before using its artifacts. The agent may need more input.

```rust
--8<-- "examples/src/quickstart/reconnect.rs:send"
```

## Stream and reconnect

For a second greeting, `send_streaming_message` yields a stream of
[`StreamResponse`](https://docs.rs/a2a-lf/latest/a2a/event/enum.StreamResponse.html)
values. Save the task ID as soon as the first task arrives. Normally you'd
keep reading status and artifact updates as in the
[client quickstart](../quickstart/client.md#stream-a-response).
Here we drop the stream to exercise recovery.

```rust
--8<-- "examples/src/quickstart/reconnect.rs:stream"
```

The client does not reconnect automatically. After an error or unexpected
end of stream, use [`GetTaskRequest`](https://docs.rs/a2a-lf/latest/a2a/types/struct.GetTaskRequest.html)
to read the current snapshot. If the task is still running, use
[`SubscribeToTaskRequest`](https://docs.rs/a2a-lf/latest/a2a/types/struct.SubscribeToTaskRequest.html)
with the same ID. A subscription gives you current state and subsequent
events. Don't assume every missed chunk will be replayed.

```rust
--8<-- "examples/src/quickstart/reconnect.rs:recover"
```

The task can finish between the lookup and the subscription. The Rust server
then returns `UNSUPPORTED_OPERATION`, so the example reads the task again.
Even after a clean stream end, check the final
[`TaskState`](https://docs.rs/a2a-lf/latest/a2a/types/enum.TaskState.html).
A terminal task may have failed, been canceled or been rejected. If the task
needs input or authentication, handle that before waiting for more work.

## Handle failures

Inspect [`A2AError`](https://docs.rs/a2a-lf/latest/a2a/errors/struct.A2AError.html)
on both the call and individual stream items. See
[Errors and interop](../reference/errors.md) for binding-specific mappings.

- **No compatible transport** gives `UNSUPPORTED_OPERATION`. Check the
  registered bindings and versions. If all matching factories fail, the
  client returns the last creation error.
- **Unknown task** gives `TASK_NOT_FOUND`. Check the task ID, destination
  and tenant before deciding whether to start again.
- **Connection lost before receiving an ID** leaves the outcome uncertain.
  Check the agent's records or retry policy before resending. With an ID,
  use the recovery path above and bound repeated attempts with a deadline.
