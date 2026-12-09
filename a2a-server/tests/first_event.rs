// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! The executor's first event decides whether a task exists (§3.1.1): a
//! task, status or artifact event creates it, a Message answers without one.

use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use a2a::*;
use a2a_server::{
    AgentExecutor, CallContext, DefaultRequestHandler, ExecutorContext, HttpPushSender,
    HttpPushSenderConfig, InMemoryPushConfigStore, InMemoryTaskStore, RequestHandler,
};
use futures::stream::{self, BoxStream, Stream, StreamExt};
use tokio::sync::Notify;
use tokio::time::timeout;

/// One step of a scripted execution.
enum Step {
    /// Waits for the gate before the next step.
    Wait(Arc<Notify>),
    Emit(Box<Result<StreamResponse, A2AError>>),
}

type Script = dyn Fn(&ExecutorContext) -> Vec<Step> + Send + Sync;

/// What a test observes of its executor's runs.
#[derive(Clone, Default)]
struct Probe {
    /// The task id of each execution, in order.
    ids: Arc<Mutex<Vec<TaskId>>>,
    started: Arc<Notify>,
    /// Notified once the handler drops an execution's stream, which it does
    /// when it is done with the execution.
    ended: Arc<Notify>,
}

impl Probe {
    fn last_id(&self) -> TaskId {
        self.ids
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("no execution")
    }

    async fn end(&self) {
        within(self.ended.notified()).await;
    }
}

struct Scripted {
    script: Box<Script>,
    probe: Probe,
}

/// An executor stream that notifies `ended` when dropped.
struct Ended {
    events: BoxStream<'static, Result<StreamResponse, A2AError>>,
    ended: Arc<Notify>,
}

impl Stream for Ended {
    type Item = Result<StreamResponse, A2AError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.events.poll_next_unpin(cx)
    }
}

impl Drop for Ended {
    fn drop(&mut self) {
        self.ended.notify_one();
    }
}

impl AgentExecutor for Scripted {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        self.probe.ids.lock().unwrap().push(ctx.task_id.clone());
        self.probe.started.notify_one();
        let steps = (self.script)(&ctx);
        let events = stream::unfold(steps.into_iter(), |mut steps| async move {
            loop {
                match steps.next()? {
                    Step::Wait(gate) => gate.notified().await,
                    Step::Emit(item) => return Some((*item, steps)),
                }
            }
        });
        Box::pin(Ended {
            events: events.boxed(),
            ended: self.probe.ended.clone(),
        })
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        Box::pin(stream::iter([Ok(status(&ctx, TaskState::Canceled))]))
    }
}

fn handler(
    script: impl Fn(&ExecutorContext) -> Vec<Step> + Send + Sync + 'static,
) -> (DefaultRequestHandler, Probe) {
    let probe = Probe::default();
    let executor = Scripted {
        script: Box::new(script),
        probe: probe.clone(),
    };
    // Pushes go to a local webhook that answers at once (`hook_url`).
    let sender = HttpPushSender::new(Some(HttpPushSenderConfig {
        validate_urls: false,
        ..Default::default()
    }));
    let handler = DefaultRequestHandler::new(executor, InMemoryTaskStore::new())
        .with_push_notifications(InMemoryPushConfigStore::new(), sender);
    (handler, probe)
}

fn status(ctx: &ExecutorContext, state: TaskState) -> StreamResponse {
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
        task_id: ctx.task_id.clone(),
        context_id: ctx.context_id.clone(),
        status: TaskStatus {
            state,
            message: None,
            timestamp: None,
        },
        metadata: None,
    })
}

fn task(ctx: &ExecutorContext, state: TaskState) -> StreamResponse {
    StreamResponse::Task(Task {
        id: ctx.task_id.clone(),
        context_id: ctx.context_id.clone(),
        status: TaskStatus {
            state,
            message: None,
            timestamp: None,
        },
        artifacts: None,
        history: ctx.message.clone().map(|message| vec![message]),
        metadata: None,
    })
}

fn artifact(ctx: &ExecutorContext, id: &str, append: bool) -> StreamResponse {
    StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
        task_id: ctx.task_id.clone(),
        context_id: ctx.context_id.clone(),
        artifact: Artifact {
            artifact_id: id.into(),
            name: None,
            description: None,
            parts: vec![Part::text("part")],
            metadata: None,
            extensions: None,
        },
        append: Some(append),
        last_chunk: None,
        metadata: None,
    })
}

