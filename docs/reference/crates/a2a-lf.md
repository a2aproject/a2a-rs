# a2a-lf

[crates.io](https://crates.io/crates/a2a-lf) · [docs.rs](https://docs.rs/a2a-lf)

The protocol types for A2A v1. Published as `a2a-lf` and imported as `a2a`.
Every other crate in the workspace builds on it.

## Main types

- Messages, tasks and their contents: `Message`, `Part`, `Task`, `TaskState`, `Artifact` (module `types`).
- `AgentCard` and the types it holds (module `agent_card`).
- Streaming events (module `event`).
- `A2AError` and the protocol error codes in `error_code` (module `errors`), and error details (module `errordetails`).
- JSON-RPC request and response models (module `jsonrpc`).

All of them are also re-exported at the crate root.

## Feature flags

| Feature | Default | What it does |
|---|---|---|
| `fuzzing` | no | Derives `arbitrary` for the protocol types, for the fuzz targets. Not meant for applications. |
