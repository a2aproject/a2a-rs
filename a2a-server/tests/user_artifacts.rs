// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Client-written artifacts (A2A 1.1, spec §3.2.1), through the default
//! handler as a 1.1 caller sends them. The cases follow the ACTS user
//! artifact tests (CORE-USERART-*), which cannot run against this SDK until
//! its ITK agent serves 1.1.

use a2a::*;
use a2a_server::{
    AgentExecutor, CallContext, DefaultRequestHandler, ExecutorContext, HttpPushSender,
    HttpPushSenderConfig, InMemoryPushConfigStore, InMemoryTaskStore, RequestHandler,
};
use futures::StreamExt;
use futures::stream::{self, BoxStream};

/// The ACTS `tck-user-artifact-echo` and `tck-artifact-owned` behaviours.
struct Agent;

fn status(ctx: &ExecutorContext, state: TaskState, text: Option<String>) -> StreamResponse {
    let mut status = TaskStatus::new(state);
    status.message = text.map(|text| Message::new(Role::Agent, vec![Part::text(text)]));
    let update = TaskStatusUpdateEvent::new(ctx.task_id.clone(), ctx.context_id.clone(), status);
    StreamResponse::StatusUpdate(update)
}

impl AgentExecutor for Agent {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let stored = ctx.stored_task.as_ref();
        let opening = stored
            .and_then(|task| task.history.as_ref()?.first())
            .or(ctx.message.as_ref())
            .and_then(Message::text)
            .unwrap_or_default();
        let said = ctx.message.as_ref().and_then(Message::text);
        let mut events = Vec::new();
        if said == Some("done") {
            events.push(status(&ctx, TaskState::Completed, None));
        } else if opening.starts_with("owned") && said == Some(opening) {
            let artifact = Artifact::new("agent-artifact", vec![Part::text("agent text")]);
            let update =
                TaskArtifactUpdateEvent::new(ctx.task_id.clone(), ctx.context_id.clone(), artifact);
            events.push(StreamResponse::ArtifactUpdate(update));
            events.push(status(&ctx, TaskState::InputRequired, None));
        } else {
            // artifact-received:<text of the last artifact's first part>, or
            // the status message as it was.
            let received = ctx.artifact_updates.last().map(|update| {
                let text = update.artifact.parts.first().and_then(Part::as_text);
                format!("artifact-received:{}", text.unwrap_or_default())
            });
            let kept = stored
                .and_then(|task| task.status.message.as_ref())
                .and_then(Message::text)
                .map(str::to_owned);
            events.push(status(&ctx, TaskState::InputRequired, received.or(kept)));
        }
        stream::iter(events.into_iter().map(Ok)).boxed()
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        stream::iter([Ok(status(&ctx, TaskState::Canceled, None))]).boxed()
    }
}

fn handler(user_artifacts: Option<bool>) -> DefaultRequestHandler {
    let mut capabilities = AgentCapabilities::default();
    capabilities.user_artifacts = user_artifacts;
    DefaultRequestHandler::new(Agent, InMemoryTaskStore::new()).with_capabilities(capabilities)
}

fn v1_1() -> CallContext {
    CallContext::default().with_version(A2AVersion::V1_1)
}

fn message(text: &str) -> Message {
    Message::new(Role::User, vec![Part::text(text)])
}

fn continuing(task_id: &str, text: &str) -> Message {
    message(text).with_task_id(task_id)
}

/// An update with the ids the server assigns left out.
fn update(artifact_id: &str, text: &str) -> TaskArtifactUpdateEvent {
    TaskArtifactUpdateEvent::new("", "", Artifact::new(artifact_id, vec![Part::text(text)]))
}

fn to(task: &Task, mut update: TaskArtifactUpdateEvent) -> TaskArtifactUpdateEvent {
    update.task_id = task.id.clone();
    update.context_id = task.context_id.clone();
    update
}

fn task(response: SendMessageResponse) -> Task {
    match response {
        SendMessageResponse::Task(task) => task,
        other => panic!("not a task: {other:?}"),
    }
}

