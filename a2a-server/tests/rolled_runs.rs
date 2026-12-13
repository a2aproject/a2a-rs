// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! A turn's driver runs the executor again for input saved for the next
//! turn, and answers input while it works. Each request follows the run its
//! own input belongs to: a 1.0 caller is answered when its run ends, a
//! `Message` answer ends the requests whose input the run took, and an input
//! never outlives its caller or a canceled task.
//!
//! The executors are puppets: the test yields each run's events and reads its
//! inputs. Time is paused except where a webhook is really delivered.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use a2a::*;
use a2a_server::task_store::{StoredTask, TaskOrder, TaskVersion};
use a2a_server::{
    Admission, AgentExecutor, CallContext, DefaultRequestHandler, Delivery, ExecutorContext,
    HttpPushSender, HttpPushSenderConfig, InMemoryPushConfigStore, InMemoryTaskStore, Input,
    InputReceiver, InputView, PushConfigStore, RequestHandler, TaskStore,
};
use async_trait::async_trait;
use axum::extract::State;
use axum::http::StatusCode;
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;

type Events = BoxStream<'static, Result<StreamResponse, A2AError>>;

/// One run of the executor, which the test drives.
struct Run {
    message: Option<Message>,
    inputs: InputReceiver,
    /// Dropped when the run ends its stream.
    events: Option<mpsc::UnboundedSender<Result<StreamResponse, A2AError>>>,
    task_id: String,
    context_id: String,
}

impl Run {
    fn send(&self, event: StreamResponse) {
        self.events.as_ref().unwrap().send(Ok(event)).unwrap();
    }

    /// The run's first event for a new task.
    fn creates_task(&self) {
        let status = TaskStatus::new(TaskState::Working);
        self.send(StreamResponse::Task(Task::new(
            &self.task_id,
            &self.context_id,
            status,
        )));
    }

    /// A status update, which a task that exists takes.
    fn works(&self) {
        let status = TaskStatus::new(TaskState::Working);
        let update = TaskStatusUpdateEvent::new(&self.task_id, &self.context_id, status);
        self.send(StreamResponse::StatusUpdate(update));
    }

    /// The task waits for input.
    fn asks(&self) {
        let status = TaskStatus::new(TaskState::InputRequired);
        let update = TaskStatusUpdateEvent::new(&self.task_id, &self.context_id, status);
        self.send(StreamResponse::StatusUpdate(update));
    }

    fn answers(&self, text: &str) {
        let answer = Message::new(Role::Agent, vec![Part::text(text)]);
        self.send(StreamResponse::Message(answer));
    }

    fn end(&mut self) {
        self.events = None;
    }

    fn said(&self) -> Option<&str> {
        self.message.as_ref().and_then(Message::text)
    }

    /// The next live input, which the test waits for.
    async fn input(&mut self) -> Input {
        within(self.inputs.recv()).await.expect("an input")
    }

    fn unread(&mut self) -> usize {
        std::iter::from_fn(|| self.inputs.try_recv()).count()
    }
}

/// An executor that hands each run to the test. A message that starts with
/// `live` goes to the running turn, any other to the next turn.
struct Puppet {
    runs: mpsc::UnboundedSender<Run>,
}

impl AgentExecutor for Puppet {
    fn execute(&self, ctx: ExecutorContext) -> Events {
        let (events, receiver) = mpsc::unbounded_channel();
        let run = Run {
            message: ctx.message,
            inputs: ctx.inputs,
            events: Some(events),
            task_id: ctx.task_id,
            context_id: ctx.context_id,
        };
        let _ = self.runs.send(run);
        UnboundedReceiverStream::new(receiver).boxed()
    }

    fn cancel(&self, _: ExecutorContext) -> Events {
        stream::empty().boxed()
    }

    fn admit(&self, input: &InputView<'_>) -> Admission {
        let text = input.message().and_then(Message::text);
        let live = text.is_some_and(|text| text.starts_with("live"));
        let live = live || input.artifact_update().is_some();
        Admission::Accept(if live {
            Delivery::Live
        } else {
            Delivery::NextTurn
        })
    }
}

