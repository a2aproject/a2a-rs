# a2a-lf

Core Rust types for the A2A v1 protocol.

This crate is published as `a2a-lf` and imported in Rust as `a2a`.

## What It Provides

- A2A wire-compatible message, task, artifact, and event types
- JSON-RPC request and response models
- Protocol error types and helpers
- Serde implementations aligned with the A2A protocol shape

## Install

```sh
cargo add a2a-lf --rename a2a
```

## Example

```rust
use a2a::{Message, Part, Role};

let message = Message::new(Role::User, vec![Part::text("hello")]);
assert_eq!(message.text(), Some("hello"));
```

The protocol types are `#[non_exhaustive]`, so a field or variant that a
later protocol version adds is not a breaking change. Build a type with its
`new` (or `Default`) and set optional fields with `with_*`; match its enums
with a wildcard arm.

```rust
use a2a::{Task, TaskState, TaskStatus};

let task = Task::new("task-1", "context-1", TaskStatus::new(TaskState::Working))
    .with_metadata(Default::default());
assert!(task.history.is_none());
```

## Workspace

This crate is part of the `a2a-rs` workspace.

- Repository: <https://github.com/a2aproject/a2a-rs>
- Workspace README: <https://github.com/a2aproject/a2a-rs/blob/main/README.md>