async fn send(handler: &DefaultRequestHandler, request: SendMessageRequest) -> Task {
    task(handler.send_message(&v1_1(), request).await.unwrap())
}

async fn get(handler: &DefaultRequestHandler, task_id: &str) -> Task {
    handler
        .get_task(&v1_1(), GetTaskRequest::new(task_id))
        .await
        .unwrap()
}

fn status_text(task: &Task) -> Option<&str> {
    task.status.message.as_ref().and_then(Message::text)
}

fn artifact<'a>(task: &'a Task, artifact_id: &str) -> &'a Artifact {
    let mut artifacts = task.artifacts.iter().flatten();
    artifacts
        .find(|artifact| artifact.artifact_id == artifact_id)
        .unwrap_or_else(|| panic!("no artifact {artifact_id} in {task:?}"))
}

/// Creates a task with one client artifact, which the agent echoes.
async fn created(handler: &DefaultRequestHandler, artifact_id: &str, text: &str) -> Task {
    let request = SendMessageRequest::new(message("create"))
        .with_artifact_updates(vec![update(artifact_id, text)]);
    send(handler, request).await
}

/// CORE-USERART-001: without the capability, artifacts are refused and the
/// same message alone is not. A 1.0 caller's are refused even with it.
#[tokio::test]
async fn artifacts_are_refused_without_the_capability() {
    for declared in [None, Some(false)] {
        let handler = handler(declared);
        send(&handler, SendMessageRequest::new(message("control"))).await;
        let request = SendMessageRequest::new(message("with an artifact"))
            .with_artifact_updates(vec![update("a", "x")]);
        let error = handler.send_message(&v1_1(), request).await.unwrap_err();
        assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
    }

    let handler = handler(Some(true));
    let request =
        SendMessageRequest::new(message("from 1.0")).with_artifact_updates(vec![update("a", "x")]);
    let error = handler
        .send_message(&CallContext::default(), request)
        .await
        .unwrap_err();
    assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
}

/// CORE-USERART-002, CORE-USERART-003: a task created with a client artifact
/// holds it as the client's, with ids the server assigned.
#[tokio::test]
async fn a_task_is_created_with_the_clients_artifact() {
    let handler = handler(Some(true));
    let created = created(&handler, "input", "first client artifact").await;
    assert_eq!(created.status.state, TaskState::InputRequired);
    assert_eq!(
        status_text(&created),
        Some("artifact-received:first client artifact")
    );

    let stored = get(&handler, &created.id).await;
    let input = artifact(&stored, "input");
    assert_eq!(input.parts, [Part::text("first client artifact")]);
    assert_eq!(input.role, Some(Role::User));
    assert!(input.updated_at.is_some());
}

/// CORE-USERART-004: artifacts alone continue an existing task, which
/// answers with the task and adds no message to it.
#[tokio::test]
async fn artifacts_alone_continue_a_task() {
    let handler = handler(Some(true));
    let created = created(&handler, "first", "first").await;
    let before = get(&handler, &created.id).await;
    let messages = |task: &Task| {
        let timeline = task.timeline.iter().flatten();
        timeline
            .filter(|entry| matches!(entry.entry, TimelineEntryKind::Message(_)))
            .count()
    };

    let request =
        SendMessageRequest::from_artifact_updates(vec![to(&created, update("second", "second"))]);
    let answered = send(&handler, request).await;
    assert_eq!(answered.id, created.id);

    let stored = get(&handler, &created.id).await;
    assert_eq!(stored.status.state, TaskState::InputRequired);
    assert_eq!(status_text(&stored), Some("artifact-received:second"));
    assert_eq!(artifact(&stored, "second").role, Some(Role::User));
    assert_eq!(messages(&stored), messages(&before));
    assert_eq!(stored.generation, before.generation.map(|g| g + 2));
}