struct Fixture {
    handler: Arc<DefaultRequestHandler>,
    runs: mpsc::UnboundedReceiver<Run>,
}

impl Fixture {
    fn new() -> Self {
        Self::with(InMemoryTaskStore::new(), |handler| handler)
    }

    fn with(
        store: impl TaskStore,
        configure: impl FnOnce(DefaultRequestHandler) -> DefaultRequestHandler,
    ) -> Self {
        let (runs, receiver) = mpsc::unbounded_channel();
        let mut capabilities = AgentCapabilities::default();
        capabilities.user_artifacts = Some(true);
        let handler = DefaultRequestHandler::new(Puppet { runs }, store);
        let handler = configure(handler.with_capabilities(capabilities));
        Fixture {
            handler: Arc::new(handler),
            runs: receiver,
        }
    }

    async fn next_run(&mut self) -> Run {
        within(self.runs.recv()).await.expect("the executor ran")
    }

    /// Whether the executor has run again, once everything else has settled.
    async fn runs_again(&mut self) -> bool {
        settle().await;
        self.runs.try_recv().is_ok()
    }

    /// A new task for a caller that streams, whose run is working and whose
    /// task exists.
    async fn start(&mut self, ctx: &CallContext) -> (Events, Run) {
        let request = SendMessageRequest::new(user("one"));
        let stream = self.handler.send_streaming_message(ctx, request).await;
        let run = self.next_run().await;
        run.creates_task();
        settle().await;
        (stream.unwrap(), run)
    }

    /// A task that waits for input, and a stream of the turn that a message
    /// to it starts, whose run has yet to say anything.
    async fn continued(&mut self) -> (Events, Run) {
        let (first, mut run) = self.start(&v1_1()).await;
        run.asks();
        run.end();
        drop(first);
        settle().await;
        let stream = self.stream(&v1_1(), &run.task_id, "again").await;
        (stream, self.next_run().await)
    }

    async fn stream(&self, ctx: &CallContext, task_id: &str, text: &str) -> Events {
        let request = SendMessageRequest::new(user(text).with_task_id(task_id));
        self.handler
            .send_streaming_message(ctx, request)
            .await
            .unwrap()
    }
}

fn v1_0() -> CallContext {
    CallContext::default()
}

fn v1_1() -> CallContext {
    CallContext::default().with_version(A2AVersion::V1_1)
}

fn user(text: &str) -> Message {
    Message::new(Role::User, vec![Part::text(text)])
}

/// Bounds a wait, so a call that never returns fails the test.
async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("timed out")
}

/// Time for the server to settle: paused time moves only when nothing can go
/// on.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// What the stream carries until it ends, or until nothing comes for a
/// second; and whether it ended.
async fn drain(stream: &mut Events) -> (Vec<StreamResponse>, bool) {
    let mut events = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(1), stream.next()).await {
            Ok(Some(item)) => events.push(item.unwrap()),
            Ok(None) => return (events, true),
            Err(_) => return (events, false),
        }
    }
}

/// The texts of the `Message` answers among the events.
fn answers(events: &[StreamResponse]) -> Vec<&str> {
    let mut texts = Vec::new();
    for event in events {
        if let StreamResponse::Message(message) = event {
            texts.extend(message.text());
        }
    }
    texts
}

fn into_message(response: SendMessageResponse) -> Message {
    match response {
        SendMessageResponse::Message(message) => message,
        other => panic!("not a message: {other:?}"),
    }
}

