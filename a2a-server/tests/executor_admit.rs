// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! The agent decides on each input to its task (`AgentExecutor::admit`) and
//! takes live input on `ExecutorContext::inputs` (spec §3.1.12: an agent may
//! decline a single request and keep working; a client's update to an artifact
//! of the agent's is the agent's call).
//!
//! The executors here are puppets: each run is handed to the test, which
//! yields the run's events and reads its inputs, so every order of events is
//! the test's and nothing sleeps. Time is paused where a test only waits for
//! the server to settle.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use a2a::*;
use a2a_server::{
    Admission, AgentExecutor, CallContext, DefaultRequestHandler, Delivery, ExecutorContext,
    InMemoryTaskStore, Input, InputReceiver, InputView, RequestHandler,
};
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use tokio::sync::{Semaphore, mpsc};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_util::sync::CancellationToken;

/// One run of the executor, which the test drives.
struct Run {
    message: Option<Message>,
    artifact_updates: Vec<TaskArtifactUpdateEvent>,
    stored_task: Option<Task>,
    version: A2AVersion,
    inputs: InputReceiver,
    cancel: CancellationToken,
    /// Dropped when the run ends its stream.
    events: Option<mpsc::UnboundedSender<Result<StreamResponse, A2AError>>>,
    task_id: String,
    context_id: String,
}

/// The error that makes the executor's stream panic when it is read.
const PANICS: i32 = -1;

impl Run {
    fn send(&self, event: StreamResponse) {
        self.events.as_ref().unwrap().send(Ok(event)).unwrap();
    }

    fn status(&self, state: TaskState) {
        let status = TaskStatus::new(state);
        let update = TaskStatusUpdateEvent::new(&self.task_id, &self.context_id, status);
        self.send(StreamResponse::StatusUpdate(update));
    }

    /// An artifact of the agent's.
    fn artifact(&self, id: &str, text: &str) {
        let artifact = Artifact::new(id, vec![Part::text(text)]);
        let update = TaskArtifactUpdateEvent::new(&self.task_id, &self.context_id, artifact);
        self.send(StreamResponse::ArtifactUpdate(update));
    }

    /// Makes the executor panic.
    fn panics(&self) {
        let error = A2AError::new(PANICS, "the executor panicked");
        self.events.as_ref().unwrap().send(Err(error)).unwrap();
    }

    /// Ends the stream the executor returned.
    fn end(&mut self) {
        self.events = None;
    }

    /// The text of the message the run was given.
    fn said(&self) -> Option<&str> {
        self.message.as_ref().and_then(Message::text)
    }

    /// The next live input, which the test waits for.
    async fn input(&mut self) -> Input {
        within(self.inputs.recv()).await.expect("an input")
    }

    /// The texts of the live inputs the run has not read.
    fn unread(&mut self) -> Vec<String> {
        let mut unread = Vec::new();
        while let Some(input) = self.inputs.try_recv() {
            let message = input.message.as_ref();
            unread.push(message.and_then(Message::text).unwrap().to_owned());
        }
        unread
    }
}

/// Hands the run to the test; its stream ends when the run drops its events.
fn puppet(
    runs: &mpsc::UnboundedSender<Run>,
    ctx: ExecutorContext,
) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
    let (events, receiver) = mpsc::unbounded_channel();
    let run = Run {
        message: ctx.message,
        artifact_updates: ctx.artifact_updates,
        stored_task: ctx.stored_task,
        version: ctx.version,
        inputs: ctx.inputs,
        cancel: ctx.cancel,
        events: Some(events),
        task_id: ctx.task_id,
        context_id: ctx.context_id,
    };
    let _ = runs.send(run);
    UnboundedReceiverStream::new(receiver)
        .map(|item| match item {
            Err(error) if error.code == PANICS => panic!("{}", error.message),
            item => item,
        })
        .boxed()
}

/// An executor that keeps the default `admit`.
struct Plain {
    runs: mpsc::UnboundedSender<Run>,
}