/// CORE-USERART-005: artifacts alone cannot create a task.
#[tokio::test]
async fn artifacts_alone_do_not_create_a_task() {
    let handler = handler(Some(true));
    let request = SendMessageRequest::from_artifact_updates(vec![update("orphan", "x")]);
    let error = handler.send_message(&v1_1(), request).await.unwrap_err();
    assert_eq!(error.code, error_code::INVALID_PARAMS);

    let mut unknown = update("orphan", "x");
    unknown.task_id = "no-such-task".into();
    let request = SendMessageRequest::from_artifact_updates(vec![unknown]);
    let error = handler.send_message(&v1_1(), request).await.unwrap_err();
    assert_eq!(error.code, error_code::TASK_NOT_FOUND);

    let listed = handler
        .list_tasks(&v1_1(), ListTasksRequest::default())
        .await
        .unwrap();
    assert!(listed.tasks.is_empty());
}

/// CORE-USERART-006: the client's generation is ignored.
#[tokio::test]
async fn the_clients_generation_is_ignored() {
    let handler = handler(Some(true));
    let mut sent = update("input", "x");
    sent.generation = Some(9_000_000_000_000_000_000);
    let request = SendMessageRequest::new(message("create")).with_artifact_updates(vec![sent]);
    let created = send(&handler, request).await;

    let stored = get(&handler, &created.id).await;
    assert!(stored.generation.unwrap() < 10, "{stored:?}");
    let input = artifact(&stored, "input");
    // The message is generation 1, the artifact the next.
    assert_eq!(
        (input.start_generation, input.end_generation),
        (Some(2), Some(2))
    );
}

/// CORE-USERART-007: a client artifact's update reaches the task's stream
/// with a generation of the server's and the client's role, on the turn that
/// creates the task and, as the stream follows the task, on the next.
#[tokio::test]
async fn the_stream_carries_the_clients_artifact() {
    let handler = handler(Some(true));
    let request = SendMessageRequest::new(message("create"))
        .with_artifact_updates(vec![update("first", "first")]);
    let mut stream = handler
        .send_streaming_message(&v1_1(), request)
        .await
        .unwrap();
    let events = next(&mut stream, 3).await;
    let StreamResponse::Task(opening) = &events[0] else {
        panic!("{events:?}")
    };
    assert_eq!(opening.generation, Some(1));
    let StreamResponse::ArtifactUpdate(first) = &events[1] else {
        panic!("{events:?}")
    };
    assert_eq!(first.artifact.role, Some(Role::User));
    assert_eq!(first.generation, Some(2));
    assert_eq!(first.task_id, opening.id);
    let StreamResponse::StatusUpdate(asked) = &events[2] else {
        panic!("{events:?}")
    };
    assert_eq!(asked.generation, Some(3));

    // A continuation opens with the task as the request left it.
    let task = get(&handler, &opening.id).await;
    let request = SendMessageRequest::new(continuing(&task.id, "more"))
        .with_artifact_updates(vec![update("second", "second")]);
    let mut events = handler
        .send_streaming_message(&v1_1(), request)
        .await
        .unwrap();
    let Some(Ok(StreamResponse::Task(continued))) = events.next().await else {
        panic!("no opening task")
    };
    let second = artifact(&continued, "second");
    assert_eq!(second.role, Some(Role::User));
    assert!(second.start_generation > task.generation);

    // The first stream, still open, carries the message, then the artifact.
    let followed = next(&mut stream, 2).await;
    let [
        StreamResponse::MessageUpdate(said),
        StreamResponse::ArtifactUpdate(added),
    ] = &followed[..]
    else {
        panic!("{followed:?}")
    };
    assert_eq!(said.generation, Some(4));
    assert_eq!(added.artifact.role, Some(Role::User));
    assert_eq!(added.generation, Some(5));
}

/// Answers with a completed Task, as a 1.0 agent may open its turn.
struct Snapshot;

impl AgentExecutor for Snapshot {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let task = Task::new(
            ctx.task_id,
            ctx.context_id,
            TaskStatus::new(TaskState::Completed),
        );
        stream::iter([Ok(StreamResponse::Task(task))]).boxed()
    }

    fn cancel(&self, _: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        stream::empty().boxed()
    }
}