fn answer() -> StreamResponse {
    StreamResponse::Message(Message::new(Role::Agent, vec![Part::text("answer")]))
}

fn emit(event: StreamResponse) -> Step {
    Step::Emit(Box::new(Ok(event)))
}

#[derive(Clone, Copy, Debug)]
enum Mode {
    Blocking,
    ReturnImmediately,
    Streaming,
}

const MODES: [Mode; 3] = [Mode::Blocking, Mode::ReturnImmediately, Mode::Streaming];

/// A webhook that answers 200 at once, shared by every test here. Windows
/// takes about a second to refuse a closed port, which would stall turns.
fn hook_url() -> &'static str {
    static URL: OnceLock<String> = OnceLock::new();
    URL.get_or_init(|| {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the webhook");
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        // Its own runtime: each test's runtime ends with the test.
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                let app = axum::Router::new().fallback(|| async { axum::http::StatusCode::OK });
                axum::serve(listener, app).await.unwrap();
            });
        });
        url
    })
}

fn push_config(id: &str) -> TaskPushNotificationConfig {
    TaskPushNotificationConfig {
        task_id: String::new(),
        url: hook_url().into(),
        id: Some(id.into()),
        token: None,
        authentication: None,
        tenant: None,
    }
}

fn request(mode: Mode, text: &str, task_id: Option<&str>, config: &str) -> SendMessageRequest {
    SendMessageRequest {
        message: Message {
            task_id: task_id.map(Into::into),
            ..Message::new(Role::User, vec![Part::text(text)])
        },
        configuration: Some(SendMessageConfiguration {
            accepted_output_modes: None,
            task_push_notification_config: Some(push_config(config)),
            history_length: None,
            return_immediately: Some(matches!(mode, Mode::ReturnImmediately)),
        }),
        metadata: None,
        tenant: None,
    }
}

/// What a send answers, as stream items: a unary response is one item.
async fn send(
    handler: &DefaultRequestHandler,
    mode: Mode,
    request: SendMessageRequest,
) -> Vec<Result<StreamResponse, A2AError>> {
    let ctx = CallContext::default();
    if let Mode::Streaming = mode {
        return match handler.send_streaming_message(&ctx, request).await {
            Ok(stream) => within(stream.collect()).await,
            Err(error) => vec![Err(error)],
        };
    }
    let response = handler.send_message(&ctx, request).await;
    vec![response.map(|response| match response {
        SendMessageResponse::Task(task) => StreamResponse::Task(task),
        SendMessageResponse::Message(message) => StreamResponse::Message(message),
    })]
}

async fn within<T>(future: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(5), future)
        .await
        .expect("timed out")
}

async fn get_task(handler: &DefaultRequestHandler, id: &str) -> Result<Task, A2AError> {
    let request = GetTaskRequest {
        id: id.into(),
        history_length: None,
        tenant: None,
    };
    handler.get_task(&CallContext::default(), request).await
}

async fn push_config_ids(handler: &DefaultRequestHandler, task_id: &str) -> Vec<String> {
    let request = ListTaskPushNotificationConfigsRequest {
        task_id: task_id.into(),
        page_size: None,
        page_token: None,
        tenant: None,
    };
    let listed = handler
        .list_push_configs(&CallContext::default(), request)
        .await
        .unwrap();
    listed
        .configs
        .into_iter()
        .filter_map(|config| config.id)
        .collect()
}

/// No task, and no push config for the execution's task id.
async fn assert_nothing_stored(handler: &DefaultRequestHandler, id: &str, case: &str) {
    let request = ListTasksRequest {
        context_id: None,
        status: None,
        page_size: None,
        page_token: None,
        history_length: None,
        status_timestamp_after: None,
        include_artifacts: None,
        tenant: None,
    };
    let listed = handler
        .list_tasks(&CallContext::default(), request)
        .await
        .unwrap();
    assert!(listed.tasks.is_empty(), "{case}: {:?}", listed.tasks);
    let error = get_task(handler, id).await.unwrap_err();
    assert_eq!(error.code, error_code::TASK_NOT_FOUND, "{case}");
    assert!(push_config_ids(handler, id).await.is_empty(), "{case}");
}

fn texts(task: &Task) -> Vec<&str> {
    task.history
        .iter()
        .flatten()
        .filter_map(Message::text)
        .collect()
}