impl AgentExecutor for Plain {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        puppet(&self.runs, ctx)
    }

    fn cancel(&self, _: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        stream::empty().boxed()
    }
}

type Decide = dyn Fn(&InputView<'_>) -> Admission + Send + Sync;

/// What `admit` was asked: whether a turn was running, and the text of the
/// message or the id of the artifact.
type Asked = Arc<Mutex<Vec<(bool, String)>>>;

/// An executor that decides with `decide`.
struct Deciding {
    runs: mpsc::UnboundedSender<Run>,
    decide: Box<Decide>,
    asked: Asked,
    /// Holds `cancel` until the test adds a permit, when there is one.
    cancel_gate: Option<Arc<Semaphore>>,
}

impl AgentExecutor for Deciding {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        puppet(&self.runs, ctx)
    }

    fn cancel(&self, _: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let Some(gate) = self.cancel_gate.clone() else {
            return stream::empty().boxed();
        };
        let held = stream::once(async move {
            let _ = gate.acquire().await;
            None::<Result<StreamResponse, A2AError>>
        });
        held.filter_map(|none| async move { none }).boxed()
    }

    fn admit(&self, input: &InputView<'_>) -> Admission {
        let subject = match (input.message(), input.artifact_update()) {
            (Some(message), _) => message.text().unwrap_or_default().to_owned(),
            (_, Some(update)) => update.artifact.artifact_id.clone(),
            _ => String::new(),
        };
        let turn_running = input.turn_running();
        self.asked.lock().unwrap().push((turn_running, subject));
        (self.decide)(input)
    }
}

struct Fixture {
    handler: Arc<DefaultRequestHandler>,
    runs: mpsc::UnboundedReceiver<Run>,
    asked: Asked,
}

fn handler(executor: impl AgentExecutor) -> Arc<DefaultRequestHandler> {
    let mut capabilities = AgentCapabilities::default();
    capabilities.user_artifacts = Some(true);
    let handler = DefaultRequestHandler::new(executor, InMemoryTaskStore::new());
    Arc::new(handler.with_capabilities(capabilities))
}

impl Fixture {
    fn plain() -> Self {
        let (runs, receiver) = mpsc::unbounded_channel();
        Fixture {
            handler: handler(Plain { runs }),
            runs: receiver,
            asked: Asked::default(),
        }
    }