/// A new task's stream opens with the task as created when the client's
/// artifacts come before the agent's first event, even a Task.
#[tokio::test]
async fn a_new_tasks_stream_opens_before_the_clients_artifacts() {
    let mut capabilities = AgentCapabilities::default();
    capabilities.user_artifacts = Some(true);
    let handler = DefaultRequestHandler::new(Snapshot, InMemoryTaskStore::new())
        .with_capabilities(capabilities);
    let request = SendMessageRequest::new(message("create"))
        .with_artifact_updates(vec![update("first", "first")]);
    let mut stream = handler
        .send_streaming_message(&v1_1(), request)
        .await
        .unwrap();
    let events = next(&mut stream, 3).await;
    let [
        StreamResponse::Task(opening),
        StreamResponse::ArtifactUpdate(first),
        StreamResponse::Task(done),
    ] = &events[..]
    else {
        panic!("{events:?}")
    };
    let generations = (opening.generation, first.generation, done.generation);
    assert_eq!(generations, (Some(1), Some(2), Some(3)));
    assert_eq!(first.artifact.role, Some(Role::User));
}

/// The next `n` events of `stream`, which must come within a few seconds.
async fn next(
    stream: &mut BoxStream<'static, Result<StreamResponse, A2AError>>,
    n: usize,
) -> Vec<StreamResponse> {
    let events = stream.by_ref().take(n).map(Result::unwrap).collect();
    tokio::time::timeout(std::time::Duration::from_secs(5), events)
        .await
        .expect("the stream stalled")
}

/// CORE-USERART-008, CORE-USERART-009: a client chunk appends to its
/// artifact, and an update without `append` replaces it.
#[tokio::test]
async fn a_client_artifact_takes_appends_and_replacements() {
    let handler = handler(Some(true));
    let created = created(&handler, "input", "a").await;

    let mut chunk = to(&created, update("input", "b")).with_append(true);
    chunk.last_chunk = Some(true);
    send(
        &handler,
        SendMessageRequest::from_artifact_updates(vec![chunk]),
    )
    .await;
    let stored = get(&handler, &created.id).await;
    assert_eq!(status_text(&stored), Some("artifact-received:b"));
    assert_eq!(
        artifact(&stored, "input").parts,
        [Part::text("a"), Part::text("b")]
    );

    let replace = to(&created, update("input", "new")).with_append(false);
    send(
        &handler,
        SendMessageRequest::from_artifact_updates(vec![replace]),
    )
    .await;
    let stored = get(&handler, &created.id).await;
    assert_eq!(status_text(&stored), Some("artifact-received:new"));
    let input = artifact(&stored, "input");
    assert_eq!(input.parts, [Part::text("new")]);
    assert_eq!(input.role, Some(Role::User));
}

/// CORE-USERART-010, CORE-ART-001: the agent's artifact is the agent's, and
/// a client update to it is refused with nothing saved, the task still open.
#[tokio::test]
async fn the_agents_artifact_is_not_the_clients_to_update() {
    let handler = handler(Some(true));
    let created = send(&handler, SendMessageRequest::new(message("owned"))).await;
    assert_eq!(created.status.state, TaskState::InputRequired);
    let before = get(&handler, &created.id).await;
    assert_eq!(artifact(&before, "agent-artifact").role, Some(Role::Agent));

    let edit = to(&created, update("agent-artifact", "client edit"));
    let request = SendMessageRequest::from_artifact_updates(vec![edit.clone()]);
    let error = handler.send_message(&v1_1(), request).await.unwrap_err();
    assert_eq!(error.code, error_code::INVALID_PARAMS);
    // With a message too: neither is saved.
    let request =
        SendMessageRequest::new(continuing(&created.id, "edit")).with_artifact_updates(vec![edit]);
    let error = handler.send_message(&v1_1(), request).await.unwrap_err();
    assert_eq!(error.code, error_code::INVALID_PARAMS);
    assert_eq!(get(&handler, &created.id).await, before);

    let done = send(
        &handler,
        SendMessageRequest::new(continuing(&created.id, "done")),
    )
    .await;
    assert_eq!(done.status.state, TaskState::Completed);
}

