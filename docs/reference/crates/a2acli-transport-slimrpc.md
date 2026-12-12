# a2acli-transport-slimrpc

[crates.io](https://crates.io/crates/a2acli-transport-slimrpc)

Builds the `a2a-transport-slimrpc` executable, a SLIM RPC transport plugin for
the [Go A2A CLI](https://github.com/a2aproject/a2a-cli). It is separate from the
Rust `a2acli`: install it on `PATH` to send requests over SLIM RPC from the Go
CLI's `a2a` command. It wraps [`a2a-slimrpc`](a2a-slimrpc.md).

## Feature flags

| Feature | Default | What it does |
|---|---|---|
| `rustls-tls` | yes | TLS with `rustls` for the plugin's local gRPC proxy. |
