# Streaming and push notifications

A client can follow a task in two ways without polling. It can keep a connection
open and read the events as they happen, or give the server a webhook to call.
This page covers the server's side of both. [The server](server.md) covers the
tasks they report on.

## Streaming

The executor already returns a stream of events, so streaming needs no extra
code. For `SendStreamingMessage`, the handler stores each event and the router
sends it to the client. The
[quickstart](../quickstart/agent/streaming-and-multi-turn.md#stream-the-answer)
shows a whole response.

Tell clients about it with `capabilities.streaming: Some(true)` in the card. An
agent that should not stream passes capabilities with `Some(false)` to
[`with_capabilities`](https://docs.rs/a2a-server-lf/latest/a2a_server/handler/struct.DefaultRequestHandler.html#method.with_capabilities).
The handler then refuses both streaming methods with `UNSUPPORTED_OPERATION`.

### What goes over the wire

JSON-RPC and REST use server-sent events (SSE):

- **JSON-RPC** sends each event as a complete JSON-RPC response, with the id of
  the request. An error is a JSON-RPC error response.
- **REST** sends each event as it is. An error has the event name `error` and
  the body described in [Errors and interop](../reference/errors.md).
- **Both** number the events of a response from 1 in the `id:` field, so a
  client can see that one is missing. A connection that is quiet for 15 seconds
  gets a comment line, so that proxies do not close it.

To stream from a route of your own, use
[`a2a_server::sse`](https://docs.rs/a2a-server-lf/latest/a2a_server/sse/index.html).
`sse_jsonrpc_stream` gives the JSON-RPC format. `sse_from_stream` sends events as
REST does, but an error as a JSON-RPC error object without the event name `error`.

## Resubscribing to a task

A client that lost its connection, or that never had one, calls
`SubscribeToTask` with the task id. The first event is the task as it is now,
with the artifacts and history so far. The events that follow it come next.
Events from before the subscription are not sent again: the task already
contains their result.

It works for a task that is running and for one that waits for input. Try the
second with the [quickstart server](../quickstart/agent/start-the-server.md).
Start a task that asks for a name, then subscribe to it:

```bash
TASK=$(curl -s http://localhost:9999/rest/message:send \
  -H 'Content-Type: application/json' \
  -H 'A2A-Version: 1.0' \
  -d '{
    "message": {
      "messageId": "m1",
      "role": "ROLE_USER",
      "parts": [{"text": "hello"}]
    }
  }' | jq -r .task.id)
echo $TASK

curl -N "http://localhost:9999/rest/tasks/${TASK}:subscribe" -H 'A2A-Version: 1.0'
```

The task arrives at once and the connection stays open. Answer from a second
terminal, with the id that `echo` printed as `TASK`:

```bash
curl -s http://localhost:9999/rest/message:send \
  -H 'Content-Type: application/json' \
  -H 'A2A-Version: 1.0' \
  -d @- <<EOF
{
  "message": {
    "messageId": "m2",
    "taskId": "$TASK",
    "role": "ROLE_USER",
    "parts": [{"text": "Ada"}]
  }
}
EOF
```

The first terminal prints the task once more, now with your answer in its
history, and then the events of the new run:

```text
id: 3
data: {"statusUpdate":{"contextId":"01a2bd0a-7a61-77b9-bd77-83426873b261","status":{"state":"TASK_STATE_WORKING","timestamp":"2026-12-28T14:25:11.880512580Z"},"taskId":"01a2bd0a-7a61-77b9-bd77-834182dff469"}}

id: 4
data: {"artifactUpdate":{"artifact":{"artifactId":"greeting","parts":[{"text":"Hello, "}]},"contextId":"01a2bd0a-7a61-77b9-bd77-83426873b261","taskId":"01a2bd0a-7a61-77b9-bd77-834182dff469"}}

id: 5
data: {"artifactUpdate":{"append":true,"artifact":{"artifactId":"greeting","parts":[{"text":"Ada"}]},"contextId":"01a2bd0a-7a61-77b9-bd77-83426873b261","taskId":"01a2bd0a-7a61-77b9-bd77-834182dff469"}}

id: 6
data: {"artifactUpdate":{"append":true,"artifact":{"artifactId":"greeting","parts":[{"text":"!"}]},"contextId":"01a2bd0a-7a61-77b9-bd77-83426873b261","lastChunk":true,"taskId":"01a2bd0a-7a61-77b9-bd77-834182dff469"}}

id: 7
data: {"statusUpdate":{"contextId":"01a2bd0a-7a61-77b9-bd77-83426873b261","status":{"state":"TASK_STATE_COMPLETED","timestamp":"2026-12-28T14:25:13.090117216Z"},"taskId":"01a2bd0a-7a61-77b9-bd77-834182dff469"}}
```

`curl` exits because a subscription ends when the run it follows ends. That is
also the case when the run stops to ask for input: subscribe again to follow the
next one.

Two calls are refused:

| Task | Error |
| --- | --- |
| Already in a terminal state | `UNSUPPORTED_OPERATION`. Read it with `GetTask`. |
| Unknown id | `TASK_NOT_FOUND` |

## Push notifications

With push notifications the client registers a webhook, and the server sends it
each update of the task. No connection stays open, so this suits long tasks.

The handler needs two things: a store for the webhooks and a sender that calls
them.

```rust title="examples/src/quickstart/push_server.rs"
--8<-- "examples/src/quickstart/push_server.rs:handler"
```

- **The store** is a
  [`PushConfigStore`](https://docs.rs/a2a-server-lf/latest/a2a_server/push/trait.PushConfigStore.html).
  `InMemoryPushConfigStore` loses the webhooks when the server stops. It takes at
  most 50 per task, because each one costs a request for every event. Implement
  the trait to keep them somewhere else.
- **The sender** is an
  [`HttpPushSender`](https://docs.rs/a2a-server-lf/latest/a2a_server/push/struct.HttpPushSender.html).
  `HttpPushSender::new(None)` uses the default settings, and so does
  `with_push_config_store(store)`, which is short for this call with that sender.

The card has to say that the agent supports it:

```rust title="examples/src/quickstart/push_server.rs"
--8<-- "examples/src/quickstart/push_server.rs:card"
```

A client registers a webhook with the message that starts the task, in
`configuration.taskPushNotificationConfig`, or later with
`CreateTaskPushNotificationConfig`.

### What the sender sends

For each event, the sender makes one `POST` request to each webhook of the task.
The body is the event, a
[`StreamResponse`](https://docs.rs/a2a-lf/latest/a2a/event/enum.StreamResponse.html)
in JSON. If the client registered a `token`, it is in the
`A2A-Notification-Token` header. If it registered `authentication`, the scheme
and the credentials are in the `Authorization` header.

There are no retries. A request that fails, or that is answered with anything
other than a 2xx status, is logged and the task goes on. Two fields of
[`HttpPushSenderConfig`](https://docs.rs/a2a-server-lf/latest/a2a_server/push/struct.HttpPushSenderConfig.html)
change that: `timeout`, 30 seconds by default, and `fail_on_error`, which makes a
failed request fail the task.

### What the sender refuses

The client chooses the URL, but your server makes the request, from inside your
network. Without a check, a client could use it to reach services that only your
network can reach, such as an admin page or a cloud metadata endpoint. This is
called server-side request forgery (SSRF). So the sender refuses:

- **A scheme** other than `http` or `https`.
- **A host** that is `localhost`, a known cloud metadata name, or an IP address
  that is loopback, private, link-local, multicast or unspecified.
- **A host name that resolves only to such addresses.** The sender checks the
  addresses it is about to connect to, so a DNS record that changes after the
  first check does not get around it.
- **A token or credentials with a line break**, which could add headers to the
  request, and an authentication scheme that is not a single word.

A refusal ends the task as `Failed`, whatever `fail_on_error` says. The exception
is a host name that resolves only to such addresses, or a redirect to one: that
request fails like any other, so it is logged and the task goes on unless
`fail_on_error` is set.

`validate_urls: false` turns off every check of the URL. Use it only for tests
with a webhook on your own machine.

### Try it

The example runs the greeter and a webhook in one process. The webhook is on
`localhost`, so this sender needs the guard off:

```rust title="examples/src/quickstart/push_server.rs"
--8<-- "examples/src/quickstart/push_server.rs:local-sender"
```

The webhook accepts only requests with the token that the client registered.
Anyone can send a request to a public webhook, so a real one needs such a check
too:

```rust title="examples/src/quickstart/push_server.rs"
--8<-- "examples/src/quickstart/push_server.rs:webhook"
```

Stop the quickstart server, which uses the same port, and start this one:

```bash
cargo run --bin push-server --package examples
```

Send a message and register the webhook with it:

```bash
curl -s http://localhost:9999/rest/message:send \
  -H 'Content-Type: application/json' \
  -H 'A2A-Version: 1.0' \
  -d '{
    "message": {
      "messageId": "m3",
      "role": "ROLE_USER",
      "parts": [{"text": "Ada"}]
    },
    "configuration": {
      "taskPushNotificationConfig": {
        "url": "http://localhost:9999/webhook",
        "token": "greeter-webhook"
      }
    }
  }'
```

The server prints what its webhook received:

```json
{"statusUpdate":{"taskId":"01a2bd0a-9a6c-74c3-a8c6-4dd7884e1915","contextId":"01a2bd0a-9a6c-74c3-a8c6-4dd87be8baeb","status":{"state":"TASK_STATE_WORKING","timestamp":"2026-12-28T14:25:18.747964107Z"}}}
{"artifactUpdate":{"taskId":"01a2bd0a-9a6c-74c3-a8c6-4dd7884e1915","contextId":"01a2bd0a-9a6c-74c3-a8c6-4dd87be8baeb","artifact":{"artifactId":"greeting","parts":[{"text":"Hello, "}]},"append":false,"lastChunk":false}}
{"artifactUpdate":{"taskId":"01a2bd0a-9a6c-74c3-a8c6-4dd7884e1915","contextId":"01a2bd0a-9a6c-74c3-a8c6-4dd87be8baeb","artifact":{"artifactId":"greeting","parts":[{"text":"Ada"}]},"append":true,"lastChunk":false}}
{"artifactUpdate":{"taskId":"01a2bd0a-9a6c-74c3-a8c6-4dd7884e1915","contextId":"01a2bd0a-9a6c-74c3-a8c6-4dd87be8baeb","artifact":{"artifactId":"greeting","parts":[{"text":"!"}]},"append":true,"lastChunk":true}}
{"statusUpdate":{"taskId":"01a2bd0a-9a6c-74c3-a8c6-4dd7884e1915","contextId":"01a2bd0a-9a6c-74c3-a8c6-4dd87be8baeb","status":{"state":"TASK_STATE_COMPLETED","timestamp":"2026-12-28T14:25:19.965372778Z"}}}
```

## API reference

| Type | Crate | Reference |
| --- | --- | --- |
| `sse_jsonrpc_stream`, `sse_from_stream` | `a2a-server-lf` | [`a2a_server::sse`](https://docs.rs/a2a-server-lf/latest/a2a_server/sse/index.html) |
| `PushConfigStore`, `InMemoryPushConfigStore`, `HttpPushSender`, `HttpPushSenderConfig` | `a2a-server-lf` | [`a2a_server::push`](https://docs.rs/a2a-server-lf/latest/a2a_server/push/index.html) |
| `StreamResponse` | `a2a-lf` | [`a2a::event`](https://docs.rs/a2a-lf/latest/a2a/event/index.html) |
| `TaskPushNotificationConfig` | `a2a-lf` | [`a2a::types`](https://docs.rs/a2a-lf/latest/a2a/types/index.html) |