    fn deciding(decide: impl Fn(&InputView<'_>) -> Admission + Send + Sync + 'static) -> Self {
        let (runs, receiver) = mpsc::unbounded_channel();
        let asked = Asked::default();
        let executor = Deciding {
            runs,
            decide: Box::new(decide),
            asked: Arc::clone(&asked),
            cancel_gate: None,
        };
        Fixture {
            handler: handler(executor),
            runs: receiver,
            asked,
        }
    }

    /// The agent's answer to a message is its text: `live ...` goes to the
    /// running turn, `no ...` is declined, anything else goes to the next
    /// turn. Artifact updates are allowed, to the next turn.
    fn by_text() -> Self {
        Self::deciding(|input| {
            let text = input.message().and_then(Message::text).unwrap_or_default();
            if text.starts_with("live") {
                Admission::Accept(Delivery::Live)
            } else if text.starts_with("no") {
                Admission::decline(error_code::UNSUPPORTED_OPERATION, "not now")
            } else {
                Admission::Accept(Delivery::NextTurn)
            }
        })
    }

    async fn next_run(&mut self) -> Run {
        within(self.runs.recv()).await.expect("the executor ran")
    }

    /// Whether the executor has run again, once everything else has settled.
    async fn runs_again(&mut self) -> bool {
        // Paused time moves only when no task can go on.
        tokio::time::sleep(Duration::from_secs(1)).await;
        self.runs.try_recv().is_ok()
    }

    /// Starts a task, whose first turn works, and returns it with its run.
    async fn start(&mut self) -> (Task, Run) {
        let request = SendMessageRequest::new(user("start")).with_configuration(immediately());
        let caller = v1_1();
        let call = self.handler.send_message(&caller, request);
        let (response, run) = tokio::join!(call, works(&mut self.runs));
        (into_task(response.unwrap()), run)
    }

    /// A message to `task_id`, which returns at once.
    async fn send(&self, task_id: &str, text: &str) -> Result<Task, A2AError> {
        let request = follow_up(task_id, text).with_configuration(immediately());
        let response = self.handler.send_message(&v1_1(), request).await;
        response.map(into_task)
    }

    /// A message to a task between turns, which starts the next one, as it
    /// works.
    async fn send_and_run(&mut self, task_id: &str, text: &str) -> (Task, Run) {
        let request = follow_up(task_id, text).with_configuration(immediately());
        let caller = v1_1();
        let call = self.handler.send_message(&caller, request);
        let (response, run) = tokio::join!(call, works(&mut self.runs));
        (into_task(response.unwrap()), run)
    }

    async fn get(&self, task_id: &str) -> Task {
        let request = GetTaskRequest::new(task_id);
        self.handler.get_task(&v1_1(), request).await.unwrap()
    }

    fn asked(&self) -> Vec<(bool, String)> {
        self.asked.lock().unwrap().clone()
    }
}

/// Takes the next run and reports it working.
async fn works(runs: &mut mpsc::UnboundedReceiver<Run>) -> Run {
    let run = within(runs.recv()).await.expect("the executor ran");
    run.status(TaskState::Working);
    run
}

fn v1_1() -> CallContext {
    CallContext::default().with_version(A2AVersion::V1_1)
}

fn v1_0() -> CallContext {
    CallContext::default()
}

fn user(text: &str) -> Message {
    Message::new(Role::User, vec![Part::text(text)])
}

fn follow_up(task_id: &str, text: &str) -> SendMessageRequest {
    SendMessageRequest::new(user(text).with_task_id(task_id))
}

fn immediately() -> SendMessageConfiguration {
    SendMessageConfiguration::default().with_return_immediately(true)
}

fn into_task(response: SendMessageResponse) -> Task {
    match response {
        SendMessageResponse::Task(task) => task,
        other => panic!("not a task: {other:?}"),
    }
}

/// Bounds a wait, so a call that never returns fails the test.
async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("timed out")
}

/// The texts of the task's history.
fn said(task: &Task) -> Vec<&str> {
    let history = task.history.iter().flatten();
    history.filter_map(Message::text).collect()
}

fn artifact<'a>(task: &'a Task, id: &str) -> &'a Artifact {
    let mut artifacts = task.artifacts.iter().flatten();
    artifacts
        .find(|artifact| artifact.artifact_id == id)
        .unwrap()
}

fn in_progress(error: &A2AError, task_id: &str) {
    assert_eq!(error.code, error_code::INVALID_REQUEST, "{error:?}");
    assert_eq!(
        error.message,
        format!("task execution is already in progress: {task_id}")
    );
}

/// An executor that keeps the default behaves as before: a message to a task
/// that works is refused as in progress, from a 1.0 and a 1.1 caller, unary
/// and streaming, with nothing saved; one to a task that waits starts the
/// next turn.
#[tokio::test(start_paused = true)]
async fn the_default_refuses_input_to_a_running_turn_as_before() {
    let mut fixture = Fixture::plain();
    let (task, mut run) = fixture.start().await;
    assert_eq!(run.version, A2AVersion::V1_1);
    let before = fixture.get(&task.id).await;

    for caller in [v1_0(), v1_1()] {
        let error = fixture
            .handler
            .send_message(&caller, follow_up(&task.id, "more"))
            .await;
        in_progress(&error.unwrap_err(), &task.id);
        let error = fixture
            .handler
            .send_streaming_message(&caller, follow_up(&task.id, "more"))
            .await;
        in_progress(&error.err().unwrap(), &task.id);
    }
    assert_eq!(fixture.get(&task.id).await, before);

    // The turn asks and ends: the reply starts the next turn.
    run.status(TaskState::InputRequired);
    run.end();
    assert!(!fixture.runs_again().await);
    let caller = v1_0();
    let call = fixture
        .handler
        .send_message(&caller, follow_up(&task.id, "answer"));
    let answering = async {
        let run = within(fixture.runs.recv()).await.unwrap();
        run.status(TaskState::Completed);
        run
    };
    let (response, next) = tokio::join!(call, answering);
    assert_eq!(
        into_task(response.unwrap()).status.state,
        TaskState::Completed
    );
    assert_eq!(next.said(), Some("answer"));
    assert_eq!(next.version, A2AVersion::V1_0);
}

