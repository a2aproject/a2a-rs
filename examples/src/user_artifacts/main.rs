// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! A client that writes an artifact, and an agent that reviews it.
//!
//! Run:
//!   cargo run --bin user-artifacts --package examples --features unstable-1-1
//! It takes a binding as an optional argument: JSONRPC, HTTP+JSON or GRPC.

// --8<-- [start:main]
use a2a::*;
use examples_lib::scaffold::{connect, serve};
use examples_lib::user_artifacts::{Reviewer, run};

#[tokio::main]
async fn main() -> Result<(), A2AError> {
    let binding = std::env::args()
        .nth(1)
        .unwrap_or_else(|| TRANSPORT_PROTOCOL_JSONRPC.to_string());
    // The agent takes artifacts from a client only if its card says so.
    let capabilities = AgentCapabilities::default()
        .with_streaming(true)
        .with_user_artifacts(true);
    let server = serve("Reviewer", capabilities, Reviewer).await;
    let client = connect(&server.url, &binding).await?;
    run(&client).await?;
    Ok(())
}
// --8<-- [end:main]
