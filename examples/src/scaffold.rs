// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! What the A2A 1.1 examples share: serving an agent on every binding at once,
//! and connecting to it as a 1.1 client.

// --8<-- [start:imports]
use std::sync::Arc;

use a2a::*;
use a2a_client::agent_card::AgentCardResolver;
use a2a_client::{A2AClient, A2AClientFactory, CancellationToken, Transport};
use a2a_grpc::{GrpcHandler, GrpcTransportFactory};
use a2a_pb::proto::a2a_service_server::A2aServiceServer;
use a2a_server::agent_card::agent_card_router;
use a2a_server::jsonrpc::jsonrpc_router;
use a2a_server::rest::rest_router;
use a2a_server::{AgentExecutor, DefaultRequestHandler, InMemoryTaskStore, StaticAgentCard};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::TcpListenerStream;
// --8<-- [end:imports]

/// The bindings the examples serve.
pub const BINDINGS: [&str; 3] = [
    TRANSPORT_PROTOCOL_JSONRPC,
    TRANSPORT_PROTOCOL_HTTP_JSON,
    TRANSPORT_PROTOCOL_GRPC,
];

/// A running agent. Dropping it stops the servers.
pub struct Server {
    /// Where the agent card is served, and the HTTP bindings are mounted.
    pub url: String,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Serves `executor` over JSON-RPC, REST and gRPC, each on a free local port.
pub async fn serve(
    name: &str,
    capabilities: AgentCapabilities,
    executor: impl AgentExecutor,
) -> Server {
    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let grpc = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", http.local_addr().unwrap());
    let grpc_url = format!("http://{}", grpc.local_addr().unwrap());

    // --8<-- [start:card]
    // Each interface declares the version it speaks. A client that speaks 1.1
    // picks it up from here.
    let one_one = A2AVersion::V1_1.as_str();
    let card = AgentCard::new(name, "An example of A2A 1.1.", "0.1.0")
        .with_capabilities(capabilities.clone())
        .with_default_input_modes(vec!["text/plain".to_string()])
        .with_default_output_modes(vec!["text/plain".to_string()])
        .with_skills(vec![AgentSkill::new(
            "example",
            name,
            "Shows a feature of A2A 1.1.",
            vec!["example".to_string()],
        )])
        .with_supported_interfaces(vec![
            AgentInterface::new(format!("{url}/jsonrpc"), TRANSPORT_PROTOCOL_JSONRPC)
                .with_protocol_version(one_one),
            AgentInterface::new(format!("{url}/rest"), TRANSPORT_PROTOCOL_HTTP_JSON)
                .with_protocol_version(one_one),
            AgentInterface::new(grpc_url, TRANSPORT_PROTOCOL_GRPC).with_protocol_version(one_one),
        ]);
    // --8<-- [end:card]

    // --8<-- [start:handler]
    // The handler serves 1.0 alone unless it is told otherwise. Its
    // capabilities are what it enforces, so they are the card's.
    let handler = Arc::new(
        DefaultRequestHandler::new(executor, InMemoryTaskStore::new())
            .with_capabilities(capabilities)
            .with_protocol_versions([A2AVersion::V1_0, A2AVersion::V1_1]),
    );
    // --8<-- [end:handler]

    let app = axum::Router::new()
        .nest("/jsonrpc", jsonrpc_router(handler.clone()))
        .nest("/rest", rest_router(handler.clone()))
        .merge(agent_card_router(Arc::new(StaticAgentCard::new(card))));
    let service = A2aServiceServer::new(GrpcHandler::new(handler));
    let tasks = vec![
        tokio::spawn(async move { axum::serve(http, app).await.unwrap() }),
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(TcpListenerStream::new(grpc))
                .await
                .unwrap()
        }),
    ];
    Server { url, tasks }
}

// --8<-- [start:connect]
/// A client for one binding of the agent at `url`, speaking the version the
/// agent's card declares for it.
pub async fn connect(url: &str, binding: &str) -> Result<A2AClient<Box<dyn Transport>>, A2AError> {
    let card = AgentCardResolver::new(None).resolve(url).await?;
    A2AClientFactory::builder()
        .register(Arc::new(GrpcTransportFactory::new()))
        .preferred_bindings(vec![binding.to_string()])
        // Without this, a card that lists 1.0 only gives a 1.0 client.
        .minimum_version(A2AVersion::V1_1)
        .build()
        .create_from_card(&card)
        .await
}
// --8<-- [end:connect]

/// A message from the user, with one text part.
pub fn user_message(text: &str) -> Message {
    Message::new(Role::User, vec![Part::text(text)])
}

// --8<-- [start:status]
/// A status update for the task, with an optional message from the agent.
pub fn status(
    (task_id, context_id): &(TaskId, String),
    state: TaskState,
    text: Option<&str>,
) -> StreamResponse {
    let mut status = TaskStatus::new(state);
    status.message = text.map(|text| Message::new(Role::Agent, vec![Part::text(text)]));
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(task_id, context_id, status))
}
// --8<-- [end:status]

/// Waits for `task` to end, with a long-poll for each change, and returns it.
pub async fn finished(client: &A2AClient<impl Transport>, task: &Task) -> Result<Task, A2AError> {
    let cancel = CancellationToken::new();
    let mut task = task.clone();
    while !task.status.state.is_terminal() {
        let changed = client
            .wait_for_change(&task.id, task.generation, &cancel)
            .await?;
        task = changed.ok_or_else(|| A2AError::internal("the wait was cancelled"))?;
    }
    Ok(task)
}