/// A Message answer persists nothing on any send mode: no task, no client
/// message, no push config. An event after it changes nothing either.
#[tokio::test]
async fn a_message_answer_persists_nothing() {
    for late_event in [false, true] {
        for mode in MODES {
            let (handler, probe) = handler(move |ctx| {
                let mut steps = vec![emit(answer())];
                if late_event {
                    steps.push(emit(artifact(ctx, "late", false)));
                }
                steps
            });
            let items = send(&handler, mode, request(mode, "hi", None, "cfg-1")).await;
            let case = format!("{mode:?}, late event {late_event}");
            assert!(
                matches!(&items[..], [Ok(StreamResponse::Message(_))]),
                "{case}: {items:?}"
            );
            probe.end().await;
            assert_nothing_stored(&handler, &probe.last_id(), &case).await;
        }
    }
}

/// A task, status or artifact event first creates the task, with the
/// client's message and the request's push config.
#[tokio::test]
async fn the_first_task_event_creates_the_task() {
    type First = fn(&ExecutorContext) -> StreamResponse;
    let firsts: [(&str, First); 3] = [
        ("task", |ctx| task(ctx, TaskState::Working)),
        ("status", |ctx| status(ctx, TaskState::Working)),
        ("artifact", |ctx| artifact(ctx, "a-1", false)),
    ];
    for (name, first) in firsts {
        for mode in MODES {
            let (handler, probe) =
                handler(move |ctx| vec![emit(first(ctx)), emit(status(ctx, TaskState::Completed))]);
            let items = send(&handler, mode, request(mode, "hi", None, "cfg-1")).await;
            let case = format!("{name} first, {mode:?}");
            assert!(
                matches!(items.first(), Some(Ok(StreamResponse::Task(_)))),
                "{case}: {items:?}"
            );
            probe.end().await;

            let id = probe.last_id();
            let stored = get_task(&handler, &id).await.unwrap();
            assert_eq!(stored.status.state, TaskState::Completed, "{case}");
            assert_eq!(texts(&stored), ["hi"], "{case}");
            let artifacts = stored.artifacts.as_ref().map_or(0, Vec::len);
            assert_eq!(artifacts, usize::from(name == "artifact"), "{case}");
            assert_eq!(push_config_ids(&handler, &id).await, ["cfg-1"], "{case}");
        }
    }
}

/// Until its first event, the task is not found: not by GetTask,
/// CancelTask, SubscribeToTask or a message continuing it.
#[tokio::test]
async fn a_task_not_created_yet_is_not_found() {
    let gate = Arc::new(Notify::new());
    let (handler, probe) = handler({
        let gate = gate.clone();
        move |ctx| {
            vec![
                Step::Wait(gate.clone()),
                emit(status(ctx, TaskState::Working)),
                emit(status(ctx, TaskState::Completed)),
            ]
        }
    });
    let ctx = CallContext::default();
    let stream = handler
        .send_streaming_message(&ctx, request(Mode::Streaming, "hi", None, "cfg-1"))
        .await
        .unwrap();
    within(probe.started.notified()).await;
    let id = probe.last_id();

    let not_found = |result: Result<(), A2AError>, call: &str| {
        let error = result.expect_err(call);
        assert_eq!(error.code, error_code::TASK_NOT_FOUND, "{call}");
    };
    not_found(get_task(&handler, &id).await.map(drop), "GetTask");
    let cancel = CancelTaskRequest {
        id: id.clone(),
        metadata: None,
        tenant: None,
    };
    not_found(
        handler.cancel_task(&ctx, cancel).await.map(drop),
        "CancelTask",
    );
    let subscribe = SubscribeToTaskRequest {
        id: id.clone(),
        tenant: None,
    };
    let subscribed = handler.subscribe_to_task(&ctx, subscribe).await;
    not_found(subscribed.map(drop), "SubscribeToTask");
    let continued = request(Mode::Blocking, "more", Some(&id), "cfg-2");
    not_found(
        handler.send_message(&ctx, continued).await.map(drop),
        "SendMessage",
    );
    assert_nothing_stored(&handler, &id, "before the first event").await;

    gate.notify_one();
    let items: Vec<_> = within(stream.collect::<Vec<_>>()).await;
    assert!(
        matches!(
            &items[..],
            [
                Ok(StreamResponse::Task(_)),
                Ok(StreamResponse::StatusUpdate(_)),
                Ok(StreamResponse::StatusUpdate(_))
            ]
        ),
        "{items:?}"
    );
    probe.end().await;
    let stored = get_task(&handler, &id).await.unwrap();
    assert_eq!(stored.status.state, TaskState::Completed);
}