/// A decline saves nothing and is the error of the call, unary or streaming,
/// while a turn runs and between turns, and the turn goes on.
#[tokio::test(start_paused = true)]
async fn a_decline_saves_nothing_and_keeps_the_turn() {
    let mut fixture = Fixture::by_text();
    let (task, mut run) = fixture.start().await;
    let before = fixture.get(&task.id).await;

    let error = fixture.send(&task.id, "no thanks").await.unwrap_err();
    assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
    assert_eq!(error.message, "not now");
    let request = follow_up(&task.id, "no, really");
    let error = fixture
        .handler
        .send_streaming_message(&v1_1(), request)
        .await;
    assert_eq!(error.err().unwrap().message, "not now");
    assert_eq!(fixture.get(&task.id).await, before);
    assert!(run.unread().is_empty());

    // The turn goes on: it takes live input after the declines.
    fixture.send(&task.id, "live ok").await.unwrap();
    assert_eq!(run.input().await.message.unwrap().text(), Some("live ok"));

    // Between turns the agent declines too, and then starts the next turn.
    run.status(TaskState::InputRequired);
    run.end();
    assert!(!fixture.runs_again().await);
    let saved = fixture.get(&task.id).await;
    let error = fixture.send(&task.id, "no again").await.unwrap_err();
    assert_eq!(error.message, "not now");
    assert_eq!(fixture.get(&task.id).await.generation, saved.generation);
    assert!(!fixture.runs_again().await);
    let (_, next) = fixture.send_and_run(&task.id, "yes").await;
    assert_eq!(next.said(), Some("yes"));

    let subjects = |running| {
        let asked = fixture.asked();
        let asked = asked.iter().filter(|(turn, _)| *turn == running);
        asked.map(|(_, text)| text.clone()).collect::<Vec<_>>()
    };
    assert_eq!(
        subjects(true),
        ["no thanks", "no, really", "live ok"],
        "{:?}",
        fixture.asked()
    );
    assert_eq!(subjects(false), ["no again", "yes"]);
}

/// A message the agent takes live is saved at once, reaches the running turn
/// on `ctx.inputs` and not a new execution, and is reported to a 1.1
/// subscriber as a `MessageUpdate` and to a 1.0 one as nothing (ACTS
/// STREAM-MSGUPD-001, -002).
#[tokio::test(start_paused = true)]
async fn a_live_message_reaches_the_running_turn() {
    let mut fixture = Fixture::by_text();
    let (task, mut run) = fixture.start().await;
    let subscribe = |caller: CallContext| {
        let handler = Arc::clone(&fixture.handler);
        let request = SubscribeToTaskRequest::new(&task.id);
        async move { handler.subscribe_to_task(&caller, request).await.unwrap() }
    };
    let (mut new, mut old) = (subscribe(v1_1()).await, subscribe(v1_0()).await);
    assert!(matches!(
        new.next().await,
        Some(Ok(StreamResponse::Task(_)))
    ));
    assert!(matches!(
        old.next().await,
        Some(Ok(StreamResponse::Task(_)))
    ));

    let saved = fixture.send(&task.id, "live 1").await.unwrap();
    assert_eq!(said(&saved), ["start", "live 1"]);
    assert_eq!(saved.generation, Some(task.generation.unwrap() + 1));
    assert_eq!(fixture.get(&task.id).await, saved);

    let input = run.input().await;
    assert_eq!(input.message.unwrap().text(), Some("live 1"));
    assert_eq!(input.generation, saved.generation);
    assert_eq!(input.version, A2AVersion::V1_1);
    assert!(run.unread().is_empty());

    run.status(TaskState::Completed);
    let new: Vec<_> = new.map(Result::unwrap).collect().await;
    let old: Vec<_> = old.map(Result::unwrap).collect().await;
    let updates: Vec<_> = new
        .iter()
        .filter_map(|event| match event {
            StreamResponse::MessageUpdate(update) => Some(update),
            _ => None,
        })
        .collect();
    assert_eq!(updates.len(), 1, "{new:?}");
    assert_eq!(updates[0].message.text(), Some("live 1"));
    assert_eq!(updates[0].generation, saved.generation);
    assert!(updates[0].timestamp.is_some());
    assert!(
        old.iter()
            .all(|event| !matches!(event, StreamResponse::MessageUpdate(_))),
        "{old:?}"
    );
    assert!(!fixture.runs_again().await);
    let done = fixture.get(&task.id).await;
    assert_eq!(done.status.state, TaskState::Completed);
    assert_eq!(said(&done), ["start", "live 1"]);
}

