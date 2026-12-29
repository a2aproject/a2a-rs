// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! The quickstart agent with push notifications, and a webhook that prints
//! what it receives.
//!
//! Run:
//!   cargo run --bin push-server --package examples

use std::sync::Arc;

use a2a_server::agent_card::agent_card_router;
use a2a_server::jsonrpc::jsonrpc_router;
use a2a_server::rest::rest_router;
use a2a_server::{
    DefaultRequestHandler, HttpPushSender, HttpPushSenderConfig, InMemoryPushConfigStore,
    InMemoryTaskStore, StaticAgentCard,
};
use axum::http::{HeaderMap, StatusCode};
use examples_lib::quickstart::{Greeter, agent_card};

// --8<-- [start:handler]
/// The greeter, with a store for the webhooks and a sender that calls them.
fn handler(sender: HttpPushSender) -> DefaultRequestHandler {
    DefaultRequestHandler::new(Greeter, InMemoryTaskStore::new())
        .with_push_notifications(InMemoryPushConfigStore::new(), sender)
}
// --8<-- [end:handler]

// --8<-- [start:webhook]
/// The token the client registers with its webhook.
const WEBHOOK_TOKEN: &str = "greeter-webhook";

/// Prints each event that carries the token.
async fn webhook(headers: HeaderMap, event: String) -> StatusCode {
    if headers
        .get("A2A-Notification-Token")
        .is_none_or(|token| token != WEBHOOK_TOKEN)
    {
        return StatusCode::UNAUTHORIZED;
    }
    println!("{event}");
    StatusCode::OK
}
// --8<-- [end:webhook]

#[tokio::main]
async fn main() {
    // --8<-- [start:local-sender]
    // For this example only: the webhook is on localhost, which the sender
    // refuses unless the guard is off.
    let sender = HttpPushSender::new(Some(HttpPushSenderConfig {
        validate_urls: false,
        ..Default::default()
    }));
    // --8<-- [end:local-sender]
    let handler = Arc::new(handler(sender));

    // --8<-- [start:card]
    let mut card = agent_card("http://localhost:9999");
    card.capabilities.push_notifications = Some(true);
    // --8<-- [end:card]

    let app = axum::Router::new()
        .nest("/jsonrpc", jsonrpc_router(handler.clone()))
        .nest("/rest", rest_router(handler))
        .merge(agent_card_router(Arc::new(StaticAgentCard::new(card))))
        .route("/webhook", axum::routing::post(webhook));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:9999")
        .await
        .unwrap();
    println!("Greeter listening on http://localhost:9999");
    axum::serve(listener, app).await.unwrap();
}
