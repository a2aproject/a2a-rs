# A2A Rust SDK

[![CI](https://github.com/a2aproject/a2a-rs/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/a2aproject/a2a-rs/actions/workflows/ci.yml)
[![codecov](https://codecov.io/gh/a2aproject/a2a-rs/branch/main/graph/badge.svg)](https://codecov.io/gh/a2aproject/a2a-rs)
[![crates.io](https://img.shields.io/crates/v/a2a-lf.svg)](https://crates.io/crates/a2a-lf)
[![docs.rs](https://docs.rs/a2a-lf/badge.svg)](https://docs.rs/a2a-lf)
[![License](https://img.shields.io/crates/l/a2a-lf.svg)](https://github.com/a2aproject/a2a-rs/blob/main/LICENSE.md)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/a2aproject/a2a-rs/badge)](https://scorecard.dev/viewer/?uri=github.com/a2aproject/a2a-rs)
[![OpenSSF Best Practices](https://www.bestpractices.dev/projects/14617/badge)](https://www.bestpractices.dev/projects/14617)

`a2a-rs` is a Rust workspace for the A2A v1 protocol. It includes core protocol
types, async client and server libraries, protobuf definitions, and gRPC
bindings for building interoperable A2A agents and clients.

The workspace supports:

- JSON-RPC 2.0 over HTTP
- REST / HTTP+JSON
- gRPC via `tonic`
- SLIMRPC via `slim_bindings`
- Server-Sent Events for streaming responses
- Protobuf-based interop with other SDKs and runtimes

## Workspace

| Crate | Purpose |
| --- | --- |
| `a2a` | Core A2A types, errors, events, JSON-RPC types, and wire-compatible serde behavior |
| `a2a-client` | Async A2A client with transport abstraction and protocol negotiation from agent cards |
| `a2a-server` | Async server framework with REST and JSON-RPC bindings built on `axum` |
| `a2a-pb` | Protobuf schema, generated types, ProtoJSON-capable generated types, and native <-> protobuf conversion helpers |
| `a2a-grpc` | gRPC client and server bindings built on `tonic` |
| `a2a-slimrpc` | SLIMRPC client and server bindings built on `slim_bindings` |
| [`a2acli-transport-slimrpc`](a2acli-transport-slimrpc/README.md) | SLIMRPC transport plugin for the Go `a2a-cli`, built as `a2a-transport-slimrpc` |
| `a2acli` | Standalone A2A client CLI, published as `a2a-cli`, for inspecting agent cards, sending messages, managing tasks, and handling push configs |
| `examples` | Runnable example agents and clients: hello world (JSON-RPC, REST and gRPC) and the quickstart agent |

## Community Projects

Projects built on `a2a-rs`:

| Project | Description |
|---------|-------------|
| [systemprompt-template](https://github.com/systempromptio/systemprompt-template) | Production A2A + MCP governance runtime. Single compiled Rust binary — authenticates, authorises, rate-limits, logs, and costs every AI interaction. Self-hosted, air-gap capable. |

## Documentation

The documentation is at **<https://a2aproject.github.io/a2a-rs/>**.

- [Install](https://a2aproject.github.io/a2a-rs/install/): the crates, the TLS features, Rust versions, `a2acli` and the SLIM RPC plugin for the Go CLI.
- [Agent quickstart](https://a2aproject.github.io/a2a-rs/quickstart/agent/): build and run an agent.
- [Client quickstart](https://a2aproject.github.io/a2a-rs/quickstart/client/): call an agent from Rust.
- [`a2acli` quickstart](https://a2aproject.github.io/a2a-rs/quickstart/a2acli/) and [command reference](https://a2aproject.github.io/a2a-rs/reference/a2acli/).
- API reference: [docs.rs](https://docs.rs/a2a-lf).

## Development

```sh
just build
just test
just lint
just ci
```

Without `just`, use `cargo build` and `cargo test`. See the
[install page](https://a2aproject.github.io/a2a-rs/install/#build-from-a-checkout)
for the Rust version and the other tools you need.

To run the hello world agent, which serves JSON-RPC and REST on port 3000 and
gRPC on port 50051:

```sh
just example
```

This runs `cargo run --bin helloworld-server --package examples`.

To write an HTML coverage report to `target/llvm-cov/html/index.html`, install
`cargo-llvm-cov` once with `cargo install cargo-llvm-cov`, then run
`just coverage`.

## Contributing

See `CONTRIBUTING.md` for contribution guidelines, `SECURITY.md` for security
reporting, and `CODE_OF_CONDUCT.md` for community expectations.

## License

Apache-2.0. See `LICENSE.md`.