/// A call that does not return at once, unary or streaming, follows the task
/// from the input on: the unary one returns when the turn it joined ends.
#[tokio::test(start_paused = true)]
async fn a_live_call_follows_the_turn_it_joined() {
    let mut fixture = Fixture::by_text();
    let (task, mut run) = fixture.start().await;

    let caller = v1_1();
    let call = fixture
        .handler
        .send_message(&caller, follow_up(&task.id, "live unary"));
    let finishing = async {
        assert_eq!(
            run.input().await.message.unwrap().text(),
            Some("live unary")
        );
        run.status(TaskState::Completed);
    };
    let (response, ()) = tokio::join!(call, finishing);
    let done = into_task(response.unwrap());
    assert_eq!(done.status.state, TaskState::Completed);
    assert_eq!(said(&done), ["start", "live unary"]);

    let (task, mut run) = fixture.start().await;
    let request = follow_up(&task.id, "live streamed");
    let caller = v1_1();
    let stream = fixture.handler.send_streaming_message(&caller, request);
    let mut stream = stream.await.unwrap();
    // It opens with the task, which holds the input.
    let Some(Ok(StreamResponse::Task(opening))) = stream.next().await else {
        panic!("the stream did not open with the task");
    };
    assert_eq!(said(&opening), ["start", "live streamed"]);
    assert_eq!(
        run.input().await.message.unwrap().text(),
        Some("live streamed")
    );
    run.status(TaskState::Completed);
    let rest: Vec<_> = stream.map(Result::unwrap).collect().await;
    assert!(
        matches!(rest.last(), Some(StreamResponse::StatusUpdate(update))
            if update.status.state == TaskState::Completed),
        "{rest:?}"
    );
}

/// Live input still unread when the turn ends rolls into the next turn: its
/// first is the next turn's message and the others are its inputs, in the order
/// they arrived in. Each is in the task's history once.
#[tokio::test(start_paused = true)]
async fn unread_live_input_rolls_into_the_next_turn() {
    let mut fixture = Fixture::by_text();
    let (task, mut run) = fixture.start().await;
    for text in ["live a", "live b", "live c"] {
        fixture.send(&task.id, text).await.unwrap();
    }
    // The turn reads the first, asks for input and ends.
    assert_eq!(run.input().await.message.unwrap().text(), Some("live a"));
    run.status(TaskState::InputRequired);
    run.end();

    let mut next = fixture.next_run().await;
    assert_eq!(next.said(), Some("live b"));
    assert_eq!(next.version, A2AVersion::V1_1);
    let stored = next.stored_task.as_ref().unwrap();
    assert_eq!(said(stored), ["start", "live a", "live b", "live c"]);
    assert_eq!(next.unread(), ["live c"]);

    next.status(TaskState::Working);
    next.status(TaskState::Completed);
    assert!(!fixture.runs_again().await);
    let done = fixture.get(&task.id).await;
    assert_eq!(said(&done), ["start", "live a", "live b", "live c"]);
    assert_eq!(done.status.state, TaskState::Completed);
}