/// A 1.0 caller's response ends with the run it started, not with a later run
/// that another caller's input started in the same turn.
#[tokio::test(start_paused = true)]
async fn a_1_0_caller_is_answered_when_its_own_run_ends() {
    for blocking in [true, false] {
        let mut fx = Fixture::new();
        let (answered, mut stream, mut run1) = if blocking {
            let handler = Arc::clone(&fx.handler);
            let call = tokio::spawn(async move {
                let request = SendMessageRequest::new(user("one"));
                handler.send_message(&v1_0(), request).await
            });
            let run = fx.next_run().await;
            run.creates_task();
            (Some(call), None, run)
        } else {
            let (stream, run) = fx.start(&v1_0()).await;
            (None, Some(stream), run)
        };
        settle().await;
        // A 1.1 caller's input for the next turn: it starts a run of its own.
        let _second = fx.stream(&v1_1(), &run1.task_id, "two").await;

        run1.end();
        let mut run2 = fx.next_run().await;
        assert_eq!(run2.said(), Some("two"));
        let ended = match (answered, stream.as_mut()) {
            (Some(call), _) => tokio::time::timeout(Duration::from_secs(1), call)
                .await
                .is_ok(),
            (_, Some(stream)) => drain(stream).await.1,
            _ => unreachable!(),
        };
        assert!(ended, "blocking={blocking}: held through the next run");
        run2.end();
    }
}

/// A rolled run's `Message` answer is the answer to the request whose input
/// started it, which it ends; another request's stream goes on.
#[tokio::test(start_paused = true)]
async fn a_rolled_runs_answer_ends_the_request_whose_input_started_it() {
    let mut fx = Fixture::new();
    let (mut first, mut run1) = fx.start(&v1_1()).await;
    let mut second = fx.stream(&v1_1(), &run1.task_id, "two").await;

    run1.end();
    let mut run2 = fx.next_run().await;
    assert_eq!(run2.said(), Some("two"));
    run2.answers("answer to two");
    run2.end();

    let (events, ended) = drain(&mut second).await;
    assert!(ended, "{events:?}");
    assert_eq!(answers(&events), ["answer to two"]);
    let (events, ended) = drain(&mut first).await;
    assert!(!ended && answers(&events).is_empty(), "{events:?}");
}

/// A live input the run took ends with the run's answer, for a streaming
/// caller as for a blocking one.
#[tokio::test(start_paused = true)]
async fn an_answer_ends_the_requests_whose_input_the_run_took() {
    for blocking in [false, true] {
        let mut fx = Fixture::new();
        let (mut first, mut run1) = fx.continued().await;
        let task_id = run1.task_id.clone();
        let (mut second, call) = if blocking {
            let handler = Arc::clone(&fx.handler);
            let call = tokio::spawn(async move {
                let request = SendMessageRequest::new(user("live two").with_task_id(task_id));
                handler.send_message(&v1_1(), request).await
            });
            (None, Some(call))
        } else {
            (Some(fx.stream(&v1_1(), &task_id, "live two").await), None)
        };
        assert_eq!(run1.input().await.message.unwrap().text(), Some("live two"));
        run1.answers("answer");
        run1.end();

        let (events, ended) = drain(&mut first).await;
        assert!(ended, "{events:?}");
        match (second.as_mut(), call) {
            (Some(second), _) => {
                let (events, ended) = drain(second).await;
                assert!(ended, "blocking={blocking}: {events:?}");
                assert_eq!(answers(&events), ["answer"]);
            }
            (_, Some(call)) => {
                let response = within(call).await.unwrap().unwrap();
                assert_eq!(into_message(response).text(), Some("answer"));
            }
            _ => unreachable!(),
        }
    }
}

/// A live input the run did not read is not answered by it: it runs next, and
/// its own answer ends it.
#[tokio::test(start_paused = true)]
async fn an_answer_leaves_a_live_input_the_run_did_not_read() {
    let mut fx = Fixture::new();
    let (mut first, mut run1) = fx.continued().await;
    let mut second = fx.stream(&v1_1(), &run1.task_id, "live two").await;
    run1.answers("answer one");
    run1.end();

    let (events, ended) = drain(&mut first).await;
    assert!(ended && answers(&events) == ["answer one"], "{events:?}");
    let (events, ended) = drain(&mut second).await;
    assert!(!ended && answers(&events).is_empty(), "{events:?}");

    let mut run2 = fx.next_run().await;
    assert_eq!(run2.said(), Some("live two"));
    run2.answers("answer two");
    run2.end();
    let (events, ended) = drain(&mut second).await;
    assert!(ended && answers(&events) == ["answer two"], "{events:?}");
}

