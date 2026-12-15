// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! The client at A2A 1.1 against the default handler, over every transport
//! but SLIMRPC (see `user_artifacts.rs` for why it lives in this crate): the
//! version it negotiates, the fields it sends, and the helpers it offers.
#![cfg(feature = "unstable-1-1")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use a2a::*;
use a2a_client::{A2AClient, A2AClientFactory, CancellationToken, Transport};
use a2a_grpc::{GrpcHandler, GrpcTransportFactory};
use a2a_pb::proto::a2a_service_server::A2aServiceServer;
use a2a_server::jsonrpc::jsonrpc_router;
use a2a_server::rest::rest_router;
use a2a_server::{
    AgentExecutor, CallContext, DefaultRequestHandler, ExecutorContext, InMemoryTaskStore,
    RequestHandler,
};
use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_stream::wrappers::TcpListenerStream;

/// Asks for input on "ask", and completes on anything else.
struct Turns;

impl AgentExecutor for Turns {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let asks = ctx.message.as_ref().and_then(Message::text) == Some("ask");
        let state = if asks {
            TaskState::InputRequired
        } else {
            TaskState::Completed
        };
        let status = TaskStatus::new(state);
        let update = TaskStatusUpdateEvent::new(ctx.task_id, ctx.context_id, status);
        stream::iter([Ok(StreamResponse::StatusUpdate(update))]).boxed()
    }

    fn cancel(&self, _: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        stream::empty().boxed()
    }
}

