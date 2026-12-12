// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Client-written artifacts (A2A 1.1) cross every client transport to the
//! default handler: with a message, alone, and refused from a 1.0 caller.
//! It lives in this crate because it is the one that depends on every
//! transport but SLIMRPC, which serialises the same proto as gRPC.
#![cfg(feature = "unstable-1-1")]

use std::sync::Arc;
use std::time::Duration;

use a2a::*;
use a2a_client::jsonrpc::JsonRpcTransportFactory;
use a2a_client::rest::RestTransportFactory;
use a2a_client::{ServiceParams, Transport, TransportFactory};
use a2a_grpc::{GrpcHandler, GrpcTransport};
use a2a_pb::proto::a2a_service_server::A2aServiceServer;
use a2a_server::jsonrpc::jsonrpc_router;
use a2a_server::rest::rest_router;
use a2a_server::{AgentExecutor, DefaultRequestHandler, ExecutorContext, InMemoryTaskStore};
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;

/// Asks for input, naming the artifacts the request carried.
struct Echo;

impl AgentExecutor for Echo {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let ids: Vec<_> = ctx
            .artifact_updates
            .iter()
            .map(|update| update.artifact.artifact_id.as_str())
            .collect();
        let text = format!("received:{}", ids.join(","));
        let status = TaskStatus::new(TaskState::InputRequired)
            .with_message(Message::new(Role::Agent, vec![Part::text(text)]));
        let update = TaskStatusUpdateEvent::new(ctx.task_id, ctx.context_id, status);
        stream::iter([Ok(StreamResponse::StatusUpdate(update))]).boxed()
    }

    fn cancel(&self, _: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        stream::empty().boxed()
    }
}

fn handler() -> Arc<DefaultRequestHandler> {
    let capabilities = AgentCapabilities::default()
        .with_streaming(true)
        .with_user_artifacts(true);
    let versions = [A2AVersion::V1_0, A2AVersion::V1_1];
    let handler = DefaultRequestHandler::new(Echo, InMemoryTaskStore::new())
        .with_capabilities(capabilities)
        .with_protocol_versions(versions);
    Arc::new(handler)
}

/// One transport of each kind, each to its own handler.
async fn transports() -> Vec<(&'static str, Box<dyn Transport>)> {
    let app = axum::Router::new()
        .nest("/rpc", jsonrpc_router(handler()))
        .nest("/rest", rest_router(handler()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let service = A2aServiceServer::new(GrpcHandler::new(handler()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let grpc = format!("http://{}", listener.local_addr().unwrap());
    let incoming = TcpListenerStream::new(listener);
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(service)
            .serve_with_incoming(incoming)
            .await
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(20)).await;

    let card = AgentCard::new("user artifacts", "test", VERSION.to_string());
    let iface = |url: String, protocol| AgentInterface::new(url, protocol);
    let jsonrpc = JsonRpcTransportFactory::new(None)
        .create(
            &card,
            &iface(format!("{http}/rpc"), TRANSPORT_PROTOCOL_JSONRPC),
        )
        .await
        .unwrap();
    let rest = RestTransportFactory::new(None)
        .create(
            &card,
            &iface(format!("{http}/rest"), TRANSPORT_PROTOCOL_HTTP_JSON),
        )
        .await
        .unwrap();
    let grpc: Box<dyn Transport> = Box::new(GrpcTransport::connect(grpc).await.unwrap());
    vec![("JSON-RPC", jsonrpc), ("REST", rest), ("gRPC", grpc)]
}

fn params(version: &str) -> ServiceParams {
    ServiceParams::from([(SVC_PARAM_VERSION.to_string(), vec![version.to_string()])])
}

/// An update with the ids the server assigns left out.
fn update(artifact_id: &str) -> TaskArtifactUpdateEvent {
    let artifact = Artifact::new(artifact_id, vec![Part::text(artifact_id)]);
    TaskArtifactUpdateEvent::new("", "", artifact)
}

fn task(response: SendMessageResponse) -> Task {
    match response {
        SendMessageResponse::Task(task) => task,
        other => panic!("not a task: {other:?}"),
    }
}

fn status_text(task: &Task) -> Option<&str> {
    task.status.message.as_ref().and_then(Message::text)
}

#[tokio::test]
async fn client_artifacts_cross_every_transport() {
    for (name, transport) in transports().await {
        let v1_1 = params("1.1");
        let message = Message::new(Role::User, vec![Part::text("create")]);
        let request = SendMessageRequest::new(message).with_artifact_updates(vec![update("a")]);
        let created = task(transport.send_message(&v1_1, &request).await.unwrap());
        assert_eq!(status_text(&created), Some("received:a"), "{name}");

        // Artifacts alone, to the task they name.
        let mut alone = update("b");
        alone.task_id = created.id.clone();
        let request = SendMessageRequest::from_artifact_updates(vec![alone]);
        let continued = task(transport.send_message(&v1_1, &request).await.unwrap());
        assert_eq!(continued.id, created.id, "{name}");
        assert_eq!(status_text(&continued), Some("received:b"), "{name}");

        // Streamed with a message: the opening task has the artifact.
        let message = Message::new(Role::User, vec![Part::text("more")]).with_task_id(&created.id);
        let request = SendMessageRequest::new(message).with_artifact_updates(vec![update("c")]);
        let mut events = transport
            .send_streaming_message(&v1_1, &request)
            .await
            .unwrap();
        let Some(Ok(StreamResponse::Task(opening))) = events.next().await else {
            panic!("{name}: no opening task")
        };
        let roles: Vec<_> = opening
            .artifacts
            .iter()
            .flatten()
            .map(|artifact| (artifact.artifact_id.as_str(), artifact.role.clone()))
            .collect();
        let user = Some(Role::User);
        assert_eq!(
            roles,
            [("a", user.clone()), ("b", user.clone()), ("c", user)],
            "{name}"
        );
        // Up to the turn's status: a 1.1 stream then follows the task.
        while let Some(event) = events.next().await {
            if matches!(event, Ok(StreamResponse::StatusUpdate(_))) {
                break;
            }
        }
        drop(events);

        // A 1.0 caller's are refused, as before.
        let message = Message::new(Role::User, vec![Part::text("1.0")]);
        let request = SendMessageRequest::new(message).with_artifact_updates(vec![update("d")]);
        let error = transport
            .send_message(&params("1.0"), &request)
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION, "{name}");
        // Without the message, it is invalid, as it was.
        let mut alone = update("e");
        alone.task_id = created.id.clone();
        let request = SendMessageRequest::from_artifact_updates(vec![alone]);
        let error = transport
            .send_message(&params("1.0"), &request)
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::INVALID_PARAMS, "{name}");
        assert!(
            error.message.contains("message: is required"),
            "{name}: {error:?}"
        );
    }
}
