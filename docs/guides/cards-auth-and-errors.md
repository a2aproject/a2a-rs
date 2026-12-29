# Cards, auth, tenancy and errors

[The server](server.md) covers how tasks run. This page covers what surrounds
them: the card that describes the agent, the check that decides who may call it,
the tenant a request can name, and the errors it answers with.

The code comes from one example, the quickstart's greeter behind a bearer token:

```bash
cargo run --bin auth-server --package examples
```

## The agent card

[`agent_card_router`](https://docs.rs/a2a-server-lf/latest/a2a_server/agent_card/fn.agent_card_router.html)
serves the card at `/.well-known/agent-card.json`, the path in
`WELL_KNOWN_AGENT_CARD_PATH`. It asks an
[`AgentCardProducer`](https://docs.rs/a2a-server-lf/latest/a2a_server/agent_card/trait.AgentCardProducer.html)
for the card on every request.

`StaticAgentCard` always returns the card it was made with, which is enough for
most agents. The [quickstart](../quickstart/agent/start-the-server.md) uses it.
For a card that changes while the server runs, implement the trait. This one
serves the latest card sent on a channel:

```rust title="examples/src/quickstart/auth_server.rs"
--8<-- "examples/src/quickstart/auth_server.rs:live-card"
```

Any part of the program can then change the card. Here, a task does it after 30
seconds:

```rust title="examples/src/quickstart/auth_server.rs"
--8<-- "examples/src/quickstart/auth_server.rs:update-card"
```

Change `version` whenever you change the card. The response's `ETag` is made from
the version, so without that a cache takes the new card for the old one. Clients
may also keep a card for five minutes (`Cache-Control: max-age=300`), so they do
not see a change at once.

## Authentication

A [`RequestAuthorizer`](https://docs.rs/a2a-server-lf/latest/a2a_server/handler/trait.RequestAuthorizer.html)
decides whether a request may proceed. `DefaultRequestHandler` calls it in every
method, on every binding, before it does any work. Only the check for extensions
that the card marks as required runs earlier. A function with the right arguments
is enough:

```rust title="examples/src/quickstart/auth_server.rs"
--8<-- "examples/src/quickstart/auth_server.rs:authorize"
```

- [`ServiceParams`](https://docs.rs/a2a-server-lf/latest/a2a_server/middleware/type.ServiceParams.html)
  holds the HTTP headers or the gRPC metadata of the request, with names in lower
  case and a list of values for each.
- `task_id` is the task the request names, so that you can check that it belongs
  to the caller. It is `None` when the request names no task, as in `ListTasks`.
  This example has a single caller, so it ignores the argument.

Pass the function to `with_authorizer`:

```rust title="examples/src/quickstart/auth_server.rs"
--8<-- "examples/src/quickstart/auth_server.rs:serve"
```

The executor gets the same parameters in `ctx.service_params`, so it can read who
is calling.

The card tells clients what to send. The handler does not read it, so a scheme in
the card protects nothing without an authorizer:

```rust title="examples/src/quickstart/auth_server.rs"
--8<-- "examples/src/quickstart/auth_server.rs:security"
```

The card itself stays public, so that clients can find out how to authenticate.
Details that only some callers may see go in the extended card. Set it with
[`with_extended_agent_card_resolver`](https://docs.rs/a2a-server-lf/latest/a2a_server/handler/struct.DefaultRequestHandler.html#method.with_extended_agent_card_resolver),
which gets the `ServiceParams` too, and set `capabilities.extended_agent_card` to
`Some(true)`. The authorizer runs before it.

### Try it

Call the agent without a token:

```bash
curl -s http://localhost:9999/jsonrpc \
  -H 'Content-Type: application/json' \
  -H 'A2A-Version: 1.0' \
  -d '{
    "jsonrpc": "2.0",
    "id": 1,
    "method": "SendMessage",
    "params": {
      "message": {
        "messageId": "m1",
        "role": "ROLE_USER",
        "parts": [{"text": "Ada"}]
      }
    }
  }' | jq .
```

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "error": {
    "code": -32600,
    "message": "authentication required",
    "data": [
      {
        "@type": "type.googleapis.com/google.protobuf.Struct",
        "challenge": "Bearer"
      },
      {
        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
        "domain": "a2a-protocol.org",
        "metadata": {
          "timestamp": "2026-12-28T14:28:19.617854277Z"
        },
        "reason": "INVALID_REQUEST"
      }
    ]
  }
}
```

Add `-H 'Authorization: Bearer demo-token'` to the same command and the agent
answers with the greeting.

Over REST this refusal is HTTP 400, and over gRPC `INVALID_ARGUMENT`: no
`A2AError` code maps to 401. To answer 401, check the token in an axum middleware
in front of the router.

The example serves plain HTTP on your own machine. Anywhere else, use HTTPS, or
the token can be read on the way. The
[TLS example](https://github.com/a2aproject/a2a-rs/blob/main/examples/src/helloworld_tls/server.rs)
shows how.

## Tenancy

One agent can serve several tenants, such as the customers of a service. A
request names its tenant in the `tenant` field, and a client learns which value
to send from `tenant` in the card's
[`AgentInterface`](https://docs.rs/a2a-lf/latest/a2a/agent_card/struct.AgentInterface.html).
In REST, the tenant can also be the first part of the path, as in
`/acme/message:send`. If the path and the body name different tenants, the
request is refused with `INVALID_PARAMS`.

The tenant then reaches:

| Where | As |
| --- | --- |
| `AgentExecutor`, both methods | `ctx.tenant` |
| `TaskStore::list` | `req.tenant` |
| `PushConfigStore::save` | `config.tenant` |

The other methods of the two stores get a task or an id, without the tenant.

`DefaultRequestHandler` and `InMemoryTaskStore` do not keep tenants apart: a task
id finds the same task whatever tenant the request names. That is the
application's job. The simplest way is to give each tenant its own handler, with
its own store and authorizer, and to mount each under its own path.

## Errors

[`A2AError`](https://docs.rs/a2a-lf/latest/a2a/errors/struct.A2AError.html) is
the error type of the authorizer, the handler, the executor and the stores. It has
three fields:

- `code`: one of the protocol's codes, listed in
  [`a2a::error_code`](https://docs.rs/a2a-lf/latest/a2a/errors/error_code/index.html).
- `message`: text for a person. The client receives it as it is.
- `details`: data for a program, a list of
  [`TypedDetail`](https://docs.rs/a2a-lf/latest/a2a/errordetails/struct.TypedDetail.html).

Most codes have a constructor, such as `A2AError::invalid_params`, and
`A2AError::new` takes any code. This is the refusal from the authorizer above:

```rust title="examples/src/quickstart/auth_server.rs"
--8<-- "examples/src/quickstart/auth_server.rs:error"
```

`TypedDetail` has a constructor for each kind of detail:

- `from_struct`: any data, as here.
- `bad_request`: the fields of the request that are wrong, and why.
- `error_info`: more metadata for the `ErrorInfo` that every binding sends. That
  one always names the protocol code, so the reason and the domain given here
  are not sent.

The output above shows both: the detail from the example, then the `ErrorInfo`.
[Errors and interop](../reference/errors.md) lists the code, the HTTP status and
the gRPC status for each error.

An error from the executor is different: it ends the task as `Failed`. See
[how the handler drives a task](server.md#how-the-handler-drives-a-task).

## API reference

| Type | Crate | Reference |
| --- | --- | --- |
| `AgentCardProducer`, `StaticAgentCard`, `agent_card_router` | `a2a-server-lf` | [`a2a_server::agent_card`](https://docs.rs/a2a-server-lf/latest/a2a_server/agent_card/index.html) |
| `DefaultRequestHandler`, `RequestAuthorizer` | `a2a-server-lf` | [`a2a_server::handler`](https://docs.rs/a2a-server-lf/latest/a2a_server/handler/index.html) |
| `ServiceParams` | `a2a-server-lf` | [`a2a_server::middleware`](https://docs.rs/a2a-server-lf/latest/a2a_server/middleware/index.html) |
| `AgentCard`, `AgentInterface`, `SecurityScheme` | `a2a-lf` | [`a2a::agent_card`](https://docs.rs/a2a-lf/latest/a2a/agent_card/index.html) |
| `A2AError` | `a2a-lf` | [`a2a::errors`](https://docs.rs/a2a-lf/latest/a2a/errors/index.html) |
| `TypedDetail` | `a2a-lf` | [`a2a::errordetails`](https://docs.rs/a2a-lf/latest/a2a/errordetails/index.html) |