/// What the test can make the store do.
#[derive(Default)]
struct Faults {
    /// Every read fails.
    fail_get: AtomicBool,
    /// Every write takes three seconds.
    slow_update: AtomicBool,
}

/// The store, shared with the test, which can make it fail or stall.
struct Rigged {
    store: Arc<InMemoryTaskStore>,
    faults: Arc<Faults>,
}

impl Rigged {
    fn new() -> (Self, Arc<InMemoryTaskStore>, Arc<Faults>) {
        Self::over(&Arc::new(InMemoryTaskStore::new()))
    }

    fn over(store: &Arc<InMemoryTaskStore>) -> (Self, Arc<InMemoryTaskStore>, Arc<Faults>) {
        let store = Arc::clone(store);
        let faults = Arc::new(Faults::default());
        let rigged = Rigged {
            store: Arc::clone(&store),
            faults: Arc::clone(&faults),
        };
        (rigged, store, faults)
    }
}

#[async_trait]
impl TaskStore for Rigged {
    async fn create(&self, task: &Task) -> Result<TaskVersion, A2AError> {
        self.store.create(task).await
    }

    async fn update(&self, task: &Task, expected: TaskVersion) -> Result<TaskVersion, A2AError> {
        if self.faults.slow_update.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        self.store.update(task, expected).await
    }

    async fn get(&self, task_id: &str) -> Result<Option<StoredTask>, A2AError> {
        if self.faults.fail_get.load(Ordering::SeqCst) {
            return Err(A2AError::internal("store unavailable"));
        }
        self.store.get(task_id).await
    }

    async fn list(
        &self,
        request: &ListTasksRequest,
        order: TaskOrder,
    ) -> Result<ListTasksResponse, A2AError> {
        self.store.list(request, order).await
    }

    async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
        self.store.begin_cancel(task_id).await
    }
}

/// A read of the task that fails as a run ends does not lose the input saved
/// for the next one: the run goes on from the task as last written.
#[tokio::test(start_paused = true)]
async fn a_failed_read_at_the_roll_does_not_drop_the_next_run() {
    let (store, _, faults) = Rigged::new();
    let mut fx = Fixture::with(store, |handler| handler);
    let (_first, mut run1) = fx.start(&v1_1()).await;
    let _second = fx.stream(&v1_1(), &run1.task_id, "two").await;

    faults.fail_get.store(true, Ordering::SeqCst);
    run1.end();
    settle().await;
    faults.fail_get.store(false, Ordering::SeqCst);
    let run2 = fx.next_run().await;
    assert_eq!(run2.said(), Some("two"));
}

/// A cancel that has committed CANCELED but not yet told the turn to stop
/// must not see the next run start on the task.
#[tokio::test(start_paused = true)]
async fn a_cancel_committed_before_the_next_run_stops_it() {
    let (rigged, store, _) = Rigged::new();
    let mut fx = Fixture::with(rigged, |handler| handler);
    let (_first, mut run1) = fx.start(&v1_1()).await;
    let _second = fx.stream(&v1_1(), &run1.task_id, "two").await;

    store.begin_cancel(&run1.task_id).await.unwrap();
    run1.end();
    assert!(!fx.runs_again().await, "a run started on a canceled task");
}

/// A push config store whose `list` is slow once told to be.
struct Slow {
    inner: InMemoryPushConfigStore,
    slow: Arc<AtomicBool>,
}

#[async_trait]
impl PushConfigStore for Slow {
    async fn save(
        &self,
        config: TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        self.inner.save(config).await
    }

    async fn get(&self, task_id: &str, id: &str) -> Result<TaskPushNotificationConfig, A2AError> {
        self.inner.get(task_id, id).await
    }

    async fn list(&self, task_id: &str) -> Result<Vec<TaskPushNotificationConfig>, A2AError> {
        if self.slow.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        self.inner.list(task_id).await
    }

    async fn delete(&self, task_id: &str, id: &str) -> Result<(), A2AError> {
        self.inner.delete(task_id, id).await
    }

    async fn delete_all(&self, task_id: &str) -> Result<(), A2AError> {
        self.inner.delete_all(task_id).await
    }
}