/// The message first, then the updates in list order, one generation each;
/// the executor sees the updates bound to the task.
#[tokio::test]
async fn a_message_and_its_artifacts_apply_in_order() {
    let handler = handler(Some(true));
    let created = created(&handler, "first", "first").await;
    let before = get(&handler, &created.id).await;
    let request = SendMessageRequest::new(continuing(&created.id, "two more"))
        .with_artifact_updates(vec![update("x", "x"), update("y", "y")]);
    send(&handler, request).await;

    let stored = get(&handler, &created.id).await;
    let base = before.generation.unwrap();
    let message = stored.timeline.iter().flatten().find(|entry| {
        matches!(&entry.entry, TimelineEntryKind::Message(m) if m.text() == Some("two more"))
    });
    assert_eq!(message.unwrap().generation, Some(base + 1));
    assert_eq!(artifact(&stored, "x").start_generation, Some(base + 2));
    assert_eq!(artifact(&stored, "y").start_generation, Some(base + 3));
    assert_eq!(status_text(&stored), Some("artifact-received:y"));
}

/// Each push a webhook receives, as the event it carries.
async fn start_hook() -> (String, tokio::sync::mpsc::UnboundedReceiver<StreamResponse>) {
    let (seen, receiver) = tokio::sync::mpsc::unbounded_channel();
    let hook = move |body: axum::body::Bytes| async move {
        seen.send(serde_json::from_slice(&body).unwrap()).unwrap();
        axum::http::StatusCode::OK
    };
    let app = axum::Router::new().route("/hook", axum::routing::post(hook));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    (format!("http://{address}/hook"), receiver)
}

fn pushing_handler() -> DefaultRequestHandler {
    #[cfg(feature = "rustls-tls")]
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    handler(Some(true)).with_push_notifications(
        InMemoryPushConfigStore::new(),
        HttpPushSender::new(Some(HttpPushSenderConfig {
            validate_urls: false,
            ..Default::default()
        })),
    )
}

fn pushed_to(url: &str) -> SendMessageConfiguration {
    let config = TaskPushNotificationConfig::new(String::new(), url);
    SendMessageConfiguration::default().with_task_push_notification_config(config)
}

/// A client's artifacts reach the task's webhooks on a later turn too, as
/// they do with the message that creates the task.
#[tokio::test]
async fn the_clients_artifacts_are_pushed_on_every_turn() {
    let (url, mut seen) = start_hook().await;
    let handler = pushing_handler();
    let request = SendMessageRequest::new(message("create"))
        .with_artifact_updates(vec![update("first", "one")])
        .with_configuration(pushed_to(&url));
    let created = send(&handler, request).await;
    let request =
        SendMessageRequest::from_artifact_updates(vec![to(&created, update("second", "two"))]);
    send(&handler, request).await;

    let mut pushed = Vec::new();
    while pushed.len() < 2 {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), seen.recv())
            .await
            .unwrap_or_else(|_| panic!("pushed only {pushed:?}"))
            .unwrap();
        if let StreamResponse::ArtifactUpdate(update) = event {
            pushed.push(update.artifact.artifact_id);
        }
    }
    pushed.sort();
    assert_eq!(pushed, ["first", "second"]);
}

/// A refused update leaves no webhook behind: the request's push config is
/// saved only once its message and artifacts are.
#[tokio::test]
async fn a_refused_update_registers_no_webhook() {
    let handler = pushing_handler();
    let created = send(&handler, SendMessageRequest::new(message("owned"))).await;
    let edit = to(&created, update("agent-artifact", "client edit"));
    let request = SendMessageRequest::new(continuing(&created.id, "edit"))
        .with_artifact_updates(vec![edit])
        .with_configuration(pushed_to("http://127.0.0.1:9/hook"));
    let error = handler.send_message(&v1_1(), request).await.unwrap_err();
    assert_eq!(error.code, error_code::INVALID_PARAMS);

    let request = ListTaskPushNotificationConfigsRequest::new(&created.id);
    let listed = handler.list_push_configs(&v1_1(), request).await.unwrap();
    assert!(listed.configs.is_empty(), "{listed:?}");
}
