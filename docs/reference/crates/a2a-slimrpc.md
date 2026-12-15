# a2a-slimrpc

[crates.io](https://crates.io/crates/a2a-slimrpc) · [docs.rs](https://docs.rs/a2a-slimrpc)

The SLIM RPC binding for A2A v1, for clients and servers. Imported as
`a2a_slimrpc`. Building it needs CMake; see the [install page](../../install.md).

## Main types

- Client: `SlimRpcTransport`, and `SlimRpcTransportFactory` to register with an `A2AClientFactory`. `parse_slimrpc_target` reads an interface URL as a SLIM peer name.
- Server: `SlimRpcHandler`, which registers the methods of a `RequestHandler` on a SLIM RPC server.

## Feature flags

| Feature | Default | What it does |
|---|---|---|
| `fuzzing` | no | For the fuzz targets. Not meant for applications. |
| `unstable-1-1` | no | Turns on `unstable-1-1` in `a2a-server-lf` and `a2a-client-lf`, so the server can serve A2A 1.1 and the client can speak it. Unstable until 1.1 is declared. |
