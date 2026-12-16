// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! `SendLiveMessage` on JSON-RPC and REST (A2A 1.1, §5.9): the calls of an
//! exchange on the wire, and the client's session over them. It lives in this
//! crate because it is the one that depends on both ends. gRPC is tested in
//! `live_message.rs`.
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
use axum::body::Body;
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tower::ServiceExt;

/// The tenant each input reached the agent with, by the text of its message.
static TENANTS: std::sync::Mutex<Vec<(String, Option<String>)>> = std::sync::Mutex::new(Vec::new());

/// The tenant the agent saw with the message `text`, once it has taken it.
async fn tenant_of(text: &str) -> Option<String> {
    timeout(Duration::from_secs(30), async {
        loop {
            let found = {
                let seen = TENANTS.lock().unwrap();
                seen.iter().find(|(seen, _)| seen == text).cloned()
            };
            if let Some((_, tenant)) = found {
                return tenant;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the agent never took {text:?}"))
}

/// Works, answers each message after the first with `echo:<n>`, completes on
/// `done`, and declines a message that starts with `reject`.
struct Echo;

impl AgentExecutor for Echo {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let opened = (format!("opened {}", ctx.task_id), ctx.tenant.clone());
        TENANTS.lock().unwrap().push(opened);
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
            let text = input.message.as_ref().and_then(Message::text);
            let seen = (text.unwrap_or_default().to_owned(), input.tenant.clone());
            TENANTS.lock().unwrap().push(seen);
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

    fn admit(&self, input: &InputView<'_>) -> Admission {
        let text = input.message().and_then(Message::text).unwrap_or_default();
        if text.starts_with("reject") {
            return Admission::Decline(A2AError::invalid_params("rejected"));
        }
        Admission::Accept(Delivery::Live)
    }
}

#[derive(Clone, Copy, Debug)]
enum Binding {
    JsonRpc,
    Rest,
}

const BINDINGS: [Binding; 2] = [Binding::JsonRpc, Binding::Rest];

/// One handler behind both bindings, in process and on a socket.
struct Server {
    handler: Arc<DefaultRequestHandler>,
    app: axum::Router,
    url: String,
}

impl Server {
    async fn start(streaming: bool) -> Server {
        let capabilities = AgentCapabilities::default()
            .with_streaming(streaming)
            .with_user_artifacts(true);
        let handler = DefaultRequestHandler::new(Echo, InMemoryTaskStore::new())
            .with_capabilities(capabilities)
            .with_protocol_versions([A2AVersion::V1_0, A2AVersion::V1_1]);
        let handler = Arc::new(handler);
        let app = axum::Router::new()
            .nest("/rpc", jsonrpc_router(handler.clone()))
            .nest("/rest", rest_router(handler.clone()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = app.clone();
        tokio::spawn(async move { axum::serve(listener, served).await.unwrap() });
        Server { handler, app, url }
    }

    fn client(&self, binding: Binding) -> A2AClient<Box<dyn Transport>> {
        let http = a2a_client::default_reqwest_client(None).unwrap();
        let transport: Box<dyn Transport> = match binding {
            Binding::JsonRpc => Box::new(JsonRpcTransport::new(http, format!("{}/rpc", self.url))),
            Binding::Rest => Box::new(RestTransport::new(http, format!("{}/rest", self.url))),
        };
        A2AClient::new(transport).with_version(A2AVersion::V1_1)
    }

    /// A task the agent works on, which no call holds open.
    async fn start_task(&self) -> Task {
        let ctx = CallContext::default().with_version(A2AVersion::V1_1);
        let configuration = SendMessageConfiguration::default().with_return_immediately(true);
        let request = SendMessageRequest::new(user("start")).with_configuration(configuration);
        match self.handler.send_message(&ctx, request).await.unwrap() {
            SendMessageResponse::Task(task) => task,
            other => panic!("not a task: {other:?}"),
        }
    }

    async fn history(&self, task_id: &str) -> usize {
        let ctx = CallContext::default().with_version(A2AVersion::V1_1);
        let task = self
            .handler
            .get_task(&ctx, GetTaskRequest::new(task_id))
            .await;
        task.unwrap().history.map_or(0, |history| history.len())
    }

    /// One call of the live operation as `binding` spells it, for a caller at
    /// `version` that accepts `accept`.
    async fn call(&self, binding: Binding, version: &str, accept: &str, body: Value) -> Reply {
        let (uri, body) = match binding {
            Binding::JsonRpc => {
                let call = json!({"jsonrpc": "2.0", "id": 7, "method": "SendLiveMessage"});
                let mut call = call;
                call["params"] = body;
                ("/rpc", call)
            }
            Binding::Rest => ("/rest/message:live", body),
        };
        let request = http::Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .header("accept", accept)
            .header("a2a-version", version)
            .body(Body::from(Value::to_string(&body)))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        Reply { binding, response }
    }

    /// A REST call under the tenant `tenant` of the path.
    async fn in_tenant(&self, tenant: &str, body: Value) -> Reply {
        let request = http::Request::builder()
            .method("POST")
            .uri(format!("/rest/{tenant}/message:live"))
            .header("content-type", "application/json")
            .header("a2a-version", "1.1")
            .body(Body::from(Value::to_string(&body)))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        Reply {
            binding: Binding::Rest,
            response,
        }
    }

    /// A call that carries input, or one that cannot be read.
    async fn input(&self, binding: Binding, body: Value) -> Reply {
        self.call(binding, "1.1", "application/json", body).await
    }
}

/// The response to a call, which is read once.
struct Reply {
    binding: Binding,
    response: http::Response<Body>,
}

impl Reply {
    fn is_stream(&self) -> bool {
        let content_type = self.response.headers().get("content-type");
        content_type.is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream"))
    }

    /// The `StreamResponse` of a call answered with one.
    async fn answer(self) -> Value {
        assert!(!self.is_stream());
        assert_eq!(self.response.status(), 200);
        let body = self
            .response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let body: Value = serde_json::from_slice(&body).unwrap();
        match self.binding {
            Binding::JsonRpc => body["result"].clone(),
            Binding::Rest => body,
        }
    }

    /// The reason of the error that fails the call, with the status that says
    /// so on REST.
    async fn failure(self) -> String {
        let status = self.response.status();
        let body = self
            .response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let body: Value = serde_json::from_slice(&body).unwrap();
        let details = match self.binding {
            Binding::JsonRpc => {
                assert_eq!(status, 200);
                &body["error"]["data"]
            }
            Binding::Rest => {
                assert!(status.is_client_error(), "{status}");
                &body["error"]["details"]
            }
        };
        let reason = details
            .as_array()
            .unwrap()
            .iter()
            .find_map(|d| d["reason"].as_str());
        reason.expect("an ErrorInfo").to_owned()
    }

    /// The events of a call that opened a downlink.
    fn events(self) -> Events {
        assert!(self.is_stream(), "{:?}", self.response.headers());
        assert_eq!(self.response.status(), 200);
        let binding = self.binding;
        Events {
            binding,
            body: self.response.into_body(),
            buffer: String::new(),
        }
    }
}

struct Events {
    binding: Binding,
    body: Body,
    buffer: String,
}

impl Events {
    /// The next `StreamResponse` of the downlink, or `None` when it ends.
    async fn next(&mut self) -> Option<Value> {
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let event: String = self.buffer.drain(..end + 2).collect();
                let data: Vec<_> = event
                    .lines()
                    .filter_map(|line| line.strip_prefix("data:"))
                    .map(str::trim_start)
                    .collect();
                if data.is_empty() {
                    continue;
                }
                let event: Value = serde_json::from_str(&data.join("\n")).unwrap();
                return Some(match self.binding {
                    Binding::JsonRpc => event["result"].clone(),
                    Binding::Rest => event,
                });
            }
            let frame = timeout(Duration::from_secs(30), self.body.frame()).await;
            let frame = frame.expect("timed out").transpose().unwrap()?;
            if let Ok(data) = frame.into_data() {
                self.buffer.push_str(std::str::from_utf8(&data).unwrap());
            }
        }
    }

    /// The next event, which must be one.
    async fn event(&mut self) -> Value {
        self.next().await.expect("the downlink ended")
    }

    /// The text of the next answer of the agent.
    async fn echo(&mut self) -> String {
        loop {
            if let Some(text) = echo(&self.event().await) {
                return text.to_owned();
            }
        }
    }
}

fn user(text: &str) -> Message {
    Message::new(Role::User, vec![Part::text(text)])
}

/// The JSON of a `request` payload: a message to `task_id`, if there is one.
fn request(text: &str, task_id: Option<&str>) -> Value {
    let mut message = json!({"role": "ROLE_USER", "messageId": text, "parts": [{"text": text}]});
    if let Some(task_id) = task_id {
        message["taskId"] = json!(task_id);
    }
    json!({"request": {"message": message}})
}

fn echo(event: &Value) -> Option<&str> {
    event["statusUpdate"]["status"]["message"]["parts"][0]["text"].as_str()
}

/// An uplink call to a task that has no downlink: one response, which holds
/// the task as it is with the request applied, and nothing else. The call's
/// role comes from its payload, whatever it accepts.
#[tokio::test]
async fn an_uplink_needs_no_downlink_and_is_answered_with_the_task() {
    let server = Server::start(true).await;
    for binding in BINDINGS {
        let task = server.start_task().await;
        for (n, accept) in ["application/json", "text/event-stream"].iter().enumerate() {
            let body = request(&format!("hello {n}"), Some(&task.id));
            let answer = server
                .call(binding, "1.1", accept, body)
                .await
                .answer()
                .await;
            assert_eq!(answer["task"]["id"], task.id.as_str(), "{binding:?}");
            assert!(answer.get("error").is_none(), "{answer}");
            let history = answer["task"]["history"].as_array().unwrap();
            assert!(
                history
                    .iter()
                    .any(|m| m["messageId"] == format!("hello {n}"))
            );
        }
    }
}

/// A declined uplink is a `StreamError` in the response of its own call, and
/// changes nothing.
#[tokio::test]
async fn a_declined_uplink_is_a_stream_error_and_changes_nothing() {
    let server = Server::start(true).await;
    for binding in BINDINGS {
        let task = server.start_task().await;
        let before = server.history(&task.id).await;
        let body = request("reject this", Some(&task.id));
        let answer = server.input(binding, body).await.answer().await;
        let error = &answer["error"];
        assert_eq!(error["code"], "INVALID_ARGUMENT", "{binding:?}");
        assert_eq!(error["taskId"], task.id.as_str());
        assert_eq!(error["referenceId"], "reject this");
        assert!(answer.get("task").is_none());
        assert_eq!(server.history(&task.id).await, before);
    }
}

/// A caller at 1.0 is refused as the call, before anything is applied.
#[tokio::test]
async fn a_caller_at_1_0_is_refused_before_anything_happens() {
    let server = Server::start(true).await;
    for binding in BINDINGS {
        let task = server.start_task().await;
        let before = server.history(&task.id).await;
        let uplink = request("hello", Some(&task.id));
        let subscribe = json!({"subscribe": {"id": task.id}});
        for body in [uplink, subscribe, request("hello", None), json!({})] {
            let refused = server.call(binding, "1.0", "application/json", body).await;
            assert_eq!(
                refused.failure().await,
                "VERSION_NOT_SUPPORTED",
                "{binding:?}"
            );
        }
        assert_eq!(server.history(&task.id).await, before);
    }
}

/// A body with no payload, or one of a kind the server does not know, is a
/// `StreamError` in a single response; one that cannot be read at all fails
/// the call.
#[tokio::test]
async fn a_payload_of_no_known_kind_is_rejected_in_a_single_response() {
    let server = Server::start(true).await;
    for binding in BINDINGS {
        for body in [json!({}), json!({"nope": {"id": "t"}})] {
            let answer = server.input(binding, body).await.answer().await;
            assert_eq!(answer["error"]["code"], "INVALID_ARGUMENT", "{binding:?}");
        }
        let unreadable = server.input(binding, json!({"request": 5})).await;
        assert_eq!(unreadable.failure().await, "INVALID_PARAMS", "{binding:?}");
    }
}

/// A task that does not exist, and an agent that does not stream, fail the
/// call, whichever role it has.
#[tokio::test]
async fn a_call_that_cannot_be_served_fails() {
    let server = Server::start(true).await;
    let missing = [
        request("hello", Some("missing")),
        json!({"subscribe": {"id": "missing"}}),
    ];
    for binding in BINDINGS {
        for body in &missing {
            let failed = server.input(binding, body.clone()).await.failure().await;
            assert_eq!(failed, "TASK_NOT_FOUND", "{binding:?}");
        }
    }

    let server = Server::start(false).await;
    for binding in BINDINGS {
        for body in [request("hello", Some("t")), request("hello", None)] {
            let failed = server.input(binding, body).await.failure().await;
            assert_eq!(failed, "UNSUPPORTED_OPERATION", "{binding:?}");
        }
    }
}

/// A `request` that names no task opens a downlink for the task it creates,
/// which carries what other callers' uplinks do, and ends with the task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_downlink_carries_the_events_of_uplinks_and_ends_with_the_task() {
    let server = Server::start(true).await;
    for binding in BINDINGS {
        let opened = server.input(binding, request("hello", None)).await;
        let mut downlink = opened.events();
        let task = downlink.event().await["task"].clone();
        let task_id = task["id"].as_str().unwrap();
        for n in 1..=2 {
            let uplink = server.input(binding, request("again", Some(task_id))).await;
            assert_eq!(uplink.answer().await["task"]["id"], task_id);
            assert_eq!(downlink.echo().await, format!("echo:{n}"), "{binding:?}");
        }
        // A rejection is the answer to its call, and not on the downlink.
        let rejected = server
            .input(binding, request("reject", Some(task_id)))
            .await;
        assert!(rejected.answer().await.get("error").is_some());
        let done = server.input(binding, request("done", Some(task_id))).await;
        assert_eq!(done.answer().await["task"]["id"], task_id);
        loop {
            let event = downlink.event().await;
            if event["statusUpdate"]["status"]["state"] == "TASK_STATE_COMPLETED" {
                break;
            }
        }
        assert!(downlink.next().await.is_none(), "{binding:?}");
    }
}

/// On REST the tenant of the path is the request's tenant, on the stream
/// request and on its payload, and a body that names another is refused.
#[tokio::test]
async fn a_tenant_in_the_path_must_agree_with_the_request() {
    let server = Server::start(true).await;
    let task = server.start_task().await;
    let mut agreeing = request("hello", None);
    agreeing["tenant"] = json!("acme");
    agreeing["request"]["tenant"] = json!("acme");
    server.in_tenant("acme", agreeing).await.events();
    let uplink = request("again", Some(&task.id));
    let answer = server.in_tenant("acme", uplink).await.answer().await;
    assert_eq!(answer["task"]["id"], task.id.as_str());

    let mut bodies = [request("hello", None), request("hello", None)];
    bodies[0]["tenant"] = json!("other");
    bodies[1]["request"]["tenant"] = json!("other");
    let subscribe = json!({"subscribe": {"id": task.id, "tenant": "other"}});
    for body in bodies.into_iter().chain([subscribe]) {
        let reply = server.in_tenant("acme", body).await;
        assert!(!reply.is_stream());
        assert_eq!(reply.response.status(), 400);
    }
}

/// An uplink of artifact updates and no message names its task by them: its
/// response holds the task, a task that does not exist fails the call, and an
/// update that names none is a `StreamError`.
#[tokio::test]
async fn an_uplink_of_artifact_updates_names_its_task_by_them() {
    let server = Server::start(true).await;
    let update = |task_id: &str, artifact_id: &str| {
        let artifact = json!({"artifactId": artifact_id, "parts": [{"text": "A"}]});
        json!({"taskId": task_id, "contextId": "", "artifact": artifact})
    };
    for binding in BINDINGS {
        let task = server.start_task().await;
        let body = |task_id: &str| json!({"request": {"artifactUpdates": [update(task_id, "a1")]}});
        let answer = server.input(binding, body(&task.id)).await.answer().await;
        assert_eq!(answer["task"]["id"], task.id.as_str(), "{binding:?}");
        assert_eq!(answer["task"]["artifacts"][0]["artifactId"], "a1");

        let missing = server.input(binding, body("missing")).await.failure().await;
        assert_eq!(missing, "TASK_NOT_FOUND", "{binding:?}");

        let answer = server.input(binding, body("")).await.answer().await;
        assert_eq!(answer["error"]["code"], "INVALID_ARGUMENT", "{binding:?}");
        assert!(answer.get("task").is_none());
    }
}

/// The tenant of a live call reaches the agent with each input: the one of the
/// stream request, of its payload, and on REST of the path, on an uplink and
/// on the call that opens a downlink.
#[tokio::test]
async fn the_tenant_of_a_call_reaches_the_agent() {
    let server = Server::start(true).await;
    let task = server.start_task().await;
    let with = |text: &str, outer: Option<&str>, inner: Option<&str>| {
        let mut body = request(text, Some(&task.id));
        if let Some(outer) = outer {
            body["tenant"] = json!(outer);
        }
        if let Some(inner) = inner {
            body["request"]["tenant"] = json!(inner);
        }
        body
    };
    let calls = [
        ("outer", with("outer", Some("t-outer"), None), "t-outer"),
        ("inner", with("inner", None, Some("t-inner")), "t-inner"),
        (
            "both",
            with("both", Some("t-both"), Some("t-both")),
            "t-both",
        ),
    ];
    for binding in BINDINGS {
        for (text, body, tenant) in &calls {
            let text = format!("{text} {binding:?}");
            let mut body = body.clone();
            body["request"]["message"]["parts"] = json!([{"text": text}]);
            let answer = server.input(binding, body).await.answer().await;
            assert!(answer.get("task").is_some(), "{text}: {answer}");
            assert_eq!(tenant_of(&text).await.as_deref(), Some(*tenant), "{text}");
        }
    }
    let body = request("on the path", Some(&task.id));
    server.in_tenant("acme", body).await.answer().await;
    assert_eq!(tenant_of("on the path").await.as_deref(), Some("acme"));

    // The call that opens a downlink carries it to the task it creates.
    let mut opening = request("opened outer", None);
    opening["tenant"] = json!("t-open");
    let mut downlink = server.input(Binding::JsonRpc, opening).await.events();
    let opened = downlink.event().await["task"]["id"].clone();
    let opened = format!("opened {}", opened.as_str().unwrap());
    assert_eq!(tenant_of(&opened).await.as_deref(), Some("t-open"));
}

/// A downlink whose opening request the agent declines is that rejection
/// alone, and ends.
#[tokio::test]
async fn a_declined_opening_is_the_only_event_of_its_downlink() {
    let server = Server::start(true).await;
    for binding in BINDINGS {
        // The agent has no push notifications to configure.
        let mut body = request("hello", None);
        let hook = json!({"url": "https://example.com/hook"});
        body["request"]["configuration"] = json!({"taskPushNotificationConfig": hook});
        let mut downlink = server.input(binding, body).await.events();
        let error = downlink.event().await;
        assert_eq!(error["error"]["code"], "FAILED_PRECONDITION", "{binding:?}");
        assert_eq!(error["error"]["referenceId"], "hello");
        assert!(downlink.next().await.is_none());
    }
}

/// The next event of the session, which the test waits for.
async fn next(session: &mut LiveSession) -> StreamResponse {
    let item = timeout(Duration::from_secs(30), session.next()).await;
    item.expect("timed out")
        .expect("the downlink ended")
        .unwrap()
}

fn said(event: &StreamResponse) -> Option<&str> {
    match event {
        StreamResponse::StatusUpdate(update) => update.status.message.as_ref()?.text(),
        _ => None,
    }
}

fn say(text: &str, task_id: Option<&str>) -> StreamRequest {
    let mut message = user(text).with_message_id(text);
    message.task_id = task_id.map(str::to_owned);
    let request = SendMessageRequest::new(message);
    StreamRequest::new(StreamRequestPayload::Request(request))
}

async fn echoes(session: &mut LiveSession, wanted: &str) {
    while said(&next(session).await) != Some(wanted) {}
}

/// Two clients share a task: the one that opened it has the downlink, and the
/// other, whose first request names the task, is input with a downlink the
/// session attaches. Each sees the effect of both, and the end of the task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_clients_see_each_others_input_until_the_task_ends() {
    let server = Server::start(true).await;
    for binding in BINDINGS {
        let (first, second) = (server.client(binding), server.client(binding));
        let mut owner = first.send_live_message(&say("hello", None)).await.unwrap();
        let StreamResponse::Task(task) = next(&mut owner).await else {
            panic!("the downlink does not open with the task");
        };

        let input = say("from the second", Some(&task.id));
        let mut guest = second.send_live_message(&input).await.unwrap();
        let StreamResponse::Task(snapshot) = next(&mut guest).await else {
            panic!("the downlink does not open with the task");
        };
        assert_eq!(snapshot.id, task.id, "{binding:?}");
        // Its own first request is on both downlinks.
        echoes(&mut guest, "echo:1").await;
        echoes(&mut owner, "echo:1").await;

        // Later requests name no task: they go to the session's.
        owner.send(say("from the owner", None)).await.unwrap();
        echoes(&mut guest, "echo:2").await;
        echoes(&mut owner, "echo:2").await;
        guest.send(say("done", None)).await.unwrap();
        for session in [owner, guest] {
            let rest: Vec<_> = session.collect().await;
            let last = rest.last().unwrap().as_ref().unwrap();
            let ended = matches!(last, StreamResponse::StatusUpdate(update)
                if update.status.state == TaskState::Completed);
            assert!(ended, "{binding:?}: {rest:?}");
        }
    }
}

/// A rejection is delivered to the session whose request it answers, as on
/// gRPC, and the session goes on; the other session sees none.
#[tokio::test]
async fn a_rejection_reaches_the_session_that_sent_the_request_only() {
    let server = Server::start(true).await;
    for binding in BINDINGS {
        let (first, second) = (server.client(binding), server.client(binding));
        let mut owner = first.send_live_message(&say("hello", None)).await.unwrap();
        let StreamResponse::Task(task) = next(&mut owner).await else {
            panic!("the downlink does not open with the task");
        };
        let mut guest = second
            .send_live_message(&say("hi", Some(&task.id)))
            .await
            .unwrap();
        echoes(&mut guest, "echo:1").await;

        guest.send(say("reject", None)).await.unwrap();
        let StreamResponse::Error(error) = next(&mut guest).await else {
            panic!("not a stream error");
        };
        assert_eq!(error.code, "INVALID_ARGUMENT");
        assert_eq!(error.reference_id.as_deref(), Some("reject"));
        guest.send(say("done", None)).await.unwrap();
        let rest: Vec<_> = owner.collect().await;
        let errors = rest
            .iter()
            .flatten()
            .filter(|e| matches!(e, StreamResponse::Error(_)));
        assert_eq!(errors.count(), 0, "{binding:?}");
    }
}

/// What a session cannot send after its first request is rejected on its
/// downlink, without a call, and the session goes on. An exchange opened with
/// `subscribe` is bound to the task it names.
#[tokio::test]
async fn a_session_rejects_a_later_request_that_is_not_for_its_task() {
    let server = Server::start(true).await;
    for binding in BINDINGS {
        let task = server.start_task().await;
        let client = server.client(binding);
        let attach = SubscribeToTaskRequest::new(&task.id);
        let attach = StreamRequest::new(StreamRequestPayload::Subscribe(attach));
        let mut session = client.send_live_message(&attach).await.unwrap();
        let StreamResponse::Task(snapshot) = next(&mut session).await else {
            panic!("the downlink does not open with the task");
        };
        assert_eq!(snapshot.id, task.id);

        let artifact = Artifact::new("a", vec![Part::text("x")]);
        let update = TaskArtifactUpdateEvent::new("other", "c", artifact);
        let artifacts = SendMessageRequest::from_artifact_updates(vec![update]);
        let others = [
            attach.clone(),
            say("elsewhere", Some("other")),
            StreamRequest::new(StreamRequestPayload::Request(artifacts)),
        ];
        for other in others {
            session.send(other).await.unwrap();
            let StreamResponse::Error(error) = next(&mut session).await else {
                panic!("not a stream error");
            };
            assert_eq!(error.code, "INVALID_ARGUMENT", "{binding:?}");
            assert_eq!(error.task_id.as_deref(), Some(task.id.as_str()));
        }
        // None of it reached a task, and the session still sends.
        assert_eq!(server.history(&task.id).await, 1);
        session.send(say("one", None)).await.unwrap();
        echoes(&mut session, "echo:1").await;
        session.send(say("done", None)).await.unwrap();
        let rest: Vec<_> = session.collect().await;
        assert!(
            rest.last().is_some_and(Result::is_ok),
            "{binding:?}: {rest:?}"
        );
    }
}

/// A first request that names a task and is rejected leaves a session of that
/// rejection alone, which takes no more requests.
#[tokio::test]
async fn a_first_request_the_agent_declines_ends_the_session_with_the_rejection() {
    let server = Server::start(true).await;
    for binding in BINDINGS {
        let task = server.start_task().await;
        let client = server.client(binding);
        let reject = say("reject", Some(&task.id));
        let mut session = client.send_live_message(&reject).await.unwrap();
        let StreamResponse::Error(error) = next(&mut session).await else {
            panic!("not a stream error");
        };
        assert_eq!(error.reference_id.as_deref(), Some("reject"), "{binding:?}");
        assert!(session.send(say("one", None)).await.is_err());
        assert!(session.next().await.is_none());
    }
}

/// A first request for a task that does not exist fails the call.
#[tokio::test]
async fn a_session_for_a_task_that_does_not_exist_fails_to_open() {
    let server = Server::start(true).await;
    for binding in BINDINGS {
        let client = server.client(binding);
        let opened = client.send_live_message(&say("hi", Some("missing"))).await;
        let error = opened.err().expect("the call fails");
        assert_eq!(error.code, error_code::TASK_NOT_FOUND, "{binding:?}");
    }
}