/// Input still unread when a turn ends the task has no turn to roll into: it is
/// saved, and the task stays as the turn left it.
#[tokio::test(start_paused = true)]
async fn unread_input_does_not_outlive_a_finished_task() {
    let mut fixture = Fixture::by_text();
    let (task, mut run) = fixture.start().await;
    fixture.send(&task.id, "live late").await.unwrap();
    fixture.send(&task.id, "later").await.unwrap();
    run.status(TaskState::Completed);
    run.end();
    assert!(!fixture.runs_again().await);
    let done = fixture.get(&task.id).await;
    assert_eq!(done.status.state, TaskState::Completed);
    assert_eq!(said(&done), ["start", "live late", "later"]);
}

/// A message the agent leaves for the next turn is saved now, is not on
/// `ctx.inputs`, and starts the next turn when this one ends; a live input
/// that arrived after it follows it.
#[tokio::test(start_paused = true)]
async fn a_message_for_the_next_turn_waits_for_this_one_to_end() {
    let mut fixture = Fixture::by_text();
    let (task, mut run) = fixture.start().await;
    let saved = fixture.send(&task.id, "later").await.unwrap();
    assert_eq!(said(&saved), ["start", "later"]);
    assert!(run.unread().is_empty(), "not on the running turn's inputs");
    fixture.send(&task.id, "live after").await.unwrap();
    run.status(TaskState::InputRequired);
    assert!(!fixture.runs_again().await, "the turn has not ended");
    run.end();

    let mut next = fixture.next_run().await;
    assert_eq!(next.said(), Some("later"));
    assert_eq!(next.unread(), ["live after"]);
    next.status(TaskState::Completed);
    assert!(!fixture.runs_again().await);
    let done = fixture.get(&task.id).await;
    assert_eq!(said(&done), ["start", "later", "live after"]);
}

/// The inputs of one request are delivered together, live only if each was
/// accepted live; the next turn gets its message and its artifact updates.
#[tokio::test(start_paused = true)]
async fn a_request_is_live_only_if_each_input_is() {
    let mut fixture = Fixture::deciding(|input| match input.artifact_update() {
        Some(_) => Admission::Accept(Delivery::NextTurn),
        None => Admission::Accept(Delivery::Live),
    });
    let (task, mut run) = fixture.start().await;
    let update = TaskArtifactUpdateEvent::new("", "", Artifact::new("a", vec![Part::text("x")]));
    let request = follow_up(&task.id, "both")
        .with_artifact_updates(vec![update])
        .with_configuration(immediately());
    let saved = fixture
        .handler
        .send_message(&v1_1(), request)
        .await
        .unwrap();
    assert_eq!(said(&into_task(saved)), ["start", "both"]);
    assert!(run.unread().is_empty());
    run.status(TaskState::InputRequired);
    run.end();

    let next = fixture.next_run().await;
    assert_eq!(next.said(), Some("both"));
    assert_eq!(next.artifact_updates.len(), 1);
    assert_eq!(next.artifact_updates[0].task_id, task.id);
    assert_eq!(
        artifact(next.stored_task.as_ref().unwrap(), "a").role,
        Some(Role::User)
    );
}

