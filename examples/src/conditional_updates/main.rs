// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! Two reviewers answer one question, and only the first answer goes in.
//!
//! Run:
//!   cargo run --bin conditional-updates --package examples --features unstable-1-1
//! It takes a binding as an optional argument: JSONRPC, HTTP+JSON or GRPC.

// --8<-- [start:main]
use a2a::*;
use examples_lib::conditional_updates::{Approver, run};
use examples_lib::scaffold::{connect, serve};

#[tokio::main]
async fn main() -> Result<(), A2AError> {
    let binding = std::env::args()
        .nth(1)
        .unwrap_or_else(|| TRANSPORT_PROTOCOL_JSONRPC.to_string());
    let capabilities = AgentCapabilities::default().with_streaming(true);
    let server = serve("Approver", capabilities, Approver).await;
    let client = connect(&server.url, &binding).await?;
    run(&client).await?;
    Ok(())
}
// --8<-- [end:main]