/// `returnImmediately` returns "after creating the task" (§3.2.2): the
/// task as its first event left it, while the execution goes on.
#[tokio::test]
async fn return_immediately_returns_the_task_its_first_event_creates() {
    let gate = Arc::new(Notify::new());
    let (handler, probe) = handler({
        let gate = gate.clone();
        move |ctx| {
            vec![
                emit(status(ctx, TaskState::Working)),
                Step::Wait(gate.clone()),
                emit(status(ctx, TaskState::Completed)),
            ]
        }
    });
    let mode = Mode::ReturnImmediately;
    let items = send(&handler, mode, request(mode, "hi", None, "cfg-1")).await;
    let [Ok(StreamResponse::Task(returned))] = &items[..] else {
        panic!("expected a task: {items:?}");
    };
    assert_eq!(returned.status.state, TaskState::Working);
    let stored = get_task(&handler, &returned.id).await.unwrap();
    assert_eq!(stored.status.state, TaskState::Working);

    gate.notify_one();
    probe.end().await;
    let stored = get_task(&handler, &returned.id).await.unwrap();
    assert_eq!(stored.status.state, TaskState::Completed);
}

/// An execution that fails before its first event creates nothing: the
/// caller gets the error, and no task or push config is left behind.
#[tokio::test]
async fn a_failure_before_the_first_event_leaves_nothing() {
    type Failing = fn(&ExecutorContext) -> Vec<Step>;
    let cases: [(&str, Failing, i32); 3] = [
        (
            "executor error",
            |_| vec![Step::Emit(Box::new(Err(A2AError::internal("boom"))))],
            error_code::INTERNAL_ERROR,
        ),
        (
            "no event",
            |_| Vec::new(),
            error_code::INVALID_AGENT_RESPONSE,
        ),
        (
            "unappliable event",
            |ctx| vec![emit(artifact(ctx, "unknown", true))],
            error_code::INVALID_AGENT_RESPONSE,
        ),
    ];
    for (name, script, code) in cases {
        for mode in MODES {
            let (handler, probe) = handler(script);
            let items = send(&handler, mode, request(mode, "hi", None, "cfg-1")).await;
            let case = format!("{name}, {mode:?}");
            assert!(
                matches!(&items[..], [Err(error)] if error.code == code),
                "{case}: {items:?}"
            );
            probe.end().await;
            assert_nothing_stored(&handler, &probe.last_id(), &case).await;
        }
    }
}

/// A continuation is unchanged: its task exists, a Message answer leaves it
/// as it was, and the request's push config is saved for it up front.
#[tokio::test]
async fn a_continuation_keeps_its_task() {
    let (handler, probe) = handler(|ctx| match ctx.message.as_ref().and_then(Message::text) {
        Some("ask") => vec![emit(status(ctx, TaskState::InputRequired))],
        Some("done") => vec![emit(status(ctx, TaskState::Completed))],
        _ => vec![emit(answer())],
    });
    let mode = Mode::Blocking;
    let items = send(&handler, mode, request(mode, "ask", None, "cfg-0")).await;
    let [Ok(StreamResponse::Task(asked))] = &items[..] else {
        panic!("expected a task: {items:?}");
    };
    probe.end().await;

    let mut expected = vec!["cfg-0".to_owned()];
    for (turn, mode) in MODES.into_iter().enumerate() {
        let config = format!("cfg-{}", turn + 1);
        let chat = request(mode, "chat", Some(&asked.id), &config);
        let items = send(&handler, mode, chat).await;
        assert!(
            matches!(&items[..], [Ok(StreamResponse::Message(_))]),
            "{mode:?}: {items:?}"
        );
        probe.end().await;
        assert_eq!(probe.last_id(), asked.id, "{mode:?}");
        let stored = get_task(&handler, &asked.id).await.unwrap();
        assert_eq!(stored.status.state, TaskState::InputRequired, "{mode:?}");
        expected.push(config);
        let mut ids = push_config_ids(&handler, &asked.id).await;
        ids.sort();
        assert_eq!(ids, expected, "{mode:?}");
    }

    let done = request(mode, "done", Some(&asked.id), "cfg-0");
    let items = send(&handler, mode, done).await;
    assert!(
        matches!(&items[..], [Ok(StreamResponse::Task(task))] if task.status.state == TaskState::Completed),
        "{items:?}"
    );
}
