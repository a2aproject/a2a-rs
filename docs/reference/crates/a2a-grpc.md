# a2a-grpc

[crates.io](https://crates.io/crates/a2a-grpc) · [docs.rs](https://docs.rs/a2a-grpc)

The gRPC binding for A2A v1, for clients and servers, built on tonic and the
types in [`a2a-pb`](a2a-pb.md). Imported as `a2a_grpc`.

## Main types

- Client: `GrpcTransport`, and `GrpcTransportFactory` to register with an `A2AClientFactory`. `KeepAlive` sets how a connection that went silent is noticed.
- Server: `GrpcHandler`, which adapts any `RequestHandler` to the generated tonic service.

## Feature flags

| Feature | Default | What it does |
|---|---|---|
| `rustls-tls` | yes | TLS with `rustls` and its default crypto provider, for both the client and the server. Turns on `rustls-tls` in `a2a-client-lf` and `a2a-server-lf`. Also re-exports `rustls`. |
| `rustls-no-provider` | no | The same, with no crypto provider; the application installs one. |
| `native-tls` | no | Turns on `native-tls` in `a2a-client-lf` and `a2a-server-lf`. |
| `unstable-1-1` | no | Turns on `unstable-1-1` in `a2a-server-lf` and `a2a-client-lf`, so the server can serve A2A 1.1 and the client can speak it. Unstable until 1.1 is declared. |
