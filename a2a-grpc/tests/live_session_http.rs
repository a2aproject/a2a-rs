// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! The client's session of a `SendLiveMessage` exchange on JSON-RPC and REST
//! (A2A 1.1, §5.9), on a socket against a real server: what a caller sees of
//! the downlink, of its requests, and of the end of the exchange. The calls
//! themselves are in `live_message_http.rs`; gRPC is in `live_message.rs`.
#![cfg(feature = "unstable-1-1")]

use std::sync::Arc;
use std::time::Duration;

use a2a::*;
use a2a_client::jsonrpc::JsonRpcTransport;
use a2a_client::rest::RestTransport;
use a2a_client::{A2AClient, LiveSession, Transport};
use a2a_server::jsonrpc::jsonrpc_router;
use a2a_server::rest::rest_router;
use a2a_server::{
    Admission, AgentExecutor, CallContext, DefaultRequestHandler, Delivery, ExecutorContext,
    InMemoryTaskStore, InputView, RequestHandler,
};
use futures::stream::{self, BoxStream};
use futures::{FutureExt, StreamExt};
use tokio::net::TcpListener;
use tokio::time::{sleep, timeout};

/// Works, answers each message after the first with `echo:<n>`, and completes
/// on `done`.
struct Echo;

impl AgentExecutor for Echo {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let state = (ctx.inputs, (ctx.task_id, ctx.context_id), 0u32, false);
        stream::unfold(state, |(mut inputs, ids, count, started)| async move {
            let update = |state, text: Option<String>| {
                let mut status = TaskStatus::new(state);
                status.message = text.map(|text| Message::new(Role::Agent, vec![Part::text(text)]));
                let update = TaskStatusUpdateEvent::new(&ids.0, &ids.1, status);
                Ok(StreamResponse::StatusUpdate(update))
            };
            if !started {
                let event = update(TaskState::Working, None);
                return Some((event, (inputs, ids, count, true)));
            }
            let input = inputs.recv().await?;
            if input.message.as_ref().and_then(Message::text) == Some("done") {
                let event = update(TaskState::Completed, None);
                return Some((event, (inputs, ids, count, true)));
            }
            let event = update(TaskState::Working, Some(format!("echo:{}", count + 1)));
            Some((event, (inputs, ids, count + 1, true)))
        })
        .boxed()
    }

    fn cancel(&self, _: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        stream::empty().boxed()
    }

    fn admit(&self, _: &InputView<'_>) -> Admission {
        Admission::Accept(Delivery::Live)
    }
}

#[derive(Clone, Copy, Debug)]
enum Binding {
    JsonRpc,
    Rest,
}

const BINDINGS: [Binding; 2] = [Binding::JsonRpc, Binding::Rest];

/// One handler behind both bindings, on a socket.
struct Server {
    handler: Arc<DefaultRequestHandler>,
    url: String,
}

