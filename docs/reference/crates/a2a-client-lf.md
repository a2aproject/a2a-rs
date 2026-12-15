# a2a-client-lf

[crates.io](https://crates.io/crates/a2a-client-lf) · [docs.rs](https://docs.rs/a2a-client-lf)

An async client for A2A v1 agents. Imported as `a2a_client`. It includes the
JSON-RPC and REST bindings.

## Main types

- `A2AClientFactory` turns an `AgentCard` into a client, picking the first of the card's interfaces whose binding it supports. JSON-RPC and REST are registered unless `no_defaults` is called; register `GrpcTransportFactory` or `SlimRpcTransportFactory` to add the other bindings.
- `A2AClient` sends messages, streams responses, and manages tasks and push notification configs over any `Transport`.
- `Transport` and `TransportFactory`, the extension points a binding implements, with `JsonRpcTransport` and `RestTransport` for the two built-in bindings.
- `default_reqwest_client` builds an HTTP client whose TLS matches the selected feature.
- Modules `auth` and `middleware` for credentials and request interceptors.

## Feature flags

| Feature | Default | What it does |
|---|---|---|
| `rustls-tls` | yes | TLS with `rustls` and its default crypto provider. Also re-exports `rustls`. |
| `rustls-no-provider` | no | TLS with `rustls` and no crypto provider; the application installs one. Also re-exports `rustls`. |
| `native-tls` | no | TLS with the platform's native stack. |
| `unstable-1-1` | no | Speaks A2A 1.1: the client picks the newest version an interface declares, and gains `wait_for_change`, `subscribe_resuming`, `RetryPolicy` and the factory's `minimum_version` and `maximum_version`. Unstable until 1.1 is declared; without it the client speaks 1.0. |
| `fuzzing` | no | Exposes helpers for the fuzz targets. Not meant for applications. |

See [TLS features](../../install.md#tls-features) for how to switch between them.
