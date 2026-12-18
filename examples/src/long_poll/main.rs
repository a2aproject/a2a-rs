// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! Waiting for a task to change, and resuming a stream that was cut.
//!
//! Run:
//!   cargo run --bin long-poll --package examples --features unstable-1-1
//! It takes a binding as an optional argument: JSONRPC, HTTP+JSON or GRPC.

use std::time::Duration;

use a2a::*;
use examples_lib::long_poll::{Worker, run};
use examples_lib::scaffold::{connect, serve};

#[tokio::main]
async fn main() -> Result<(), A2AError> {
    let binding = std::env::args()
        .nth(1)
        .unwrap_or_else(|| TRANSPORT_PROTOCOL_JSONRPC.to_string());
    let capabilities = AgentCapabilities::default().with_streaming(true);
    let worker = Worker {
        pace: Duration::from_millis(300),
    };
    let server = serve("Worker", capabilities, worker).await;
    let client = connect(&server.url, &binding).await?;
    run(&client).await?;
    Ok(())
}
