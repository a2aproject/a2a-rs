// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! A live exchange with the agent of the `admit` example.
//!
//! Run:
//!   cargo run --bin live-messaging --package examples --features unstable-1-1
//! It takes a binding as an optional argument: JSONRPC, HTTP+JSON or GRPC.

use std::time::Duration;

use a2a::*;
use examples_lib::admit::Researcher;
use examples_lib::live_messaging::run;
use examples_lib::scaffold::{connect, serve};

#[tokio::main]
async fn main() -> Result<(), A2AError> {
    let binding = std::env::args()
        .nth(1)
        .unwrap_or_else(|| TRANSPORT_PROTOCOL_GRPC.to_string());
    let capabilities = AgentCapabilities::default().with_streaming(true);
    let researcher = Researcher {
        quiet: Duration::from_millis(500),
    };
    let server = serve("Researcher", capabilities, researcher).await;
    let client = connect(&server.url, &binding).await?;
    run(&client).await?;
    Ok(())
}