impl Server {
    async fn start() -> Server {
        let capabilities = AgentCapabilities::default().with_streaming(true);
        let handler = DefaultRequestHandler::new(Echo, InMemoryTaskStore::new())
            .with_capabilities(capabilities)
            .with_protocol_versions([A2AVersion::V1_0, A2AVersion::V1_1]);
        let handler = Arc::new(handler);
        let app = axum::Router::new()
            .nest("/rpc", jsonrpc_router(handler.clone()))
            .nest("/rest", rest_router(handler.clone()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Server { handler, url }
    }

    fn client(&self, binding: Binding) -> A2AClient<Box<dyn Transport>> {
        let http = a2a_client::default_reqwest_client(None).unwrap();
        let transport: Box<dyn Transport> = match binding {
            Binding::JsonRpc => Box::new(JsonRpcTransport::new(http, format!("{}/rpc", self.url))),
            Binding::Rest => Box::new(RestTransport::new(http, format!("{}/rest", self.url))),
        };
        A2AClient::new(transport).with_version(A2AVersion::V1_1)
    }

    /// The ids of the messages of `task_id` that start with `prefix`, in the
    /// order the task applied them.
    async fn applied(&self, task_id: &str, prefix: &str) -> Vec<String> {
        let ctx = CallContext::default().with_version(A2AVersion::V1_1);
        let request = GetTaskRequest::new(task_id);
        let task = self.handler.get_task(&ctx, request).await.unwrap();
        let history = task.history.unwrap_or_default();
        let user = history.iter().filter(|m| m.role == Role::User);
        let ids = user.map(|m| m.message_id.as_str());
        ids.filter(|id| id.starts_with(prefix))
            .map(str::to_owned)
            .collect()
    }
}

fn say(text: &str, task_id: Option<&str>) -> StreamRequest {
    let message = Message::new(Role::User, vec![Part::text(text)]).with_message_id(text);
    let mut message = message;
    message.task_id = task_id.map(str::to_owned);
    let request = SendMessageRequest::new(message);
    StreamRequest::new(StreamRequestPayload::Request(request))
}

fn said(event: &StreamResponse) -> Option<&str> {
    match event {
        StreamResponse::StatusUpdate(update) => update.status.message.as_ref()?.text(),
        _ => None,
    }
}

/// The next item of the session, which the test waits for.
async fn next(session: &mut LiveSession) -> Result<StreamResponse, A2AError> {
    let item = timeout(Duration::from_secs(30), session.next()).await;
    item.expect("timed out").expect("the downlink ended")
}

/// A session opened with a message that names no task, at its first `Task`.
async fn open(server: &Server, binding: Binding) -> (LiveSession, Task) {
    let client = server.client(binding);
    let mut session = client.send_live_message(&say("hello", None)).await.unwrap();
    let StreamResponse::Task(task) = next(&mut session).await.unwrap() else {
        panic!("no task first");
    };
    (session, task)
}

/// Reads the downlink to its end, and what it said.
async fn read_to_the_end(session: &mut LiveSession) -> Vec<Result<StreamResponse, A2AError>> {
    let mut items = vec![];
    loop {
        match timeout(Duration::from_secs(30), session.next()).await {
            Ok(Some(item)) => items.push(item),
            Ok(None) => return items,
            Err(_) => panic!("the downlink did not end: {items:?}"),
        }
    }
}

fn echo_number(item: &Result<StreamResponse, A2AError>) -> Option<usize> {
    let text = said(item.as_ref().ok()?)?;
    text.strip_prefix("echo:")?.parse().ok()
}

/// Sends `request`, and reads what the downlink has while the send has to
/// wait: a caller that sends faster than it reads is slowed, not cut off.
async fn send_reading(
    session: &mut LiveSession,
    request: StreamRequest,
    read: &mut Vec<Result<StreamResponse, A2AError>>,
) {
    loop {
        let sent = session.send(request.clone());
        match timeout(Duration::from_millis(200), sent).await {
            Ok(sent) => return sent.unwrap(),
            Err(_) => {
                read.push(next(session).await);
                while let Some(Some(item)) = session.next().now_or_never() {
                    read.push(item);
                }
            }
        }
    }
}

/// A caller that sends faster than it reads is slowed, not cut off: it
/// reads only when a send has waited, and every echo still arrives, with no
/// error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sender_that_outpaces_its_reads_is_slowed_not_cut_off() {
    let server = Server::start().await;
    let big = "x".repeat(4 * 1024);
    for binding in BINDINGS {
        let (mut session, _) = open(&server, binding).await;
        let mut items = vec![];
        for i in 1..=100 {
            let request = say(&format!("{big}{i}"), None);
            send_reading(&mut session, request, &mut items).await;
        }
        send_reading(&mut session, say("done", None), &mut items).await;
        items.extend(read_to_the_end(&mut session).await);
        let echoes: Vec<_> = items.iter().filter_map(echo_number).collect();
        assert_eq!(echoes, (1..=100).collect::<Vec<_>>(), "{binding:?}");
        assert!(items.iter().all(Result::is_ok), "{binding:?}: {items:?}");
    }
}

/// A request sent after the downlink ended fails at once, as on gRPC, and is
/// not sent: it is not answered with a failure of the whole call that nobody
/// reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_after_the_downlink_ended_fails_and_is_not_sent() {
    let server = Server::start().await;
    for binding in BINDINGS {
        let (mut session, task) = open(&server, binding).await;
        session.send(say("done", None)).await.unwrap();
        let items = read_to_the_end(&mut session).await;
        assert!(items.iter().all(Result::is_ok), "{binding:?}: {items:?}");

        let late = session.send(say("late", None)).await;
        let error = late.unwrap_err();
        assert_eq!(error.code, error_code::INVALID_REQUEST, "{binding:?}");
        sleep(Duration::from_millis(200)).await;
        assert!(server.applied(&task.id, "late").await.is_empty());
        assert!(session.next().await.is_none());
    }
}

