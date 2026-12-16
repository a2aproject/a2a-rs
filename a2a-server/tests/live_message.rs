// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! `RequestHandler::send_live` (A2A 1.1, spec §3.1.12): an exchange bound to
//! one task, whose downlink follows the task and carries, to its caller
//! alone, a `StreamError` for each request the agent declines.
//!
//! The executor is a puppet: each run is handed to the test, which yields
//! its events and reads its inputs, so every order of events is the test's
//! and nothing sleeps.

use std::sync::Arc;
use std::time::Duration;

use a2a::*;
use a2a_server::{
    Admission, AgentExecutor, CallContext, DefaultRequestHandler, Delivery, ExecutorContext,
    HttpPushSender, HttpPushSenderConfig, InMemoryPushConfigStore, InMemoryTaskStore,
    InputReceiver, InputView, RequestHandler,
};
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;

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
    fn status(&self, state: TaskState) {
        let status = TaskStatus::new(state);
        let update = TaskStatusUpdateEvent::new(&self.task_id, &self.context_id, status);
        let event = StreamResponse::StatusUpdate(update);
        self.events.as_ref().unwrap().send(Ok(event)).unwrap();
    }

    fn end(&mut self) {
        self.events = None;
    }

    /// The text of the next live input, which the test waits for.
    async fn input(&mut self) -> String {
        let input = within(self.inputs.recv()).await.expect("an input");
        input.message.unwrap().text().unwrap().to_owned()
    }
}

/// An executor whose agent declines a message that starts with `no`, takes
/// others live while a turn runs, and leaves the rest for the next turn.
struct Puppet {
    runs: mpsc::UnboundedSender<Run>,
}

impl AgentExecutor for Puppet {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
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

    fn cancel(&self, _: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        stream::empty().boxed()
    }