fn pushing(
    store: impl PushConfigStore,
) -> impl FnOnce(DefaultRequestHandler) -> DefaultRequestHandler {
    move |handler| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let sender = HttpPushSender::new(Some(HttpPushSenderConfig {
            validate_urls: false,
            ..Default::default()
        }));
        handler.with_push_notifications(store, sender)
    }
}

/// A turn whose driver is busy queuing an event's webhooks for five seconds.
async fn busy_driver() -> (Fixture, Run, Events) {
    let slow = Arc::new(AtomicBool::new(false));
    let store = Slow {
        inner: InMemoryPushConfigStore::new(),
        slow: Arc::clone(&slow),
    };
    let mut fx = Fixture::with(InMemoryTaskStore::new(), pushing(store));
    let (first, run) = fx.start(&v1_1()).await;
    slow.store(true, Ordering::SeqCst);
    run.works();
    settle().await;
    (fx, run, first)
}

async fn history(fx: &Fixture, task_id: &str) -> Vec<String> {
    let request = GetTaskRequest::new(task_id);
    let task = fx.handler.get_task(&v1_1(), request).await.unwrap();
    let said = task.history.iter().flatten();
    said.filter_map(Message::text).map(str::to_owned).collect()
}

/// An input whose caller has gone is neither saved nor delivered: its caller
/// would send it again.
#[tokio::test(start_paused = true)]
async fn an_input_whose_caller_gave_up_is_not_saved() {
    let (mut fx, mut run, _first) = busy_driver().await;
    let request = SendMessageRequest::new(user("live late").with_task_id(&run.task_id));
    let caller = v1_1();
    let call = fx.handler.send_streaming_message(&caller, request);
    let waited = tokio::time::timeout(Duration::from_secs(1), call).await;
    assert!(waited.is_err(), "the driver was meant to be busy");

    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(
        !history(&fx, &run.task_id)
            .await
            .contains(&"live late".into())
    );
    assert_eq!(run.unread(), 0);
    assert!(!fx.runs_again().await);
}

/// A caller with a deadline waits for the driver no longer than that.
#[tokio::test(start_paused = true)]
async fn an_input_waits_for_the_driver_no_longer_than_the_deadline() {
    let (fx, run, _first) = busy_driver().await;
    let started = tokio::time::Instant::now();
    let ctx = v1_1().with_deadline(started + Duration::from_secs(2));
    let request = SendMessageRequest::new(user("live late").with_task_id(&run.task_id));
    let call = fx.handler.send_streaming_message(&ctx, request);
    let result = tokio::time::timeout(Duration::from_secs(4), call).await;
    let result = result.expect("the wait outlived the deadline");
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_secs(3));

    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(
        !history(&fx, &run.task_id)
            .await
            .contains(&"live late".into())
    );
}

/// An input whose push config the store refuses is refused whole: the turn
/// neither saves nor reads it.
#[tokio::test(start_paused = true)]
async fn a_mid_turn_input_whose_push_config_is_refused_saves_nothing() {
    let mut fx = Fixture::with(
        InMemoryTaskStore::new(),
        pushing(InMemoryPushConfigStore::new()),
    );
    let (_first, mut run) = fx.start(&v1_1()).await;

    // An empty URL.
    let refused = TaskPushNotificationConfig::new(String::new(), String::new());
    let request = SendMessageRequest::new(user("live two").with_task_id(&run.task_id))
        .with_configuration(
            SendMessageConfiguration::default().with_task_push_notification_config(refused),
        );
    let caller = v1_1();
    let error = fx.handler.send_streaming_message(&caller, request).await;
    assert_eq!(error.err().unwrap().code, error_code::INVALID_PARAMS);

    settle().await;
    assert!(
        !history(&fx, &run.task_id)
            .await
            .contains(&"live two".into())
    );
    assert_eq!(run.unread(), 0);
}

