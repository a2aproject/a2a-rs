// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! Run against quickstart-server with cargo run -p examples --bin reconnect-client.

// --8<-- [start:imports]
use std::sync::Arc;

use a2a::event::StreamResponse;
use a2a::*;
use a2a_client::agent_card::AgentCardResolver;
use a2a_client::auth::AuthInterceptor;
use a2a_client::middleware::CallInterceptor;
use a2a_client::{A2AClientFactory, ServiceParams};
use async_trait::async_trait;
use futures::StreamExt;
// --8<-- [end:imports]

// --8<-- [start:interceptor]
struct ClientName;

#[async_trait]
impl CallInterceptor for ClientName {
    async fn before(&self, method: &str, params: &mut ServiceParams) -> Result<(), A2AError> {
        println!("Calling {method}");
        params.insert("X-Client-Name".into(), vec!["greeter-example".into()]);
        Ok(())
    }
}
// --8<-- [end:interceptor]

#[tokio::main]
async fn main() -> Result<(), A2AError> {
    // --8<-- [start:connect]
    let card = AgentCardResolver::new(None)
        .resolve("http://localhost:9999")
        .await?;
    // The local greeter ignores these example credentials.
    let auth = if std::env::args().any(|arg| arg == "--api-key") {
        AuthInterceptor::custom("X-Api-Key", "example-key")
    } else {
        AuthInterceptor::bearer("example-token")
    };
    let (client, interface) = A2AClientFactory::builder()
        .preferred_bindings(vec![TRANSPORT_PROTOCOL_HTTP_JSON.into()])
        .with_interceptor(Arc::new(auth))
        .with_interceptor(Arc::new(ClientName))
        .build()
        .create_from_card_with_interface(&card)
        .await?;
    println!("Using {}", interface.protocol_binding);
    // --8<-- [end:connect]

    // --8<-- [start:send]
    let request = |name: &str| SendMessageRequest {
        message: Message::new(Role::User, vec![Part::text(name)]),
        configuration: None,
        metadata: None,
        tenant: None,
    };
    match client.send_message(&request("Ada")).await? {
        SendMessageResponse::Message(message) => println!("{}", message.text().unwrap_or_default()),
        SendMessageResponse::Task(task) => println!("{}: {:?}", task.id, task.status.state),
    }
    // --8<-- [end:send]

    // --8<-- [start:stream]
    let mut events = client.send_streaming_message(&request("Grace")).await?;
    let id = match events.next().await.transpose()? {
        Some(StreamResponse::Task(task)) => task.id,
        Some(StreamResponse::Message(message)) => {
            println!("{}", message.text().unwrap_or_default());
            return Ok(());
        }
        _ => return Err(A2AError::invalid_agent_response()),
    };
    println!("Disconnecting from {id}");
    drop(events);
    // --8<-- [end:stream]

    // --8<-- [start:recover]
    let lookup = GetTaskRequest {
        id: id.clone(),
        history_length: None,
        tenant: None,
    };
    let mut task = client.get_task(&lookup).await?;
    if !task.status.state.is_terminal() {
        let subscription = SubscribeToTaskRequest { id, tenant: None };
        let subscribe_error = match client.subscribe_to_task(&subscription).await {
            Ok(mut updates) => {
                while let Some(event) = updates.next().await {
                    if let StreamResponse::StatusUpdate(update) = event? {
                        println!("Update: {:?}", update.status.state);
                    }
                }
                None
            }
            Err(err) if err.code == error_code::UNSUPPORTED_OPERATION => {
                // The task may have finished between the read and the subscription.
                Some(err)
            }
            Err(err) => return Err(err),
        };
        task = client.get_task(&lookup).await?;
        if let (Some(err), false) = (subscribe_error, task.status.state.is_terminal()) {
            return Err(err);
        }
    }
    println!("{}: {:?}", task.id, task.status.state);
    // --8<-- [end:recover]
    Ok(())
}
