# a2a-server-lf

[crates.io](https://crates.io/crates/a2a-server-lf) · [docs.rs](https://docs.rs/a2a-server-lf)

A server framework for A2A v1 agents. Imported as `a2a_server`. It includes the
JSON-RPC and REST bindings as axum routers.

## Main types

- `AgentExecutor` and `ExecutorContext`: the agent's own logic, which returns a stream of events.
- `RequestHandler`, and `DefaultRequestHandler`, the implementation most agents use. It manages the task lifecycle and calls the executor.
- `TaskStore` and `InMemoryTaskStore`; `PushConfigStore`, `InMemoryPushConfigStore` and `HttpPushSender` for push notifications.
- `jsonrpc_router` and `rest_router`, which serve a `RequestHandler` over the two built-in bindings.
- `AgentCardProducer` and `StaticAgentCard`, which serve the agent card at `WELL_KNOWN_AGENT_CARD_PATH`; `agent_card_root_router` also serves it at each HTTP interface URL.
- Module `middleware` (`CallInterceptor`, `ServiceParams`) and module `pagination`.

The [server guide](../../guides/server.md) walks through these.

## Feature flags

| Feature | Default | What it does |
|---|---|---|
| `rustls-tls` | yes | TLS with `rustls` and its default crypto provider. Enables the `tls` module, which re-exports `rustls` and `axum_server` for serving over HTTPS. |
| `rustls-no-provider` | no | The same, with no crypto provider; the application installs one. |
| `native-tls` | no | Native TLS for the HTTP client that sends push notifications. It does not enable the `tls` module. |
| `unstable-1-1` | no | Adds `DefaultRequestHandler::with_protocol_versions`, which can serve A2A 1.1. Unstable until 1.1 is declared; without it the handler serves 1.0 alone. |
| `fuzzing` | no | Exposes helpers for the fuzz targets. Not meant for applications. |