/// An update to an artifact of the agent's reaches `admit`, which decides
/// (UA-3): one it allows is applied and keeps the agent's role (ACTS
/// CORE-USERART-011), one it refuses is InvalidParams with nothing saved
/// (CORE-USERART-010).
#[tokio::test(start_paused = true)]
async fn the_agent_decides_on_an_update_to_its_artifact() {
    let mut fixture = Fixture::deciding(|input| {
        let update = input.artifact_update();
        match update.map(|update| update.artifact.artifact_id.as_str()) {
            Some("owned") => Admission::decline(error_code::INVALID_PARAMS, "mine"),
            _ => Admission::Accept(Delivery::NextTurn),
        }
    });
    let (task, mut run) = fixture.start().await;
    run.artifact("shared", "agent text");
    run.artifact("owned", "agent text");
    run.status(TaskState::InputRequired);
    run.end();
    assert!(!fixture.runs_again().await);
    let created = fixture.get(&task.id).await;

    let update = |id: &str| {
        let artifact = Artifact::new(id, vec![Part::text("client edit")]);
        TaskArtifactUpdateEvent::new(&task.id, &created.context_id, artifact)
    };
    let refused = SendMessageRequest::from_artifact_updates(vec![update("owned")]);
    let error = fixture.handler.send_message(&v1_1(), refused).await;
    assert_eq!(error.unwrap_err().message, "mine");
    assert_eq!(
        artifact(&fixture.get(&task.id).await, "owned").parts[0].as_text(),
        Some("agent text")
    );
    assert!(!fixture.runs_again().await);

    let allowed = SendMessageRequest::from_artifact_updates(vec![update("shared")])
        .with_configuration(immediately());
    let caller = v1_1();
    let call = fixture.handler.send_message(&caller, allowed);
    let (response, next) = tokio::join!(call, works(&mut fixture.runs));
    response.unwrap();
    assert_eq!(next.message, None);
    assert_eq!(next.artifact_updates.len(), 1);
    let stored = fixture.get(&task.id).await;
    let shared = artifact(&stored, "shared");
    assert_eq!(shared.parts[0].as_text(), Some("client edit"));
    assert_eq!(shared.role, Some(Role::Agent));
    assert_eq!(
        artifact(&stored, "owned").parts[0].as_text(),
        Some("agent text")
    );
    let asked = fixture.asked();
    assert_eq!(asked[0], (false, "owned".to_owned()));
    assert_eq!(asked[1], (false, "shared".to_owned()));
}

/// A 1.0 caller's message to a turn that runs is refused as in progress even
/// when the agent would take it live, and `admit` is not asked.
#[tokio::test(start_paused = true)]
async fn a_1_0_caller_is_not_admitted_to_a_running_turn() {
    let mut fixture = Fixture::by_text();
    let (task, run) = fixture.start().await;
    let error = fixture
        .handler
        .send_message(&v1_0(), follow_up(&task.id, "live 1.0"))
        .await;
    in_progress(&error.unwrap_err(), &task.id);
    assert!(fixture.asked().is_empty());
    assert_eq!(said(&fixture.get(&task.id).await), ["start"]);
    drop(run);
}

/// A turn whose executor panicked takes no input: the message is refused as in
/// progress, and `admit` is not asked about a turn that is gone.
#[tokio::test(start_paused = true)]
async fn an_input_to_a_turn_whose_executor_panicked_is_refused_as_in_progress() {
    let mut fixture = Fixture::by_text();
    let (task, run) = fixture.start().await;
    run.panics();
    assert!(!fixture.runs_again().await);
    let error = fixture.send(&task.id, "live late").await;
    in_progress(&error.unwrap_err(), &task.id);
    assert!(fixture.asked().is_empty());
}

/// What an executor yields stays the agent's to say: a `MessageUpdate` after a
/// live input is still an invalid agent response, as without one.
#[tokio::test(start_paused = true)]
async fn a_message_update_from_the_executor_is_still_invalid() {
    let mut fixture = Fixture::by_text();
    let (task, mut run) = fixture.start().await;
    let mut events = fixture
        .handler
        .subscribe_to_task(&v1_1(), SubscribeToTaskRequest::new(&task.id))
        .await
        .unwrap();
    fixture.send(&task.id, "live echo").await.unwrap();
    let input = run.input().await;
    let echo = TaskMessageUpdateEvent::new(&task.id, &task.context_id, input.message.unwrap());
    run.send(StreamResponse::MessageUpdate(echo));

    let mut last = None;
    while let Some(item) = events.next().await {
        last = Some(item);
    }
    let error = last.unwrap().unwrap_err();
    assert_eq!(error.code, error_code::INVALID_AGENT_RESPONSE);
    assert_eq!(fixture.get(&task.id).await.status.state, TaskState::Failed);
}

