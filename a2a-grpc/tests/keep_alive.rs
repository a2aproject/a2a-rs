// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! A connection that goes silent with a stream open, as a NAT that drops its
//! state does: a PING notices it, and the default, with no PING, does not.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use a2a::*;
use a2a_client::A2AClient;
use a2a_grpc::{GrpcHandler, GrpcTransport, KeepAlive};
use a2a_pb::proto::a2a_service_server::A2aServiceServer;
use a2a_server::{AgentExecutor, DefaultRequestHandler, ExecutorContext, InMemoryTaskStore};
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_stream::wrappers::TcpListenerStream;

/// A task that asks for input, and so stays open to subscribe to.
struct Asks;

impl AgentExecutor for Asks {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let status = TaskStatus::new(TaskState::InputRequired);
        let update = TaskStatusUpdateEvent::new(ctx.task_id, ctx.context_id, status);
        stream::iter([Ok(StreamResponse::StatusUpdate(update))]).boxed()
    }

    fn cancel(&self, _: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        stream::empty().boxed()
    }
}

async fn server() -> SocketAddr {
    let handler = DefaultRequestHandler::new(Asks, InMemoryTaskStore::new());
    let service = A2aServiceServer::new(GrpcHandler::new(Arc::new(handler)));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let incoming = TcpListenerStream::new(listener);
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(service)
            .serve_with_incoming(incoming)
            .await
            .unwrap()
    });
    address
}

/// Forwards bytes until `silent` is set, then reads and drops them: the
/// sockets stay open, and nothing is answered.
async fn forward(mut from: OwnedReadHalf, mut to: OwnedWriteHalf, silent: Arc<AtomicBool>) {
    let mut buffer = [0u8; 8192];
    loop {
        let n = match from.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        if !silent.load(Ordering::SeqCst) && to.write_all(&buffer[..n]).await.is_err() {
            return;
        }
    }
}

/// A TCP proxy to `target`, and the switch that makes it go silent.
async fn proxy(target: SocketAddr) -> (String, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let silent = Arc::new(AtomicBool::new(false));
    let switch = silent.clone();
    tokio::spawn(async move {
        loop {
            let (client, _) = listener.accept().await.unwrap();
            let server = TcpStream::connect(target).await.unwrap();
            let (client_read, client_write) = client.into_split();
            let (server_read, server_write) = server.into_split();
            tokio::spawn(forward(client_read, server_write, switch.clone()));
            tokio::spawn(forward(server_read, client_write, switch.clone()));
        }
    });
    (url, silent)
}

/// Subscribes to a task through a proxy that then goes silent, and returns
/// the next item of the stream within `wait`.
async fn next_after_silence(
    keep_alive: KeepAlive,
    wait: Duration,
) -> Result<Option<Result<StreamResponse, A2AError>>, tokio::time::error::Elapsed> {
    let (url, silent) = proxy(server().await).await;
    let transport = GrpcTransport::connect_with(url, keep_alive).await.unwrap();
    let client = A2AClient::new(transport);
    let message = Message::new(Role::User, vec![Part::text("ask")]);
    let sent = client
        .send_message(&SendMessageRequest::new(message))
        .await
        .unwrap();
    let SendMessageResponse::Task(task) = sent else {
        panic!("not a task");
    };
    let mut events = client
        .subscribe_to_task(&SubscribeToTaskRequest::new(&task.id))
        .await
        .unwrap();
    let first = timeout(Duration::from_secs(10), events.next())
        .await
        .unwrap();
    assert!(matches!(first, Some(Ok(_))), "{first:?}");

    silent.store(true, Ordering::SeqCst);
    timeout(wait, events.next()).await
}

/// A PING that nobody answers drops the connection, and the stream ends.
#[tokio::test]
async fn a_ping_ends_a_stream_on_a_connection_gone_silent() {
    let keep_alive = KeepAlive::default()
        .with_ping_interval(Duration::from_millis(100))
        .with_ping_timeout(Duration::from_millis(200));
    let next = next_after_silence(keep_alive, Duration::from_secs(10)).await;
    let next = next.expect("the stream stays open");
    assert!(matches!(next, Some(Err(_)) | None), "{next:?}");
}

/// The default sends no PING, so the same silence goes unnoticed.
#[tokio::test]
async fn the_default_sends_no_ping() {
    let next = next_after_silence(KeepAlive::default(), Duration::from_millis(1500)).await;
    assert!(next.is_err(), "the stream ended: {next:?}");
}