    fn admit(&self, input: &InputView<'_>) -> Admission {
        let text = input.message().and_then(Message::text).unwrap_or_default();
        assert!(!text.starts_with("panic"), "the agent's admit panicked");
        if text.starts_with("no") {
            return Admission::decline(error_code::UNSUPPORTED_OPERATION, "not now");
        }
        if text.starts_with("bad") {
            return Admission::decline(error_code::INVALID_PARAMS, "bad input");
        }
        Admission::Accept(if input.turn_running() {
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
        let (runs, receiver) = mpsc::unbounded_channel();
        let mut capabilities = AgentCapabilities::default();
        capabilities.streaming = Some(true);
        #[cfg(feature = "rustls-tls")]
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let sender = HttpPushSender::new(Some(HttpPushSenderConfig {
            validate_urls: false,
            ..Default::default()
        }));
        let handler = DefaultRequestHandler::new(Puppet { runs }, InMemoryTaskStore::new())
            .with_capabilities(capabilities)
            .with_push_notifications(InMemoryPushConfigStore::new(), sender);
        Fixture {
            handler: Arc::new(handler),
            runs: receiver,
        }
    }

    async fn next_run(&mut self) -> Run {
        within(self.runs.recv()).await.expect("the executor ran")
    }

    /// Opens an exchange with `first`.
    async fn open(&self, first: StreamRequest) -> Exchange {
        self.open_with(Ok(first)).await
    }

    /// Opens an exchange whose uplink starts with `first`, readable or not.
    async fn open_with(&self, first: Result<StreamRequest, A2AError>) -> Exchange {
        let (uplink, requests) = mpsc::unbounded_channel();
        uplink.send(first).unwrap();
        let requests = UnboundedReceiverStream::new(requests).boxed();
        let downlink = self.handler.send_live(&v1_1(), requests).await.unwrap();
        Exchange {
            uplink: Some(uplink),
            downlink,
        }
    }

    /// A task whose turn asked for input and ended, which a message
    /// continues.
    async fn park(&mut self) -> Task {
        let (mut exchange, mut run, task) = self.start("start").await;
        run.status(TaskState::InputRequired);
        run.end();
        loop {
            let event = exchange.next().await.expect("the turn's question");
            if matches!(&event, StreamResponse::StatusUpdate(update)
                if update.status.state == TaskState::InputRequired)
            {
                break;
            }
        }
        task
    }

    /// Opens an exchange with a new task, and returns it with its run, which
    /// works.
    async fn start(&mut self, text: &str) -> (Exchange, Run, Task) {
        let mut exchange = self.open(send(user(text))).await;
        let run = self.next_run().await;
        run.status(TaskState::Working);
        let task = exchange.snapshot().await;
        assert!(matches!(
            exchange.next().await,
            Some(StreamResponse::StatusUpdate(_))
        ));
        (exchange, run, task)
    }

    async fn get(&self, task_id: &str) -> Task {
        let request = GetTaskRequest::new(task_id);
        self.handler.get_task(&v1_1(), request).await.unwrap()
    }
}

struct Exchange {
    uplink: Option<mpsc::UnboundedSender<Result<StreamRequest, A2AError>>>,
    downlink: BoxStream<'static, Result<StreamResponse, A2AError>>,
}

impl Exchange {
    fn request(&self, request: StreamRequest) {
        self.uplink.as_ref().unwrap().send(Ok(request)).unwrap();
    }

    /// A message to the task, whose id the request leaves out.
    fn say(&self, text: &str) {
        self.request(send(user(text)));
    }

    fn half_close(&mut self) {
        self.uplink = None;
    }

    async fn next(&mut self) -> Option<StreamResponse> {
        within(self.downlink.next()).await.map(Result::unwrap)
    }

    async fn snapshot(&mut self) -> Task {
        match self.next().await {
            Some(StreamResponse::Task(task)) => task,
            other => panic!("not a task: {other:?}"),
        }
    }

    async fn rejection(&mut self) -> StreamError {
        match self.next().await {
            Some(StreamResponse::Error(error)) => error,
            other => panic!("not a stream error: {other:?}"),
        }
    }

    /// What the downlink carries until it ends.
    async fn rest(&mut self) -> Vec<StreamResponse> {
        let mut rest = Vec::new();
        while let Some(event) = self.next().await {
            rest.push(event);
        }
        rest
    }
}

fn v1_1() -> CallContext {
    CallContext::default().with_version(A2AVersion::V1_1)
}

fn user(text: &str) -> Message {
    Message::new(Role::User, vec![Part::text(text)])
}

fn send(message: Message) -> StreamRequest {
    StreamRequest::new(StreamRequestPayload::Request(SendMessageRequest::new(
        message,
    )))
}

fn subscribe(task_id: &str) -> StreamRequest {
    StreamRequest::new(StreamRequestPayload::Subscribe(
        SubscribeToTaskRequest::new(task_id),
    ))
}

/// Bounds a wait, so a call that never returns fails the test.
async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("timed out")
}

fn is_error(event: &StreamResponse) -> bool {
    matches!(event, StreamResponse::Error(_))
}

/// The first request binds the exchange to a task: a request of its own
/// creates one, a later request that names none goes to it, and the
/// downlink follows the task across turns.
#[tokio::test(start_paused = true)]
async fn the_first_request_binds_the_exchange_to_one_task() {
    let mut fixture = Fixture::new();
    let (mut exchange, mut run, task) = fixture.start("start").await;
    assert_eq!(run.message.as_ref().and_then(Message::text), Some("start"));
    let history = task.history.iter().flatten();
    assert_eq!(
        history.filter_map(Message::text).collect::<Vec<_>>(),
        ["start"]
    );

    exchange.say("live 1");
    assert_eq!(run.input().await, "live 1");
    let saved = fixture.get(&task.id).await;
    assert_eq!(saved.history.as_ref().map(Vec::len), Some(2));

    // The turn asks for input and ends. The exchange stays bound to the
    // task, and its next message starts the next turn.
    run.status(TaskState::InputRequired);
    run.end();
    assert!(matches!(
        exchange.next().await,
        Some(StreamResponse::MessageUpdate(_))
    ));
    exchange.say("next turn");
    let mut next = fixture.next_run().await;
    assert_eq!(next.task_id, task.id);
    assert_eq!(
        next.message.as_ref().and_then(Message::text),
        Some("next turn")
    );
    next.status(TaskState::Completed);
    next.end();
    let rest = exchange.rest().await;
    assert!(rest.iter().all(|event| !is_error(event)), "{rest:?}");
    assert!(matches!(
        rest.last(),
        Some(StreamResponse::StatusUpdate(update)) if update.status.state == TaskState::Completed
    ));
}

/// An exchange that opens with `subscribe` attaches to the task and sends
/// nothing; a later message goes to that task.
#[tokio::test(start_paused = true)]
async fn an_exchange_can_open_with_subscribe() {
    let mut fixture = Fixture::new();
    let request = SendMessageRequest::new(user("start"))
        .with_configuration(SendMessageConfiguration::default().with_return_immediately(true));
    let (handler, caller) = (Arc::clone(&fixture.handler), v1_1());
    let call = handler.send_message(&caller, request);
    let (response, mut run) = tokio::join!(call, async {
        let run = within(fixture.runs.recv()).await.expect("the executor ran");
        run.status(TaskState::Working);
        run
    });
    let SendMessageResponse::Task(task) = response.unwrap() else {
        panic!("not a task");
    };

    let mut exchange = fixture.open(subscribe(&task.id)).await;
    assert_eq!(exchange.snapshot().await.id, task.id);
    exchange.say("live 1");
    assert_eq!(run.input().await, "live 1");

    // A subscribe to a task that does not exist fails the call.
    let (uplink, requests) = mpsc::unbounded_channel();
    uplink.send(Ok(subscribe("missing"))).unwrap();
    let requests = UnboundedReceiverStream::new(requests).boxed();
    let error = fixture.handler.send_live(&v1_1(), requests).await;
    assert_eq!(error.err().unwrap().code, error_code::TASK_NOT_FOUND);
}

/// The tenant a stream request names is the tenant of what it carries.
#[tokio::test]
async fn the_tenant_of_a_stream_request_is_the_tenant_of_its_payload() {
    let hook = |id: &str| {
        let push = TaskPushNotificationConfig::new(String::new(), "http://127.0.0.1:1/hook");
        let configuration = SendMessageConfiguration::default()
            .with_task_push_notification_config(push.with_id(id));
        SendMessageRequest::new(user("live")).with_configuration(configuration)
    };
    let mut fixture = Fixture::new();
    let first = StreamRequest::new(StreamRequestPayload::Request(hook("first")));
    let mut exchange = fixture.open(first.with_tenant("acme")).await;
    let mut run = fixture.next_run().await;
    run.status(TaskState::Working);
    let task = exchange.snapshot().await;
    let later = StreamRequest::new(StreamRequestPayload::Request(hook("later")));
    exchange.request(later.with_tenant("beta"));
    run.input().await;

    let list = ListTaskPushNotificationConfigsRequest::new(&task.id);
    let listed = fixture
        .handler
        .list_push_configs(&v1_1(), list)
        .await
        .unwrap();
    let tenant = |id: &str| {
        let config = listed.configs.iter().find(|c| c.id.as_deref() == Some(id));
        config.unwrap().tenant.clone()
    };
    assert_eq!(tenant("first").as_deref(), Some("acme"));
    assert_eq!(tenant("later").as_deref(), Some("beta"));
}

/// Only a failure of the call itself fails it: a first request that the
/// agent declines, or whose generation guard fails, is one `StreamError`, and
/// the call then ends. A task that does not exist fails the call.
#[tokio::test(start_paused = true)]
async fn a_declined_opening_is_a_stream_error_and_the_call_ends() {
    let mut fixture = Fixture::new();
    let parked = fixture.park().await;
    let declined = user("bad idea")
        .with_task_id(&parked.id)
        .with_message_id("opening-1");
    let mut exchange = fixture.open(send(declined)).await;
    let error = exchange.rejection().await;
    assert_eq!(error.code, "INVALID_ARGUMENT");
    assert_eq!(error.reference_id.as_deref(), Some("opening-1"));
    assert_eq!(error.task_id.as_deref(), Some(parked.id.as_str()));
    assert!(exchange.next().await.is_none());

    let stale = fixture.get(&parked.id).await.generation.unwrap() - 1;
    let guard = SendMessageConfiguration::default().with_if_generation_match(stale);
    let again =
        SendMessageRequest::new(user("again").with_task_id(&parked.id)).with_configuration(guard);
    let mut exchange = fixture
        .open(StreamRequest::new(StreamRequestPayload::Request(again)))
        .await;
    assert_eq!(exchange.rejection().await.code, "ABORTED");
    assert!(exchange.next().await.is_none());
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(fixture.runs.try_recv().is_err());

    let (uplink, requests) = mpsc::unbounded_channel();
    let elsewhere = user("hello").with_task_id("missing");
    uplink.send(Ok(send(elsewhere))).unwrap();
    let requests = UnboundedReceiverStream::new(requests).boxed();
    let error = fixture.handler.send_live(&v1_1(), requests).await;
    assert_eq!(error.err().unwrap().code, error_code::TASK_NOT_FOUND);
}

/// A request the agent declines is a `StreamError` for its caller that names
/// the message, and changes nothing: the task stays as it was, the stream
/// stays open, and the next request is taken.
#[tokio::test(start_paused = true)]
async fn a_declined_request_is_a_stream_error_and_the_exchange_goes_on() {
    let mut fixture = Fixture::new();
    let (mut exchange, mut run, task) = fixture.start("start").await;
    let before = fixture.get(&task.id).await;

    let declined = user("no thanks").with_message_id("declined-1");
    exchange.request(send(declined));
    let error = exchange.rejection().await;
    assert_eq!(error.code, "FAILED_PRECONDITION");
    assert_eq!(error.message.as_deref(), Some("not now"));
    assert_eq!(error.reference_id.as_deref(), Some("declined-1"));
    assert_eq!(error.task_id.as_deref(), Some(task.id.as_str()));
    assert_eq!(fixture.get(&task.id).await, before);

    exchange.say("live ok");
    assert_eq!(run.input().await, "live ok");
    run.status(TaskState::Completed);
    let rest = exchange.rest().await;
    assert!(rest.iter().all(|event| !is_error(event)), "{rest:?}");
}

/// A `subscribe` after the first request, a request that names another task,
/// and one of an unknown kind are rejected; the exchange stays open, and the
/// other task is not touched.
#[tokio::test(start_paused = true)]
async fn a_request_that_does_not_belong_is_rejected() {
    let mut fixture = Fixture::new();
    let (_other, _other_run, other_task) = fixture.start("other task").await;
    let before = fixture.get(&other_task.id).await;
    let (mut exchange, mut run, task) = fixture.start("start").await;

    exchange.request(subscribe(&task.id));
    let error = exchange.rejection().await;
    assert_eq!(error.code, "INVALID_ARGUMENT");
    assert!(error.message.unwrap().contains("first request"));

    let elsewhere = user("live elsewhere").with_task_id(&other_task.id);
    exchange.request(send(elsewhere));
    let error = exchange.rejection().await;
    assert_eq!(error.code, "INVALID_ARGUMENT");
    assert!(error.message.unwrap().contains(&task.id));
    assert_eq!(fixture.get(&other_task.id).await, before);

    // An artifact update names its task too.
    let artifact = Artifact::new("a1", vec![Part::text("mine")]);
    let update = TaskArtifactUpdateEvent::new(&other_task.id, &other_task.context_id, artifact);
    let updating =
        SendMessageRequest::new(user("live artifact")).with_artifact_updates(vec![update]);
    exchange.request(StreamRequest::new(StreamRequestPayload::Request(updating)));
    assert_eq!(exchange.rejection().await.code, "INVALID_ARGUMENT");

    // A payload this server cannot read is no reason to end the stream.
    let unreadable = A2AError::invalid_params("unrecognised stream request payload");
    exchange
        .uplink
        .as_ref()
        .unwrap()
        .send(Err(unreadable))
        .unwrap();
    let error = exchange.rejection().await;
    assert_eq!(error.code, "INVALID_ARGUMENT");
    assert_eq!(error.task_id.as_deref(), Some(task.id.as_str()));

    exchange.say("live still open");
    assert_eq!(run.input().await, "live still open");
    assert_eq!(fixture.get(&other_task.id).await, before);
}

/// A caller that does not read leaves the queue of its rejections full: the
/// next one is answered `RESOURCE_EXHAUSTED`, the ones after it are dropped,
/// and the stream stays open and takes what is accepted.
#[tokio::test(start_paused = true)]
async fn a_full_queue_of_rejections_answers_resource_exhausted() {
    let mut fixture = Fixture::new();
    let (mut exchange, mut run, task) = fixture.start("start").await;

    for number in 0..30 {
        let declined = user("no thanks").with_message_id(format!("declined-{number}"));
        exchange.request(send(declined));
    }
    exchange.say("live after");
    // The uplink is read in order: this input arrives after all the declines.
    assert_eq!(run.input().await, "live after");

    for number in 0..16 {
        let error = exchange.rejection().await;
        assert_eq!(error.reference_id, Some(format!("declined-{number}")));
    }
    let error = exchange.rejection().await;
    assert_eq!(error.code, "RESOURCE_EXHAUSTED");
    assert_eq!(error.task_id.as_deref(), Some(task.id.as_str()));

    // Nothing is queued behind it, and the exchange takes new rejections.
    assert!(matches!(
        exchange.next().await,
        Some(StreamResponse::MessageUpdate(_))
    ));
    exchange.request(send(user("no again")));
    assert_eq!(exchange.rejection().await.code, "FAILED_PRECONDITION");
    run.status(TaskState::Completed);
    let rest = exchange.rest().await;
    assert!(rest.iter().all(|event| !is_error(event)), "{rest:?}");
}

/// The marker for a full queue comes once for an overflow: a caller that
/// reads some of the queue sees no second one, and one that has read it all
/// and overflows again sees another.
#[tokio::test(start_paused = true)]
async fn the_marker_for_a_full_queue_comes_once_per_overflow() {
    let mut fixture = Fixture::new();
    let (mut exchange, mut run, _) = fixture.start("start").await;
    let decline =
        |number: usize| send(user("no thanks").with_message_id(format!("declined-{number}")));
    for number in 0..20 {
        exchange.request(decline(number));
    }
    exchange.say("live a");
    run.input().await;
    // One read makes room in the queue, and more declines come.
    let first = exchange.rejection().await;
    assert_eq!(first.reference_id.as_deref(), Some("declined-0"));
    for number in 20..25 {
        exchange.request(decline(number));
    }
    exchange.say("live b");
    run.input().await;
    let errors = rejections_until_updates(&mut exchange, 2).await;
    let markers = errors.iter().filter(|e| e.code == "RESOURCE_EXHAUSTED");
    assert_eq!((errors.len(), markers.count()), (16, 1), "{errors:?}");

    // The queue is read empty: the next overflow has a marker of its own.
    for number in 0..20 {
        exchange.request(decline(number));
    }
    exchange.say("live c");
    run.input().await;
    let errors = rejections_until_updates(&mut exchange, 1).await;
    let markers = errors.iter().filter(|e| e.code == "RESOURCE_EXHAUSTED");
    assert_eq!((errors.len(), markers.count()), (17, 1), "{errors:?}");
}

/// The `StreamError`s the downlink carries until it has carried `updates`
/// message updates.
async fn rejections_until_updates(exchange: &mut Exchange, updates: usize) -> Vec<StreamError> {
    let (mut errors, mut seen) = (Vec::new(), 0);
    while seen < updates {
        match exchange.next().await.expect("the downlink goes on") {
            StreamResponse::Error(error) => errors.push(error),
            StreamResponse::MessageUpdate(_) => seen += 1,
            _ => {}
        }
    }
    errors
}

/// A half-close ends the uplink only: the downlink goes on until the task is
/// terminal. A half-close before any request ends the call.
#[tokio::test(start_paused = true)]
async fn a_half_close_ends_the_uplink_and_not_the_downlink() {
    let mut fixture = Fixture::new();
    let (mut exchange, mut run, _) = fixture.start("start").await;
    exchange.say("live 1");
    exchange.half_close();
    assert_eq!(run.input().await, "live 1");
    run.status(TaskState::Working);
    assert!(matches!(
        exchange.next().await,
        Some(StreamResponse::MessageUpdate(_))
    ));
    assert!(matches!(
        exchange.next().await,
        Some(StreamResponse::StatusUpdate(_))
    ));
    run.status(TaskState::Completed);
    run.end();
    assert!(matches!(
        exchange.rest().await.last(),
        Some(StreamResponse::StatusUpdate(update)) if update.status.state == TaskState::Completed
    ));

    let (uplink, requests) = mpsc::unbounded_channel::<Result<StreamRequest, A2AError>>();
    drop(uplink);
    let requests = UnboundedReceiverStream::new(requests).boxed();
    let mut downlink = fixture.handler.send_live(&v1_1(), requests).await.unwrap();
    assert!(within(downlink.next()).await.is_none());
}

/// The downlink delivers a rejection as it is queued, and ends at a terminal
/// state.
#[tokio::test(start_paused = true)]
async fn the_downlink_ends_at_a_terminal_state() {
    let mut fixture = Fixture::new();
    let (mut exchange, mut run, _) = fixture.start("start").await;
    exchange.request(send(user("no thanks")));
    // The uplink is read in order: the decline is queued by now.
    exchange.say("live marker");
    assert_eq!(run.input().await, "live marker");
    run.status(TaskState::Completed);
    assert_eq!(exchange.rejection().await.code, "FAILED_PRECONDITION");
    let rest = exchange.rest().await;
    assert!(
        matches!(rest[0], StreamResponse::MessageUpdate(_)),
        "{rest:?}"
    );
    assert!(matches!(
        &rest[1..],
        [StreamResponse::StatusUpdate(update)] if update.status.state == TaskState::Completed
    ));
}

/// A request that cannot be read, sent before the agent has created the
/// task, is rejected after the snapshot, not before it.
#[tokio::test(start_paused = true)]
async fn a_rejection_does_not_go_before_the_opening_snapshot() {
    let mut fixture = Fixture::new();
    let mut exchange = fixture.open(send(user("start"))).await;
    let run = fixture.next_run().await;
    let unreadable = A2AError::invalid_params("unrecognised stream request payload");
    exchange
        .uplink
        .as_ref()
        .unwrap()
        .send(Err(unreadable))
        .unwrap();
    // Paused time moves on only when nothing else can: the request waits.
    tokio::time::sleep(Duration::from_secs(1)).await;
    run.status(TaskState::Working);
    exchange.snapshot().await;
    let rest = [exchange.next().await, exchange.next().await];
    let is_rejection = |event: &Option<StreamResponse>| matches!(event, Some(e) if is_error(e));
    assert_eq!(rest.iter().filter(|event| is_rejection(event)).count(), 1);
}

/// The task exists once the agent has spoken: a request sent before waits
/// for that, and is applied, not answered `NOT_FOUND`.
async fn a_request_sent_before_the_task_exists() {
    let mut fixture = Fixture::new();
    let mut exchange = fixture.open(send(user("start"))).await;
    exchange.say("live early");
    let mut run = fixture.next_run().await;
    // The agent takes its time: the request has all of it to be misapplied.
    tokio::time::sleep(Duration::from_millis(50)).await;
    run.status(TaskState::Working);
    let task = exchange.snapshot().await;
    assert_eq!(run.input().await, "live early");
    run.status(TaskState::Completed);
    let rest = exchange.rest().await;
    assert!(rest.iter().all(|event| !is_error(event)), "{rest:?}");
    let saved = fixture.get(&task.id).await;
    assert_eq!(saved.history.map(|history| history.len()), Some(2));
}

#[tokio::test(start_paused = true)]
async fn a_request_sent_before_the_task_exists_waits_for_it() {
    a_request_sent_before_the_task_exists().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_sent_before_the_task_exists_waits_for_it_on_threads() {
    a_request_sent_before_the_task_exists().await;
}

/// The downlink of a message that continues a task opens with the task, at
/// once: the agent has not spoken, and a declined request is answered.
#[tokio::test(start_paused = true)]
async fn a_continuation_opens_with_the_task_before_the_agent_speaks() {
    let mut fixture = Fixture::new();
    let parked = fixture.park().await;
    let again = user("again").with_task_id(&parked.id);
    let mut exchange = fixture.open(send(again)).await;
    let _run = fixture.next_run().await;
    let task = exchange.snapshot().await;
    assert_eq!(task.id, parked.id);
    let history = task.history.iter().flatten();
    assert_eq!(history.filter_map(Message::text).next_back(), Some("again"));

    exchange.request(send(user("no thanks")));
    assert_eq!(exchange.rejection().await.code, "FAILED_PRECONDITION");
}

/// An input that is accepted before the agent speaks is not the downlink's
/// first event: the task is.
async fn a_later_input_does_not_take_the_snapshots_place() {
    let mut fixture = Fixture::new();
    let parked = fixture.park().await;
    let again = user("again").with_task_id(&parked.id);
    let mut exchange = fixture.open(send(again)).await;
    let mut run = fixture.next_run().await;
    exchange.say("live early");
    exchange.snapshot().await;
    assert_eq!(run.input().await, "live early");
    run.status(TaskState::Completed);
    let rest = exchange.rest().await;
    assert!(
        matches!(rest[0], StreamResponse::MessageUpdate(_)),
        "{rest:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_later_input_does_not_take_the_snapshots_place_paused() {
    a_later_input_does_not_take_the_snapshots_place().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_later_input_does_not_take_the_snapshots_place_on_threads() {
    a_later_input_does_not_take_the_snapshots_place().await;
}

/// A subscribe that resumes at the task's generation has no snapshot to
/// wait for: a declined request is answered before any event.
#[tokio::test(start_paused = true)]
async fn a_resuming_subscribe_has_no_snapshot_to_wait_for() {
    let mut fixture = Fixture::new();
    let (_first, mut run, task) = fixture.start("start").await;
    let current = fixture.get(&task.id).await.generation.unwrap();
    let resume = SubscribeToTaskRequest::new(&task.id).with_last_seen_generation(current);
    let mut exchange = fixture
        .open(StreamRequest::new(StreamRequestPayload::Subscribe(resume)))
        .await;
    exchange.request(send(user("no thanks")));
    assert_eq!(exchange.rejection().await.code, "FAILED_PRECONDITION");
    exchange.say("live ok");
    assert_eq!(run.input().await, "live ok");
}

/// The length of the task's history once it stops growing.
async fn history_while_it_grows(fixture: &Fixture, task_id: &str) -> usize {
    let mut last = 0;
    loop {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let now = fixture.get(task_id).await.history.unwrap().len();
        if now == last {
            return now;
        }
        last = now;
    }
}

/// A caller that sends more than the downlink holds is slowed down, not cut
/// off: every request is applied, and the downlink carries each in order.
async fn a_burst_larger_than_the_buffers() {
    const BURST: usize = 150;
    let mut fixture = Fixture::new();
    let (mut exchange, mut run, task) = fixture.start("start").await;
    let task_id = task.id;
    for number in 0..BURST {
        exchange.say(&format!("live {number}"));
    }
    // Nobody reads yet: the exchange applies requests until the downlink is
    // full, and holds the rest.
    let applied = history_while_it_grows(&fixture, &task_id).await;
    assert!(applied < BURST, "applied {applied}");
    let inputs = async {
        for number in 0..BURST {
            assert_eq!(run.input().await, format!("live {number}"));
        }
    };
    let events = async {
        let mut updates = 0;
        while updates < BURST {
            match within(exchange.downlink.next()).await {
                Some(Ok(StreamResponse::MessageUpdate(_))) => updates += 1,
                Some(Ok(event)) => assert!(!is_error(&event), "{event:?}"),
                other => panic!("the downlink ended or failed: {other:?}"),
            }
        }
    };
    tokio::join!(inputs, events);
}

#[tokio::test(start_paused = true)]
async fn a_burst_larger_than_the_buffers_is_applied_whole() {
    a_burst_larger_than_the_buffers().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_larger_than_the_buffers_is_applied_whole_on_threads() {
    a_burst_larger_than_the_buffers().await;
}

/// A caller that leaves has no more of its requests applied: they wait for
/// room in a downlink that nobody reads, and the exchange ends.
async fn a_caller_that_leaves() {
    let mut fixture = Fixture::new();
    let (mut exchange, _run, task) = fixture.start("start").await;
    for number in 0..200 {
        exchange.say(&format!("live {number}"));
    }
    // Nobody reads: the exchange applies requests until the downlink is full.
    let applied = history_while_it_grows(&fixture, &task.id).await;
    assert!(applied < 200, "applied {applied}");

    exchange.downlink = stream::empty().boxed();
    exchange.uplink.as_ref().unwrap().closed().await;
    let after = fixture.get(&task.id).await.history.unwrap().len();
    assert_eq!(after, applied);
}

#[tokio::test(start_paused = true)]
async fn a_caller_that_leaves_has_no_more_requests_applied() {
    a_caller_that_leaves().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_caller_that_leaves_has_no_more_requests_applied_on_threads() {
    a_caller_that_leaves().await;
}

/// A first request that cannot be read is rejected with no task to name,
/// and the exchange waits for one that binds it.
#[tokio::test(start_paused = true)]
async fn an_unreadable_first_request_is_rejected_and_the_exchange_waits() {
    let mut fixture = Fixture::new();
    let unreadable = A2AError::invalid_params("unrecognised stream request payload");
    let mut exchange = fixture.open_with(Err(unreadable)).await;
    let error = exchange.rejection().await;
    assert_eq!(error.code, "INVALID_ARGUMENT");
    assert_eq!(error.task_id, None);
    // Nor does a second one bind it.
    let uplink = exchange.uplink.as_ref().unwrap();
    uplink.send(Err(A2AError::invalid_params("again"))).unwrap();
    let error = exchange.rejection().await;
    assert_eq!(error.message.as_deref(), Some("again"));

    exchange.say("start");
    let mut run = fixture.next_run().await;
    run.status(TaskState::Working);
    let task = exchange.snapshot().await;
    assert_eq!(task.status.state, TaskState::Submitted);
    exchange.say("live 1");
    assert_eq!(run.input().await, "live 1");
}

/// A half-close before a request binds the exchange ends the call, after the
/// rejections that were queued; a first request that binds and fails ends
/// it with that error.
#[tokio::test(start_paused = true)]
async fn an_exchange_that_never_binds_ends_the_call() {
    let fixture = Fixture::new();
    let unreadable = A2AError::invalid_params("unrecognised stream request payload");
    let mut exchange = fixture.open_with(Err(unreadable.clone())).await;
    exchange.half_close();
    assert_eq!(exchange.rejection().await.code, "INVALID_ARGUMENT");
    assert!(exchange.next().await.is_none());

    let mut exchange = fixture.open_with(Err(unreadable)).await;
    exchange.request(subscribe("missing"));
    assert_eq!(exchange.rejection().await.code, "INVALID_ARGUMENT");
    let error = within(exchange.downlink.next()).await.unwrap().unwrap_err();
    assert_eq!(error.code, error_code::TASK_NOT_FOUND);
    assert!(exchange.next().await.is_none());
}

/// An exchange that has not bound keeps the rejections as a bound one does:
/// sixteen, and a marker for the rest, which names no task.
#[tokio::test(start_paused = true)]
async fn an_exchange_that_has_not_bound_keeps_sixteen_rejections_and_a_marker() {
    let fixture = Fixture::new();
    let unreadable = A2AError::invalid_params("unrecognised stream request payload");
    let mut exchange = fixture.open_with(Err(unreadable.clone())).await;
    let uplink = exchange.uplink.as_ref().unwrap();
    for _ in 0..20 {
        uplink.send(Err(unreadable.clone())).unwrap();
    }
    // The exchange answers them all before the caller reads any.
    tokio::task::yield_now().await;
    for _ in 0..16 {
        assert_eq!(exchange.rejection().await.code, "INVALID_ARGUMENT");
    }
    let marker = exchange.rejection().await;
    assert_eq!(marker.code, "RESOURCE_EXHAUSTED");
    assert_eq!(marker.task_id, None);
    let more = tokio::time::timeout(Duration::from_secs(1), exchange.downlink.next()).await;
    assert!(more.is_err(), "the rest were dropped, not queued");
}

/// A request that binds an exchange after an unreadable one, and is declined
/// as it opens, is one more rejection, and the call then ends.
#[tokio::test(start_paused = true)]
async fn a_declined_opening_after_an_unreadable_request_ends_the_call() {
    let mut fixture = Fixture::new();
    let parked = fixture.park().await;
    let unreadable = A2AError::invalid_params("unrecognised stream request payload");
    let mut exchange = fixture.open_with(Err(unreadable)).await;
    let declined = user("bad idea")
        .with_task_id(&parked.id)
        .with_message_id("opening-1");
    exchange.request(send(declined));
    let unread = exchange.rejection().await;
    assert_eq!(
        (unread.code.as_str(), unread.task_id),
        ("INVALID_ARGUMENT", None)
    );
    let error = exchange.rejection().await;
    assert_eq!(error.code, "INVALID_ARGUMENT");
    assert_eq!(error.reference_id.as_deref(), Some("opening-1"));
    assert_eq!(error.task_id.as_deref(), Some(parked.id.as_str()));
    assert!(exchange.next().await.is_none());
}

/// An exchange that stops on a panic of the agent's ends its downlink with
/// an error, instead of reading on with no requests applied.
#[tokio::test(start_paused = true)]
async fn an_exchange_that_stops_on_a_panic_ends_the_downlink_with_an_error() {
    let mut fixture = Fixture::new();
    let (mut exchange, _run, _) = fixture.start("start").await;
    exchange.say("panic");
    let item = within(exchange.downlink.next()).await.unwrap();
    assert_eq!(item.unwrap_err().code, error_code::INTERNAL_ERROR);
    assert!(exchange.next().await.is_none());
}

/// Live messaging is 1.1: a 1.0 caller is refused before anything runs.
#[tokio::test(start_paused = true)]
async fn a_1_0_caller_is_refused() {
    let mut fixture = Fixture::new();
    let (uplink, requests) = mpsc::unbounded_channel();
    uplink.send(Ok(send(user("start")))).unwrap();
    let requests = UnboundedReceiverStream::new(requests).boxed();
    let error = fixture
        .handler
        .send_live(&CallContext::default(), requests)
        .await;
    assert_eq!(error.err().unwrap().code, error_code::VERSION_NOT_SUPPORTED);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(fixture.runs.try_recv().is_err());
}

/// Live messaging rides on streaming: an agent that declares it off refuses
/// the call, whether or not a request comes.
#[tokio::test(start_paused = true)]
async fn an_agent_that_declares_no_streaming_refuses_the_call() {
    let (runs, mut run_receiver) = mpsc::unbounded_channel();
    let mut capabilities = AgentCapabilities::default();
    capabilities.streaming = Some(false);
    let handler = DefaultRequestHandler::new(Puppet { runs }, InMemoryTaskStore::new())
        .with_capabilities(capabilities);
    let (uplink, requests) = mpsc::unbounded_channel();
    uplink.send(Ok(send(user("start")))).unwrap();
    let requests = UnboundedReceiverStream::new(requests).boxed();
    let error = handler.send_live(&v1_1(), requests).await;
    assert_eq!(error.err().unwrap().code, error_code::UNSUPPORTED_OPERATION);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(run_receiver.try_recv().is_err());

    let silence = stream::empty::<Result<StreamRequest, A2AError>>().boxed();
    let error = handler.send_live(&v1_1(), silence).await;
    assert_eq!(error.err().unwrap().code, error_code::UNSUPPORTED_OPERATION);
}

/// The refusal of a call waits for what the caller sends first: one that
/// answers before the caller has written reaches a gRPC peer as a reset
/// stream, not as the status.
#[tokio::test(start_paused = true)]
async fn a_refusal_waits_for_the_first_request() {
    let (runs, _runs) = mpsc::unbounded_channel();
    let mut capabilities = AgentCapabilities::default();
    capabilities.streaming = Some(false);
    let handler = DefaultRequestHandler::new(Puppet { runs }, InMemoryTaskStore::new())
        .with_capabilities(capabilities);
    let (uplink, requests) = mpsc::unbounded_channel();
    let requests = UnboundedReceiverStream::new(requests).boxed();
    let ctx = v1_1();
    let mut call = std::pin::pin!(handler.send_live(&ctx, requests));
    let early = tokio::time::timeout(Duration::from_secs(5), call.as_mut()).await;
    assert!(early.is_err(), "refused before the caller wrote");

    uplink.send(Ok(send(user("start")))).unwrap();
    let error = call.await;
    assert_eq!(error.err().unwrap().code, error_code::UNSUPPORTED_OPERATION);
}

/// A rejection is the caller's alone: another subscriber to the task, and
/// the webhook of the task, receive none. The webhook half only guards the
/// `Error` filter in `compat::push_event`: a rejection never enters the
/// task's own event stream.
#[tokio::test]
async fn a_rejection_reaches_neither_another_subscriber_nor_a_webhook() {
    let hook = axum::Router::new().route(
        "/hook",
        axum::routing::post(
            |axum::extract::State(seen): axum::extract::State<mpsc::UnboundedSender<Vec<u8>>>,
             body: axum::body::Bytes| async move {
                seen.send(body.to_vec()).unwrap();
            },
        ),
    );
    let (seen, mut pushed) = mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, hook.with_state(seen)).await });

    let mut fixture = Fixture::new();
    let push = TaskPushNotificationConfig::new(String::new(), url);
    let configuration =
        SendMessageConfiguration::default().with_task_push_notification_config(push);
    let opening = SendMessageRequest::new(user("start")).with_configuration(configuration);
    let mut exchange = fixture
        .open(StreamRequest::new(StreamRequestPayload::Request(opening)))
        .await;
    let run = fixture.next_run().await;
    run.status(TaskState::Working);
    let task = exchange.snapshot().await;
    exchange.next().await;
    let observer = fixture
        .handler
        .subscribe_to_task(&v1_1(), SubscribeToTaskRequest::new(&task.id))
        .await
        .unwrap();
    let observer = tokio::spawn(observer.collect::<Vec<_>>());

    exchange.request(subscribe(&task.id));
    exchange.request(send(user("no thanks")));
    assert_eq!(exchange.rejection().await.code, "INVALID_ARGUMENT");
    assert_eq!(exchange.rejection().await.code, "FAILED_PRECONDITION");
    run.status(TaskState::Completed);
    exchange.rest().await;

    let observed = observer.await.unwrap();
    assert!(observed.len() >= 2, "{observed:?}");
    assert!(
        observed
            .iter()
            .all(|event| !is_error(event.as_ref().unwrap()))
    );
    assert!(
        fixture
            .handler
            .drain_push_notifications(Duration::from_secs(10))
            .await
    );
    let mut count = 0;
    while let Ok(body) = pushed.try_recv() {
        let event: StreamResponse = serde_json::from_slice(&body).unwrap();
        assert!(!is_error(&event), "{event:?}");
        count += 1;
    }
    assert!(count > 0);
}

/// Each request's configuration is its own: a stale `ifGenerationMatch`
/// rejects that request, and the next, without one, is taken. A
/// `returnImmediately` on a later request changes nothing.
#[tokio::test(start_paused = true)]
async fn a_requests_configuration_applies_to_it_alone() {
    let mut fixture = Fixture::new();
    let (mut exchange, mut run, task) = fixture.start("start").await;
    let generation = task.generation.unwrap();

    let stale = SendMessageConfiguration::default().with_if_generation_match(generation - 1);
    let guarded = SendMessageRequest::new(user("live stale")).with_configuration(stale);
    exchange.request(StreamRequest::new(StreamRequestPayload::Request(guarded)));
    let error = exchange.rejection().await;
    assert_eq!(error.code, "ABORTED");

    let immediately = SendMessageConfiguration::default().with_return_immediately(true);
    let request = SendMessageRequest::new(user("live 1")).with_configuration(immediately);
    exchange.request(StreamRequest::new(StreamRequestPayload::Request(request)));
    assert_eq!(run.input().await, "live 1");
    assert_eq!(fixture.get(&task.id).await.history.unwrap().len(), 2);
}