/// `ifGenerationMatch` holds for input to a running turn: a stale generation
/// is refused as such with nothing saved, the current one is taken.
#[tokio::test(start_paused = true)]
async fn a_live_message_names_the_generation_it_expects() {
    let mut fixture = Fixture::by_text();
    let (task, run) = fixture.start().await;
    let generation = fixture.get(&task.id).await.generation.unwrap();
    let with = |generation| {
        let configuration = immediately().with_if_generation_match(generation);
        follow_up(&task.id, "live gen").with_configuration(configuration)
    };
    let stale = fixture
        .handler
        .send_message(&v1_1(), with(generation - 1))
        .await;
    assert_eq!(
        stale.unwrap_err().code,
        error_code::TASK_GENERATION_MISMATCH
    );
    assert_eq!(said(&fixture.get(&task.id).await), ["start"]);

    let taken = fixture
        .handler
        .send_message(&v1_1(), with(generation))
        .await;
    assert_eq!(said(&into_task(taken.unwrap())), ["start", "live gen"]);
    // The task moved on: the same generation is stale now.
    let again = fixture
        .handler
        .send_message(&v1_1(), with(generation))
        .await;
    assert_eq!(
        again.unwrap_err().code,
        error_code::TASK_GENERATION_MISMATCH
    );
    drop(run);
}

/// A message sent as the turn ends is never lost: whichever the driver sees
/// first, the end of the run or the input, the message is saved once and the
/// executor runs again with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_input_as_the_turn_ends_starts_the_next_turn() {
    for round in 0..300 {
        let mut fixture = Fixture::by_text();
        let (task, mut run) = fixture.start().await;
        let call = tokio::spawn({
            let handler = Arc::clone(&fixture.handler);
            let request = follow_up(&task.id, "live racing").with_configuration(immediately());
            async move { handler.send_message(&v1_1(), request).await }
        });
        // The run ends after the call has gone as far as it has.
        for _ in 0..round % 6 {
            tokio::task::yield_now().await;
        }
        run.end();

        // Taken live and rolled over, or sent to the next turn: it runs.
        let next = works(&mut fixture.runs).await;
        let response = within(call).await.unwrap();
        response.unwrap_or_else(|error| panic!("round {round}: {error:?}"));
        assert_eq!(next.said(), Some("live racing"), "round {round}");
        next.status(TaskState::Completed);
        let done = loop {
            let done = fixture.get(&task.id).await;
            if done.status.state == TaskState::Completed {
                break done;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(said(&done), ["start", "live racing"], "round {round}");
        assert!(fixture.runs.try_recv().is_err(), "round {round}");
    }
}

/// A cancel that has committed stops the turn from rolling into another run
/// of the executor, though the agent is still cancelling and the task shows
/// CANCELED to no one yet.
#[tokio::test(start_paused = true)]
async fn a_cancel_in_progress_stops_the_next_run() {
    let gate = Arc::new(Semaphore::new(0));
    let (runs, receiver) = mpsc::unbounded_channel();
    let executor = Deciding {
        runs,
        decide: Box::new(|_| Admission::Accept(Delivery::NextTurn)),
        asked: Asked::default(),
        cancel_gate: Some(Arc::clone(&gate)),
    };
    let mut fixture = Fixture {
        handler: handler(executor),
        runs: receiver,
        asked: Asked::default(),
    };
    let (task, mut run) = fixture.start().await;
    fixture.send(&task.id, "later").await.unwrap();

    let handler = Arc::clone(&fixture.handler);
    let id = task.id.clone();
    let cancel = tokio::spawn(async move {
        let request = CancelTaskRequest::new(&id);
        handler.cancel_task(&v1_1(), request).await
    });
    // The turn is told to stop; the agent has not finished cancelling.
    within(run.cancel.cancelled()).await;
    run.end();
    assert!(
        !fixture.runs_again().await,
        "the turn ran on after a cancel"
    );

    gate.add_permits(1);
    let canceled = within(cancel).await.unwrap().unwrap();
    assert_eq!(canceled.status.state, TaskState::Canceled);
    assert!(!fixture.runs_again().await);
}