/// Dropping the session cancels it: the requests behind the one in flight
/// are not sent, and the task does not apply them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_session_cancels_the_requests_behind_the_one_in_flight() {
    let server = Server::start().await;
    for binding in BINDINGS {
        let (session, task) = open(&server, binding).await;
        for i in 0..8 {
            session.send(say(&format!("q{i}"), None)).await.unwrap();
        }
        drop(session);
        sleep(Duration::from_millis(500)).await;
        let applied = server.applied(&task.id, "q").await;
        assert!(applied.len() < 8, "{binding:?}: {applied:?}");
    }
}

/// `send` does not wait for the caller to read the task: the session reads
/// the downlink, so the seventeenth request of a caller that has not read
/// anything goes out as the first did, and every echo is there to read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_does_not_wait_for_the_task_to_be_read() {
    let server = Server::start().await;
    for binding in BINDINGS {
        let client = server.client(binding);
        let mut session = client.send_live_message(&say("hello", None)).await.unwrap();
        for i in 1..=24 {
            let sent = session.send(say(&format!("p{i}"), None));
            let sent = timeout(Duration::from_secs(10), sent).await;
            sent.unwrap_or_else(|_| panic!("{binding:?}: send {i} waited for ever"))
                .unwrap();
        }
        session.send(say("done", None)).await.unwrap();
        let items = read_to_the_end(&mut session).await;
        let task = matches!(items[0], Ok(StreamResponse::Task(_)));
        assert!(task, "{binding:?}: {:?}", items[0]);
        let echoes: Vec<_> = items.iter().filter_map(echo_number).collect();
        assert_eq!(echoes, (1..=24).collect::<Vec<_>>(), "{binding:?}");
    }
}

/// Later requests reach the task in the order they were sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_reach_the_task_in_the_order_they_were_sent() {
    let server = Server::start().await;
    for binding in BINDINGS {
        let (mut session, task) = open(&server, binding).await;
        let ids: Vec<String> = (0..20).map(|i| format!("o{i:02}")).collect();
        for id in &ids {
            session.send(say(id, None)).await.unwrap();
        }
        session.send(say("done", None)).await.unwrap();
        read_to_the_end(&mut session).await;
        assert_eq!(server.applied(&task.id, "o").await, ids, "{binding:?}");
    }
}

/// A first request with no message is input, as the server decides it: with
/// no task to name, it is rejected, and the rejection is the whole session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_request_with_no_message_and_no_task_is_rejected() {
    let server = Server::start().await;
    for binding in BINDINGS {
        let artifact = Artifact::new("a", vec![Part::text("x")]);
        let update = TaskArtifactUpdateEvent::new("", "c", artifact);
        let request = SendMessageRequest::from_artifact_updates(vec![update]);
        let first = StreamRequest::new(StreamRequestPayload::Request(request));
        let client = server.client(binding);
        let mut session = client.send_live_message(&first).await.unwrap();
        let items = read_to_the_end(&mut session).await;
        let [Ok(StreamResponse::Error(rejected))] = &items[..] else {
            panic!("{binding:?}: {items:?}");
        };
        assert_eq!(rejected.code, "INVALID_ARGUMENT", "{binding:?}");
    }
}

/// An empty task id names no task, as it does on the wire: the message opens
/// a downlink, and its task is the one created.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_with_an_empty_task_id_names_no_task() {
    let server = Server::start().await;
    for binding in BINDINGS {
        let client = server.client(binding);
        let mut session = client
            .send_live_message(&say("hello", Some("")))
            .await
            .unwrap();
        let StreamResponse::Task(task) = next(&mut session).await.unwrap() else {
            panic!("{binding:?}: no task first");
        };
        assert!(!task.id.is_empty());
        session.send(say("one", Some(""))).await.unwrap();
        let echoed = loop {
            if let Some(echoed) = said(&next(&mut session).await.unwrap()) {
                break echoed.to_owned();
            }
        };
        assert_eq!(echoed, "echo:1");
        assert_eq!(server.applied(&task.id, "one").await, ["one"]);
    }
}
