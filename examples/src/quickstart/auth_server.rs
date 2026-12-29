// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! The quickstart agent behind a bearer token, with a card that changes while
//! the server runs.
//!
//! Run:
//!   cargo run --bin auth-server --package examples

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use a2a::*;
use a2a_server::agent_card::agent_card_router;
use a2a_server::jsonrpc::jsonrpc_router;
use a2a_server::rest::rest_router;
use a2a_server::{AgentCardProducer, DefaultRequestHandler, InMemoryTaskStore, ServiceParams};
use examples_lib::quickstart::{Greeter, agent_card};
use tokio::sync::watch;

// --8<-- [start:live-card]
/// Serves the latest card sent on the channel.
struct LiveCard(watch::Receiver<AgentCard>);

impl AgentCardProducer for LiveCard {
    fn card(&self) -> AgentCard {
        self.0.borrow().clone()
    }
}
// --8<-- [end:live-card]

// --8<-- [start:security]
/// The greeter's card, which says that every call needs a bearer token.
fn secured_card() -> AgentCard {
    let mut card = agent_card("http://localhost:9999");
    card.security_schemes = Some(HashMap::from([(
        "bearer".to_string(),
        SecurityScheme::HttpAuth(HttpAuthSecurityScheme {
            scheme: "Bearer".to_string(),
            description: None,
            bearer_format: None,
        }),
    )]));
    card.security_requirements = Some(vec![HashMap::from([("bearer".to_string(), vec![])])]);
    card
}
// --8<-- [end:security]

// --8<-- [start:authorize]
/// Stands in for real validation, such as checking a signed token.
const TOKEN: &str = "demo-token";

/// Lets a request through only with the token.
fn authorize(params: &ServiceParams, _task_id: Option<&str>) -> Result<(), A2AError> {
    let token = params
        .get("authorization")
        .and_then(|values| values.first())
        .and_then(|value| value.strip_prefix("Bearer "));
    if token == Some(TOKEN) {
        Ok(())
    } else {
        Err(unauthenticated())
    }
}
// --8<-- [end:authorize]

// --8<-- [start:error]
/// The refusal, with a detail that tells a client how to authenticate.
fn unauthenticated() -> A2AError {
    let challenge = HashMap::from([("challenge".to_string(), "Bearer".into())]);
    A2AError::invalid_request("authentication required")
        .with_details(vec![TypedDetail::from_struct(challenge)])
}
// --8<-- [end:error]

#[tokio::main]
async fn main() {
    // --8<-- [start:serve]
    let handler = Arc::new(
        DefaultRequestHandler::new(Greeter, InMemoryTaskStore::new()).with_authorizer(authorize),
    );
    let (card, latest_card) = watch::channel(secured_card());

    let app = axum::Router::new()
        .nest("/jsonrpc", jsonrpc_router(handler.clone()))
        .nest("/rest", rest_router(handler))
        .merge(agent_card_router(Arc::new(LiveCard(latest_card))));
    // --8<-- [end:serve]

    // --8<-- [start:update-card]
    // Stands in for whatever changes the agent, such as a configuration reload.
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        card.send_modify(|card| {
            card.version = "0.2.0".to_string();
            card.skills[0].examples = Some(vec!["Ada".to_string(), "Grace".to_string()]);
        });
    });
    // --8<-- [end:update-card]

    let listener = tokio::net::TcpListener::bind("127.0.0.1:9999")
        .await
        .unwrap();
    println!("Greeter listening on http://localhost:9999");
    axum::serve(listener, app).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_token_is_let_through() {
        let with = |value: &str| {
            ServiceParams::from([("authorization".to_string(), vec![value.to_string()])])
        };
        assert!(authorize(&with("Bearer demo-token"), None).is_ok());
        assert!(authorize(&with("Bearer other"), None).is_err());
        assert!(authorize(&with("demo-token"), None).is_err());
        assert!(authorize(&ServiceParams::new(), None).is_err());
    }
}