/// Webhooks that a request registers get the request's own artifacts: the
/// config is saved before the turn pushes them.
#[tokio::test]
async fn a_mid_turn_inputs_artifacts_reach_its_own_webhook() {
    let (hook, mut seen) = {
        let (sender, receiver) = mpsc::unbounded_channel();
        async fn deliver(
            State(seen): State<mpsc::UnboundedSender<axum::body::Bytes>>,
            body: axum::body::Bytes,
        ) -> StatusCode {
            seen.send(body).unwrap();
            StatusCode::OK
        }
        let app = axum::Router::new()
            .route("/hook", axum::routing::post(deliver))
            .with_state(sender);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        (format!("http://{address}/hook"), receiver)
    };
    let mut fx = Fixture::with(
        InMemoryTaskStore::new(),
        pushing(InMemoryPushConfigStore::new()),
    );
    let (_first, run) = fx.start(&v1_1()).await;

    let artifact = Artifact::new("mine", vec![Part::text("from the client")]);
    let update = TaskArtifactUpdateEvent::new(&run.task_id, &run.context_id, artifact);
    let push = TaskPushNotificationConfig::new(String::new(), hook);
    let request = SendMessageRequest::new(user("live two").with_task_id(&run.task_id))
        .with_artifact_updates(vec![update])
        .with_configuration(
            SendMessageConfiguration::default().with_task_push_notification_config(push),
        );
    let second = fx.handler.send_streaming_message(&v1_1(), request).await;
    let _second = second.unwrap();

    let delivered = async {
        loop {
            let body = seen.recv().await.expect("the hook closed");
            if let Ok(StreamResponse::ArtifactUpdate(update)) = serde_json::from_slice(&body) {
                return update.artifact.artifact_id;
            }
        }
    };
    let delivered = tokio::time::timeout(Duration::from_secs(5), delivered).await;
    assert_eq!(delivered.expect("no artifact reached the webhook"), "mine");
}

/// A caller whose deadline passes while the driver saves its input is told it
/// was saved, not that it failed: a retry would send it twice.
#[tokio::test(start_paused = true)]
async fn a_deadline_that_passes_while_the_input_is_saved_does_not_fail_the_call() {
    let (store, _, faults) = Rigged::new();
    let mut fx = Fixture::with(store, |handler| handler);
    let (_first, run) = fx.start(&v1_1()).await;

    faults.slow_update.store(true, Ordering::SeqCst);
    let started = tokio::time::Instant::now();
    let ctx = v1_1().with_deadline(started + Duration::from_secs(1));
    let request = SendMessageRequest::new(user("live two").with_task_id(&run.task_id));
    let result = fx.handler.send_streaming_message(&ctx, request).await;
    assert!(
        result.is_ok(),
        "told it failed after {:?}",
        started.elapsed()
    );

    faults.slow_update.store(false, Ordering::SeqCst);
    assert!(
        history(&fx, &run.task_id)
            .await
            .contains(&"live two".into())
    );
}

/// An input is saved if and only if its call succeeded, whatever the deadline:
/// already past, or passing as the driver takes the input.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_input_is_saved_if_and_only_if_its_call_did_not_fail() {
    let mut fx = Fixture::new();
    let (_first, run) = fx.start(&v1_1()).await;
    let mut failed_saved = Vec::new();
    for round in 0..150_u64 {
        let text = format!("live {round}");
        // Past, or a few hundred microseconds ahead.
        let ahead = Duration::from_micros(round % 3 * 200);
        let deadline = tokio::time::Instant::now() + ahead;
        let ctx = v1_1().with_deadline(deadline);
        let request = SendMessageRequest::new(user(&text).with_task_id(&run.task_id));
        let result = fx.handler.send_streaming_message(&ctx, request).await;
        tokio::time::sleep(Duration::from_millis(3)).await;
        let saved = history(&fx, &run.task_id).await.contains(&text);
        if result.is_ok() != saved {
            failed_saved.push((text, result.is_ok(), saved));
        }
    }
    assert!(failed_saved.is_empty(), "{failed_saved:?}");
}

/// A push config store in which, right after a config is saved, another client
/// deletes it or cancels its task, once told to. The task's input is then
/// refused after its config was saved.
struct Racy {
    inner: Arc<InMemoryPushConfigStore>,
    tasks: Arc<InMemoryTaskStore>,
    delete: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
}