/// The default handler, keeping what it was asked: the call, the version it
/// was asked in and the request, as JSON.
struct Recorder {
    inner: DefaultRequestHandler,
    calls: Mutex<Vec<(&'static str, A2AVersion, Value)>>,
}

impl Recorder {
    /// The requests of one call, with the version each came in.
    fn calls(&self, method: &str) -> Vec<(A2AVersion, Value)> {
        let calls = self.calls.lock().unwrap();
        let named = calls.iter().filter(|(name, _, _)| *name == method);
        named
            .map(|(_, version, json)| (*version, json.clone()))
            .collect()
    }
}

macro_rules! record {
    ($($method:ident($request:ty) -> $response:ty;)*) => {
        #[async_trait]
        impl RequestHandler for Recorder {
            fn supported_versions(&self) -> &[A2AVersion] {
                self.inner.supported_versions()
            }

            $(async fn $method(
                &self,
                ctx: &CallContext,
                req: $request,
            ) -> Result<$response, A2AError> {
                let json = serde_json::to_value(&req).unwrap();
                let call = (stringify!($method), ctx.version, json);
                self.calls.lock().unwrap().push(call);
                self.inner.$method(ctx, req).await
            })*
        }
    };
}

record! {
    send_message(SendMessageRequest) -> SendMessageResponse;
    send_streaming_message(SendMessageRequest)
        -> BoxStream<'static, Result<StreamResponse, A2AError>>;
    get_task(GetTaskRequest) -> Task;
    list_tasks(ListTasksRequest) -> ListTasksResponse;
    cancel_task(CancelTaskRequest) -> Task;
    subscribe_to_task(SubscribeToTaskRequest)
        -> BoxStream<'static, Result<StreamResponse, A2AError>>;
    create_push_config(TaskPushNotificationConfig) -> TaskPushNotificationConfig;
    get_push_config(GetTaskPushNotificationConfigRequest) -> TaskPushNotificationConfig;
    list_push_configs(ListTaskPushNotificationConfigsRequest)
        -> ListTaskPushNotificationConfigsResponse;
    delete_push_config(DeleteTaskPushNotificationConfigRequest) -> ();
    get_extended_agent_card(GetExtendedAgentCardRequest) -> AgentCard;
}

fn recorder(served: &[A2AVersion]) -> Arc<Recorder> {
    let mut inner = DefaultRequestHandler::new(Turns, InMemoryTaskStore::new());
    if served != [A2AVersion::V1_0] {
        inner = inner.with_protocol_versions(served.iter().copied());
    }
    Arc::new(Recorder {
        inner,
        calls: Mutex::default(),
    })
}

struct Agent {
    name: &'static str,
    client: A2AClient<Box<dyn Transport>>,
    server: Arc<Recorder>,
}

/// One agent per transport, each with its own handler serving `served`, and a
/// client built from a card that lists every transport at those versions.
async fn agents(served: &[A2AVersion]) -> Vec<Agent> {
    let (jsonrpc, rest, grpc) = (recorder(served), recorder(served), recorder(served));
    let app = axum::Router::new()
        .nest("/rpc", jsonrpc_router(jsonrpc.clone()))
        .nest("/rest", rest_router(rest.clone()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let service = A2aServiceServer::new(GrpcHandler::new(grpc.clone()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let grpc_url = format!("http://{}", listener.local_addr().unwrap());
    let incoming = TcpListenerStream::new(listener);
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(service)
            .serve_with_incoming(incoming)
            .await
            .unwrap()
    });

    let urls = [
        (
            "JSON-RPC",
            TRANSPORT_PROTOCOL_JSONRPC,
            format!("{http}/rpc"),
            jsonrpc,
        ),
        (
            "REST",
            TRANSPORT_PROTOCOL_HTTP_JSON,
            format!("{http}/rest"),
            rest,
        ),
        ("gRPC", TRANSPORT_PROTOCOL_GRPC, grpc_url, grpc),
    ];
    let interfaces = urls.iter().flat_map(|(_, binding, url, _)| {
        served.iter().map(move |version| {
            AgentInterface::new(url, *binding).with_protocol_version(version.as_str())
        })
    });
    let card = AgentCard::new("client 1.1", "test", "1.0.0")
        .with_supported_interfaces(interfaces.collect());

    let mut agents = Vec::new();
    for (name, binding, _, server) in urls {
        let client = A2AClientFactory::builder()
            .register(Arc::new(GrpcTransportFactory::new()))
            .preferred_bindings(vec![binding.to_string()])
            .build()
            .create_from_card(&card)
            .await
            .unwrap();
        agents.push(Agent {
            name,
            client,
            server,
        });
    }
    agents
}

/// Bounds a wait, so a stream that stays open fails the test.
async fn within<T>(future: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(10), future)
        .await
        .expect("timed out")
}

async fn say(client: &A2AClient<Box<dyn Transport>>, text: &str, task: Option<&Task>) -> Task {
    let mut message = Message::new(Role::User, vec![Part::text(text)]);
    message.task_id = task.map(|task| task.id.clone());
    match client.send_message(&SendMessageRequest::new(message)).await {
        Ok(SendMessageResponse::Task(task)) => task,
        other => panic!("not a task: {other:?}"),
    }
}

fn guarded(text: &str, task: &Task, generation: i64) -> SendMessageRequest {
    let mut message = Message::new(Role::User, vec![Part::text(text)]);
    message.task_id = Some(task.id.clone());
    let configuration = SendMessageConfiguration::default()
        .with_if_generation_match(generation)
        .with_task_view(TaskView::Summary);
    SendMessageRequest::new(message).with_configuration(configuration)
}

#[tokio::test]
async fn a_1_1_client_negotiates_1_1_and_sends_every_field() {
    for Agent {
        name,
        client,
        server,
    } in agents(&[A2AVersion::V1_1, A2AVersion::V1_0]).await
    {
        assert_eq!(client.version(), A2AVersion::V1_1, "{name}");
        let task = say(&client, "ask", None).await;
        let generation = task.generation.unwrap();

        let get = GetTaskRequest::new(&task.id)
            .with_view(TaskView::Summary)
            .with_current_generation(generation - 1);
        client.get_task(&get).await.unwrap();
        let list = ListTasksRequest::default().with_view(TaskView::Summary);
        client.list_tasks(&list).await.unwrap();
        let resume = SubscribeToTaskRequest::new(&task.id).with_last_seen_generation(generation);
        drop(client.subscribe_to_task(&resume).await.unwrap());
        // A stale guard is refused, with both generations; the current one is not.
        let stale = guarded("late", &task, generation - 1);
        let refused = client.send_message(&stale).await.unwrap_err();
        assert_eq!(refused.code, error_code::TASK_GENERATION_MISMATCH, "{name}");
        let mismatch = refused.generation_mismatch().unwrap();
        assert_eq!(
            (mismatch.expected, mismatch.current),
            (generation - 1, generation)
        );
        assert_eq!(
            mismatch.task_id.as_deref(),
            Some(task.id.as_str()),
            "{name}"
        );
        client
            .send_message(&guarded("done", &task, generation))
            .await
            .unwrap();

        let g = generation.to_string();
        let view = json!("TASK_VIEW_SUMMARY");
        let polls = server.calls("get_task");
        assert_eq!(polls.len(), 1, "{name}");
        assert_eq!(polls[0].0, A2AVersion::V1_1, "{name}");
        assert_eq!(polls[0].1["view"], view, "{name}");
        assert_eq!(
            polls[0].1["currentGeneration"],
            json!((generation - 1).to_string())
        );
        assert_eq!(server.calls("list_tasks")[0].1["view"], view, "{name}");
        let subscribed = server.calls("subscribe_to_task");
        assert_eq!(subscribed[0].0, A2AVersion::V1_1, "{name}");
        assert_eq!(subscribed[0].1["lastSeenGeneration"], json!(g), "{name}");
        let sends = server.calls("send_message");
        assert!(
            sends
                .iter()
                .all(|(version, _)| *version == A2AVersion::V1_1),
            "{name}"
        );
        let guard = |n: i64| json!({"ifGenerationMatch": n.to_string(), "taskView": view});
        assert_eq!(sends[1].1["configuration"], guard(generation - 1), "{name}");
        assert_eq!(sends[2].1["configuration"], guard(generation), "{name}");
    }
}

/// A client built for 1.0 works against a 1.0 server as it always did, and
/// sends it no field of 1.1, though the request has them set.
#[tokio::test]
async fn a_1_0_client_keeps_working_against_a_1_0_server() {
    for Agent {
        name,
        client,
        server,
    } in agents(&[A2AVersion::V1_0]).await
    {
        assert_eq!(client.version(), A2AVersion::V1_0, "{name}");
        let task = say(&client, "ask", None).await;
        assert_eq!(task.status.state, TaskState::InputRequired, "{name}");

        let get = GetTaskRequest::new(&task.id)
            .with_view(TaskView::Summary)
            .with_current_generation(9);
        let read = client.get_task(&get).await.unwrap();
        assert_eq!(read.status.state, TaskState::InputRequired, "{name}");
        let list = ListTasksRequest::default().with_view(TaskView::Summary);
        assert_eq!(
            client.list_tasks(&list).await.unwrap().tasks.len(),
            1,
            "{name}"
        );
        let resume = SubscribeToTaskRequest::new(&task.id).with_last_seen_generation(9);
        let mut stream = client.subscribe_to_task(&resume).await.unwrap();
        let first = within(stream.next()).await.unwrap().unwrap();
        assert!(matches!(first, StreamResponse::Task(_)), "{name}");
        drop(stream);
        // The helpers have nothing to use generations for.
        let cancel = CancellationToken::new();
        let waited = client.wait_for_change(&task.id, task.generation, &cancel);
        assert!(within(waited).await.unwrap().is_some(), "{name}");
        let resuming = client.subscribe_resuming(&task.id, task.generation);
        drop(resuming.await.unwrap());

        // The guard is refused here, not dropped on the way.
        let refused = client.send_message(&guarded("done", &task, 9)).await;
        assert_eq!(refused.unwrap_err().code, error_code::UNSUPPORTED_OPERATION);
        let sends = server.calls("send_message").len();
        say(&client, "done", Some(&task)).await;

        for method in [
            "get_task",
            "list_tasks",
            "subscribe_to_task",
            "send_message",
        ] {
            for (version, request) in server.calls(method) {
                assert_eq!(version, A2AVersion::V1_0, "{name} {method}");
                let text = request.to_string();
                for field in [
                    "view",
                    "currentGeneration",
                    "lastSeenGeneration",
                    "taskView",
                ] {
                    assert!(
                        !text.contains(&format!("\"{field}\"")),
                        "{name} {method}: {text}"
                    );
                }
            }
        }
        // The follow-up is the one send after the refused guard.
        assert_eq!(server.calls("send_message").len(), sends + 1, "{name}");
        assert_eq!(server.calls("get_task").len(), 2, "{name}");
    }
}

/// `wait_for_change` returns once the task moves on, and a resumed
/// subscription goes on from its generation and ends with the task.
#[tokio::test]
async fn the_helpers_follow_a_task_on_every_transport() {
    for Agent {
        name,
        client,
        server,
    } in agents(&[A2AVersion::V1_1]).await
    {
        let task = say(&client, "ask", None).await;
        let generation = task.generation.unwrap();
        let cancel = CancellationToken::new();
        let waiting = client.wait_for_change(&task.id, task.generation, &cancel);
        let (waited, answered) =
            within(async { tokio::join!(waiting, say(&client, "done", Some(&task))) }).await;
        let changed = waited.unwrap().unwrap();
        assert!(changed.generation > Some(generation), "{name}: {changed:?}");
        assert_eq!(answered.status.state, TaskState::Completed, "{name}");
        let polls = server.calls("get_task");
        assert!(
            polls
                .iter()
                .all(|(_, request)| request["currentGeneration"] == json!(generation.to_string()))
        );

        let task = say(&client, "ask", None).await;
        let generation = task.generation.unwrap();
        let stream = client
            .subscribe_resuming(&task.id, task.generation)
            .await
            .unwrap();
        say(&client, "done", Some(&task)).await;
        let events: Vec<_> = within(stream.collect()).await;
        let events: Vec<_> = events.into_iter().map(Result::unwrap).collect();
        assert!(
            matches!(&events[..], [StreamResponse::MessageUpdate(_), StreamResponse::StatusUpdate(done)]
                if done.status.state == TaskState::Completed),
            "{name}: {events:?}"
        );
        let subscribed = server.calls("subscribe_to_task");
        assert_eq!(
            subscribed[0].1["lastSeenGeneration"],
            json!(generation.to_string()),
            "{name}"
        );
    }
}
