# a2a-pb

[crates.io](https://crates.io/crates/a2a-pb) · [docs.rs](https://docs.rs/a2a-pb)

The protobuf types for A2A v1, generated from `proto/a2a.proto`, and the
conversions between them and the native types of [`a2a-lf`](a2a-lf.md).
Imported as `a2a_pb`. The gRPC and SLIM RPC bindings use it; add it directly
only when you need the protobuf messages yourself. It bundles its own `protoc`.

## Main modules

- `proto`: the generated types, including the gRPC service. Also re-exported at the crate root.
- `protojson`: the same messages with serde implementations that follow the ProtoJSON mapping.
- `pbconv`: conversions between the native types and `proto`.
- `protojson_conv`: conversions between the native types and ProtoJSON values.

## Feature flags

None.