impl Racy {
    fn new(tasks: &Arc<InMemoryTaskStore>) -> (Self, Arc<InMemoryPushConfigStore>) {
        let inner = Arc::new(InMemoryPushConfigStore::new());
        let racy = Racy {
            inner: Arc::clone(&inner),
            tasks: Arc::clone(tasks),
            delete: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        (racy, inner)
    }
}

#[async_trait]
impl PushConfigStore for Racy {
    async fn save(
        &self,
        config: TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        let saved = self.inner.save(config).await?;
        if self.delete.swap(false, Ordering::SeqCst) {
            let id = saved.id.as_deref().unwrap();
            self.inner.delete(&saved.task_id, id).await.unwrap();
        }
        if self.cancel.swap(false, Ordering::SeqCst) {
            self.tasks.begin_cancel(&saved.task_id).await.unwrap();
        }
        Ok(saved)
    }

    async fn get(&self, task_id: &str, id: &str) -> Result<TaskPushNotificationConfig, A2AError> {
        self.inner.get(task_id, id).await
    }

    async fn list(&self, task_id: &str) -> Result<Vec<TaskPushNotificationConfig>, A2AError> {
        self.inner.list(task_id).await
    }

    async fn delete(&self, task_id: &str, id: &str) -> Result<(), A2AError> {
        self.inner.delete(task_id, id).await
    }

    async fn delete_all(&self, task_id: &str) -> Result<(), A2AError> {
        self.inner.delete_all(task_id).await
    }
}

/// A live input with a push config, which the turn's driver saves.
fn pushing_input(task_id: &str, config: TaskPushNotificationConfig) -> SendMessageRequest {
    let configuration =
        SendMessageConfiguration::default().with_task_push_notification_config(config);
    SendMessageRequest::new(user("live two").with_task_id(task_id))
        .with_configuration(configuration)
}

/// A refused input takes back no config it named: another client may have
/// deleted or changed it since it was saved, and the input would revive or
/// undo that.
#[tokio::test(start_paused = true)]
async fn a_refused_input_does_not_revive_a_config_another_client_deleted() {
    let tasks = Arc::new(InMemoryTaskStore::new());
    let (racy, configs) = Racy::new(&tasks);
    let (delete, cancel) = (Arc::clone(&racy.delete), Arc::clone(&racy.cancel));
    let (rigged, _, _) = Rigged::over(&tasks);
    let mut fx = Fixture::with(rigged, pushing(racy));
    let (_first, run) = fx.start(&v1_1()).await;
    let config = |url: &str| {
        let mut config = TaskPushNotificationConfig::new(&run.task_id, url);
        config.id = Some("hook".into());
        config
    };
    configs.save(config("http://a.example/hook")).await.unwrap();

    // After the driver saves the config, another client deletes it and the
    // task ends, so the input is refused.
    delete.store(true, Ordering::SeqCst);
    cancel.store(true, Ordering::SeqCst);
    let request = pushing_input(&run.task_id, config("http://b.example/hook"));
    let error = fx.handler.send_streaming_message(&v1_1(), request).await;
    assert!(error.is_err());
    assert!(configs.get(&run.task_id, "hook").await.is_err());
}

/// A refused input takes back the config it made, which no other call has.
#[tokio::test(start_paused = true)]
async fn a_refused_input_takes_back_the_config_it_made() {
    let tasks = Arc::new(InMemoryTaskStore::new());
    let (racy, configs) = Racy::new(&tasks);
    let cancel = Arc::clone(&racy.cancel);
    let (rigged, _, _) = Rigged::over(&tasks);
    let mut fx = Fixture::with(rigged, pushing(racy));
    let (_first, run) = fx.start(&v1_1()).await;

    cancel.store(true, Ordering::SeqCst);
    let made = TaskPushNotificationConfig::new(&run.task_id, "http://a.example/hook");
    let request = pushing_input(&run.task_id, made);
    let error = fx.handler.send_streaming_message(&v1_1(), request).await;
    assert!(error.is_err());
    assert!(configs.list(&run.task_id).await.unwrap().is_empty());
}
