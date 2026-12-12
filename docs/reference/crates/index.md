# Crates

The SDK is a Cargo workspace of crates that are published separately and
version independently. Each page below covers what a crate is for, its main
types, and its feature flags. Versions are not listed here: crates.io and
docs.rs show the current one for each crate.

| Crate | Imported as | What it is for |
|---|---|---|
| [`a2a-lf`](a2a-lf.md) | `a2a` | The protocol types. Every other crate builds on it. |
| [`a2a-pb`](a2a-pb.md) | `a2a_pb` | The protobuf messages, and conversions to and from the native types. |
| [`a2a-client-lf`](a2a-client-lf.md) | `a2a_client` | A client, with the JSON-RPC and REST bindings. |
| [`a2a-server-lf`](a2a-server-lf.md) | `a2a_server` | A server framework, with the JSON-RPC and REST bindings. |
| [`a2a-grpc`](a2a-grpc.md) | `a2a_grpc` | The gRPC binding, for a client and a server. |
| [`a2a-slimrpc`](a2a-slimrpc.md) | `a2a_slimrpc` | The SLIM RPC binding, for a client and a server. |
| [`a2a-cli`](a2a-cli.md) | `a2acli` | The `a2acli` command-line client. |
| [`a2acli-transport-slimrpc`](a2acli-transport-slimrpc.md) | (binary) | A SLIM RPC transport plugin for the Go `a2a` CLI. |

## Bindings

Which crate provides each protocol binding, and the type or function to start
from.

| Binding | Client | Server |
|---|---|---|
| JSON-RPC | `a2a-client-lf`: `JsonRpcTransportFactory`, registered by `A2AClientFactory` by default | `a2a-server-lf`: `jsonrpc_router` |
| HTTP+JSON (REST) | `a2a-client-lf`: `RestTransportFactory`, registered by `A2AClientFactory` by default | `a2a-server-lf`: `rest_router` |
| gRPC | `a2a-grpc`: `GrpcTransportFactory` | `a2a-grpc`: `GrpcHandler` |
| SLIM RPC | `a2a-slimrpc`: `SlimRpcTransportFactory` | `a2a-slimrpc`: `SlimRpcHandler` |

The TLS features that several crates share are described once, under
[TLS features](../../install.md#tls-features) on the install page.
