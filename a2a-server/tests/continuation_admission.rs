// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

// Admission of a message that continues a task (A2A v1.0.0 §3.4.3: "Agents can request additional
// input mid-processing by transitioning a task to the `input-required` state"; "The client
// continues the interaction by sending a new message with the same `taskId`").
//
// The handler reads the task, checks that it is not terminal, and registers the execution some
// awaits later. Two answers to one question must not both be executed: the second must not run
// against a question the first one consumed. A reply sent as soon as the question is visible must
// not be refused because the asking turn's executor has yet to end its stream.

use a2a::{
    A2AError, CancelTaskRequest, GetTaskRequest, ListTasksRequest, ListTasksResponse, Message,
    Part, Role, SendMessageConfiguration, SendMessageRequest, SendMessageResponse, StreamResponse,
    Task, TaskState, TaskStatus, TaskStatusUpdateEvent,
};
use a2a_server::task_store::TaskVersion;
use a2a_server::{
    AgentExecutor, DefaultRequestHandler, ExecutorContext, InMemoryTaskStore, RequestHandler,
    ServiceParams, TaskStore,
};
use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, oneshot};

/// One executor call: the answer's text and the task state the executor was given.
#[derive(Debug, Clone)]
struct Call {
    text: String,
    // Read through `Debug` in the failure message.
    #[allow(dead_code)]
    stored_state: Option<TaskState>,
}

/// Asks a question on the first turn ("start"); completes on any answer.
struct AskOnce {
    calls: Arc<Mutex<Vec<Call>>>,
}

fn text_of(m: &Option<Message>) -> String {
    m.as_ref()
        .and_then(|m| m.parts.first())
        .and_then(|p| p.as_text().map(str::to_string))
        .unwrap_or_default()
}

impl AgentExecutor for AskOnce {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let text = text_of(&ctx.message);
        self.calls.lock().unwrap().push(Call {
            text: text.clone(),
            stored_state: ctx.stored_task.as_ref().map(|t| t.status.state.clone()),
        });
        let state = if text == "start" {
            TaskState::InputRequired
        } else {
            TaskState::Completed
        };
        let update = StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
            task_id: ctx.task_id,
            context_id: ctx.context_id,
            status: TaskStatus {
                state,
                message: None,
                timestamp: None,
            },
            metadata: None,
        });
        Box::pin(stream::once(async move { Ok(update) }))
    }

    fn cancel(
        &self,
        _ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        Box::pin(stream::empty())
    }
}

/// The held read: the signal that the read happened, and the release it waits for.
type Hold = Arc<Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>>;

/// The in-memory store; `hold_next_get` makes the next `get` read, report, and wait for a release.
#[derive(Clone)]
struct SlowReadStore {
    inner: Arc<InMemoryTaskStore>,
    hold: Hold,
}

impl SlowReadStore {
    /// Returns (read happened, release).
    fn hold_next_get(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (read_tx, read_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *self.hold.lock().unwrap() = Some((read_tx, release_rx));
        (read_rx, release_tx)
    }
}

#[async_trait]
impl TaskStore for SlowReadStore {
    async fn create(&self, task: Task) -> Result<TaskVersion, A2AError> {
        self.inner.create(task).await
    }
    async fn update(&self, task: Task) -> Result<TaskVersion, A2AError> {
        self.inner.update(task).await
    }
    async fn get(&self, task_id: &str) -> Result<Option<Task>, A2AError> {
        let read = self.inner.get(task_id).await;
        let held = self.hold.lock().unwrap().take();
        if let Some((read_tx, release_rx)) = held {
            let _ = read_tx.send(());
            let _ = release_rx.await;
        }
        read
    }
    async fn list(&self, req: &ListTasksRequest) -> Result<ListTasksResponse, A2AError> {
        self.inner.list(req).await
    }
    async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
        self.inner.begin_cancel(task_id).await
    }
}

fn send(text: &str, task_id: Option<&str>) -> SendMessageRequest {
    SendMessageRequest {
        message: Message {
            task_id: task_id.map(str::to_string),
            ..Message::new(Role::User, vec![Part::text(text)])
        },
        configuration: None,
        metadata: None,
        tenant: None,
    }
}

/// Two answers to one INPUT_REQUIRED. The store is the in-memory store with one read held back:
/// the read itself happens, then the request waits (a slow store; any `TaskStore` may take this
/// long). A runs in its own task and B is released when A is done, or after 2 s. One answer is
/// executed and the other is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_answers_to_one_input_required_run_the_executor_once() {
    let calls = Arc::new(Mutex::new(vec![]));
    let store = SlowReadStore {
        inner: Arc::new(InMemoryTaskStore::new()),
        hold: Arc::new(Mutex::new(None)),
    };
    let handler = Arc::new(DefaultRequestHandler::new(
        AskOnce {
            calls: calls.clone(),
        },
        store.clone(),
    ));
    let params = ServiceParams::new();

    // the task asks for input
    let task = match handler
        .send_message(&params, send("start", None))
        .await
        .unwrap()
    {
        SendMessageResponse::Task(t) => t,
        other => panic!("expected a task, got {other:?}"),
    };
    assert_eq!(task.status.state, TaskState::InputRequired);
    let id = task.id.clone();

    // answer B: its read of the task happens now, then it waits
    let (read, release) = store.hold_next_get();
    let (h, p, i) = (handler.clone(), params.clone(), id.clone());
    let b = tokio::spawn(async move { h.send_message(&p, send("B", Some(&i))).await });
    read.await.unwrap();

    // answer A, in its own task: B goes on when A is done, or after 2 s (a fix that serialises the two
    // answers makes A wait for B)
    let (h, p, i) = (handler.clone(), params.clone(), id.clone());
    let mut a = tokio::spawn(async move { h.send_message(&p, send("A", Some(&i))).await });
    let a_early = tokio::time::timeout(Duration::from_secs(2), &mut a)
        .await
        .ok();
    if a_early.is_some() {
        // A's execution unregisters after its last event is published
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // B goes on
    release.send(()).unwrap();
    let b = b.await.unwrap();
    let a = match a_early {
        Some(done) => done.unwrap(),
        None => a.await.unwrap(),
    };
    let calls = calls.lock().unwrap().clone();
    let stored = store.inner.get(&id).await.unwrap().unwrap();
    let history: Vec<String> = stored
        .history
        .clone()
        .unwrap_or_default()
        .iter()
        .map(|m| text_of(&Some(m.clone())))
        .collect();
    eprintln!("executor calls: {calls:?}");
    eprintln!("answer A: {a:?}");
    eprintln!("answer B: {b:?}");
    eprintln!(
        "stored state {:?}, history {history:?}",
        stored.status.state
    );

    // one question, one answer executed
    let answered: Vec<&Call> = calls.iter().filter(|c| c.text != "start").collect();
    assert_eq!(
        answered.len(),
        1,
        "two answers to one INPUT_REQUIRED were both executed: {answered:?}"
    );
    assert_eq!(
        a.is_err() as usize + b.is_err() as usize,
        1,
        "exactly one of the two answers must be refused: A={a:?}, B={b:?}"
    );
}

/// The in-memory store, counting its `get` calls.
struct CountingStore {
    inner: Arc<InMemoryTaskStore>,
    gets: Arc<AtomicUsize>,
}

#[async_trait]
impl TaskStore for CountingStore {
    async fn create(&self, task: Task) -> Result<TaskVersion, A2AError> {
        self.inner.create(task).await
    }
    async fn update(&self, task: Task) -> Result<TaskVersion, A2AError> {
        self.inner.update(task).await
    }
    async fn get(&self, task_id: &str) -> Result<Option<Task>, A2AError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(task_id).await
    }
    async fn list(&self, req: &ListTasksRequest) -> Result<ListTasksResponse, A2AError> {
        self.inner.list(req).await
    }
    async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
        self.inner.begin_cancel(task_id).await
    }
}

/// Asks a question on the first turn ("start"); an answer's turn reports that it started, then
/// waits for a release before it completes the task.
struct HoldAnswer {
    calls: Arc<Mutex<Vec<String>>>,
    started: Arc<Notify>,
    release: Arc<Notify>,
}

impl AgentExecutor for HoldAnswer {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let text = text_of(&ctx.message);
        self.calls.lock().unwrap().push(text.clone());
        let (started, release) = (self.started.clone(), self.release.clone());
        Box::pin(stream::once(async move {
            let state = if text == "start" {
                TaskState::InputRequired
            } else {
                started.notify_one();
                release.notified().await;
                TaskState::Completed
            };
            Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                task_id: ctx.task_id,
                context_id: ctx.context_id,
                status: TaskStatus {
                    state,
                    message: None,
                    timestamp: None,
                },
                metadata: None,
            }))
        }))
    }

    fn cancel(
        &self,
        _ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        Box::pin(stream::empty())
    }
}

/// A second answer that arrives while the first answer's turn is still running is refused with
/// `invalid_request` before the task is read (the store sees no `get` for it), and the executor
/// never sees it. Without the check at admission, the answer would read the task and be refused
/// later, by `ExecutionManager::start`, with the same error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_during_a_running_turn_is_refused_as_in_progress() {
    let calls = Arc::new(Mutex::new(vec![]));
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let gets = Arc::new(AtomicUsize::new(0));
    let store = CountingStore {
        inner: Arc::new(InMemoryTaskStore::new()),
        gets: gets.clone(),
    };
    let inner = store.inner.clone();
    let handler = Arc::new(DefaultRequestHandler::new(
        HoldAnswer {
            calls: calls.clone(),
            started: started.clone(),
            release: release.clone(),
        },
        store,
    ));
    let params = ServiceParams::new();

    let task = match handler
        .send_message(&params, send("start", None))
        .await
        .unwrap()
    {
        SendMessageResponse::Task(t) => t,
        other => panic!("expected a task, got {other:?}"),
    };
    assert_eq!(task.status.state, TaskState::InputRequired);
    let id = task.id.clone();

    // answer A: its turn starts and holds
    let (h, p, i) = (handler.clone(), params.clone(), id.clone());
    let a = tokio::spawn(async move { h.send_message(&p, send("A", Some(&i))).await });
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("answer A's turn did not start");

    // answer B while A's turn runs (A's turn is held in the executor and reads nothing meanwhile)
    let gets_before_b = gets.load(Ordering::SeqCst);
    let b = handler
        .send_message(&params, send("B", Some(&id)))
        .await
        .expect_err("an answer during a running turn must be refused");
    assert_eq!(b.code, a2a::error_code::INVALID_REQUEST, "{b:?}");
    assert_eq!(
        b.message,
        format!("task execution is already in progress: {id}")
    );
    assert_eq!(
        gets.load(Ordering::SeqCst),
        gets_before_b,
        "answer B was refused only after reading the task"
    );

    release.notify_one();
    let a = tokio::time::timeout(Duration::from_secs(5), a)
        .await
        .expect("answer A did not finish")
        .unwrap()
        .unwrap();
    match a {
        SendMessageResponse::Task(t) => assert_eq!(t.status.state, TaskState::Completed),
        other => panic!("expected a task, got {other:?}"),
    }
    assert_eq!(*calls.lock().unwrap(), vec!["start", "A"]);
    let stored = inner.get(&id).await.unwrap().unwrap();
    assert_eq!(stored.status.state, TaskState::Completed);
}

/// What the turn that asked does once `tail` is released.
#[derive(Clone, Copy)]
enum Then {
    /// Ends its stream.
    Ends,
    /// Goes back to work, and completes the task on `done`.
    Resumes,
    /// Panics.
    Panics,
    /// Adds an artifact, which `PanicsOnArtifact` does not survive.
    Adds,
}

/// Asks a question on the first turn ("start") and keeps its stream open until `tail` is
/// released. An answer's turn completes the task.
struct AskAndLinger {
    calls: Arc<Mutex<Vec<String>>>,
    tail: Arc<Notify>,
    then: Then,
    done: Arc<Notify>,
}

impl AgentExecutor for AskAndLinger {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let text = text_of(&ctx.message);
        self.calls.lock().unwrap().push(text.clone());
        let (task_id, context_id) = (ctx.task_id, ctx.context_id);
        let artifact = StreamResponse::ArtifactUpdate(a2a::TaskArtifactUpdateEvent {
            task_id: task_id.clone(),
            context_id: context_id.clone(),
            artifact: a2a::Artifact {
                artifact_id: "a".into(),
                name: None,
                description: None,
                parts: vec![Part::text("draft")],
                metadata: None,
                extensions: None,
            },
            append: None,
            last_chunk: None,
            metadata: None,
        });
        let status = move |state: TaskState| -> Result<StreamResponse, A2AError> {
            Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                task_id: task_id.clone(),
                context_id: context_id.clone(),
                status: TaskStatus {
                    state,
                    message: None,
                    timestamp: None,
                },
                metadata: None,
            }))
        };
        if text != "start" {
            return Box::pin(stream::once(async move { status(TaskState::Completed) }));
        }
        let (tail, then, done) = (self.tail.clone(), self.then, self.done.clone());
        Box::pin(stream::unfold(0, move |step| {
            let (tail, done, status) = (tail.clone(), done.clone(), status.clone());
            let artifact = artifact.clone();
            async move {
                match step {
                    0 => Some((status(TaskState::InputRequired), 1)),
                    1 => {
                        tail.notified().await;
                        match then {
                            Then::Ends => None,
                            Then::Resumes => Some((status(TaskState::Working), 2)),
                            Then::Panics => panic!("the executor failed after it asked"),
                            Then::Adds => Some((Ok(artifact), 3)),
                        }
                    }
                    2 => {
                        done.notified().await;
                        Some((status(TaskState::Completed), 3))
                    }
                    _ => None,
                }
            }
        }))
    }

    fn cancel(
        &self,
        _ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        Box::pin(stream::empty())
    }
}

/// The in-memory store, except that it panics when it saves a task with an artifact.
struct PanicsOnArtifact(InMemoryTaskStore);

#[async_trait]
impl TaskStore for PanicsOnArtifact {
    async fn create(&self, task: Task) -> Result<TaskVersion, A2AError> {
        self.0.create(task).await
    }
    async fn update(&self, task: Task) -> Result<TaskVersion, A2AError> {
        assert!(task.artifacts.is_none(), "the store failed");
        self.0.update(task).await
    }
    async fn get(&self, task_id: &str) -> Result<Option<Task>, A2AError> {
        self.0.get(task_id).await
    }
    async fn list(&self, req: &ListTasksRequest) -> Result<ListTasksResponse, A2AError> {
        self.0.list(req).await
    }
    async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
        self.0.begin_cancel(task_id).await
    }
}

/// A reply sent while the turn that asked is still registered.
struct LingeringTurn {
    handler: Arc<DefaultRequestHandler>,
    calls: Arc<Mutex<Vec<String>>>,
    tail: Arc<Notify>,
    done: Arc<Notify>,
    id: String,
    reply: tokio::task::JoinHandle<Result<SendMessageResponse, A2AError>>,
}

/// The first message of a task, answered as soon as the executor's first event is published,
/// while its stream is still open.
fn start() -> SendMessageRequest {
    let mut start = send("start", None);
    start.configuration = Some(SendMessageConfiguration {
        accepted_output_modes: None,
        task_push_notification_config: None,
        history_length: None,
        return_immediately: Some(true),
    });
    start
}

/// Sends `start` and returns the id of the task, which asks for input.
async fn ask(handler: &DefaultRequestHandler) -> String {
    let task = match handler
        .send_message(&ServiceParams::new(), start())
        .await
        .unwrap()
    {
        SendMessageResponse::Task(t) => t,
        other => panic!("expected a task, got {other:?}"),
    };
    assert_eq!(task.status.state, TaskState::InputRequired);
    task.id
}

/// The executor `AskAndLinger`, its calls, `tail` and `done`.
struct Lingering {
    executor: AskAndLinger,
    calls: Arc<Mutex<Vec<String>>>,
    tail: Arc<Notify>,
    done: Arc<Notify>,
}

fn lingering(then: Then) -> Lingering {
    let calls = Arc::new(Mutex::new(vec![]));
    let (tail, done) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    Lingering {
        executor: AskAndLinger {
            calls: calls.clone(),
            tail: tail.clone(),
            then,
            done: done.clone(),
        },
        calls,
        tail,
        done,
    }
}

/// Starts a task whose first turn asks and lingers, and replies as soon as the question is
/// stored. The reply must still be waiting 200 ms later: a reply refused at once is back well
/// within that window. `grace` is the handler's, its default if `None`.
async fn reply_to_a_lingering_turn(then: Then, grace: Option<Duration>) -> LingeringTurn {
    let Lingering {
        executor,
        calls,
        tail,
        done,
    } = lingering(then);
    let store = PanicsOnArtifact(InMemoryTaskStore::new());
    let mut handler = DefaultRequestHandler::new(executor, store);
    if let Some(grace) = grace {
        handler = handler.with_input_required_grace(grace);
    }
    let handler = Arc::new(handler);
    let params = ServiceParams::new();
    let id = ask(&handler).await;

    let (h, i) = (handler.clone(), id.clone());
    let mut reply = tokio::spawn(async move { h.send_message(&params, send("A", Some(&i))).await });
    let early = tokio::time::timeout(Duration::from_millis(200), &mut reply)
        .await
        .ok();
    assert!(
        early.is_none(),
        "the reply did not wait for the turn that asked: {early:?}"
    );
    LingeringTurn {
        handler,
        calls,
        tail,
        done,
        id,
        reply,
    }
}

/// A reply sent as soon as the question is stored, while the asking turn's executor has yet to
/// end its stream, waits for that turn and is then answered. Refusing it would make a prompt
/// client fail every time against an executor that ends its stream a moment after it asks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_to_a_turn_that_asked_waits_for_it_to_end() {
    let turn = reply_to_a_lingering_turn(Then::Ends, None).await;

    turn.tail.notify_one();
    let reply = tokio::time::timeout(Duration::from_secs(5), turn.reply)
        .await
        .expect("the reply did not finish")
        .unwrap()
        .unwrap();
    match reply {
        SendMessageResponse::Task(t) => assert_eq!(t.status.state, TaskState::Completed),
        other => panic!("expected a task, got {other:?}"),
    }
    assert_eq!(*turn.calls.lock().unwrap(), vec!["start", "A"]);
}

/// If the asking turn's executor goes back to work instead of ending its stream, the waiting
/// reply is refused as in progress, like any message sent during a running turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_is_refused_when_the_turn_that_asked_resumes_work() {
    // A grace far beyond the watchdog: a refusal within it is not the grace running out.
    let turn = reply_to_a_lingering_turn(Then::Resumes, Some(Duration::from_secs(3600))).await;

    turn.tail.notify_one();
    let refused = tokio::time::timeout(Duration::from_secs(5), turn.reply)
        .await
        .expect("the reply did not finish")
        .unwrap()
        .expect_err("a reply to a turn that resumed work must be refused");
    assert_eq!(
        refused.code,
        a2a::error_code::INVALID_REQUEST,
        "{refused:?}"
    );
    assert_eq!(
        refused.message,
        format!("task execution is already in progress: {}", turn.id)
    );

    // the turn that asked completes the task by itself
    turn.done.notify_one();
    let params = ServiceParams::new();
    let completed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let req = GetTaskRequest {
                id: turn.id.clone(),
                history_length: None,
                tenant: None,
            };
            let task = turn.handler.get_task(&params, req).await.unwrap();
            if task.status.state == TaskState::Completed {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(completed.is_ok(), "the turn that asked did not complete");
    assert_eq!(*turn.calls.lock().unwrap(), vec!["start"]);
}

/// A cancel of the task releases the waiting reply while the asking turn's stream is still
/// open. The task is then terminal, so the reply is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_is_released_when_the_task_is_canceled() {
    let turn = reply_to_a_lingering_turn(Then::Ends, None).await;

    let req = CancelTaskRequest {
        id: turn.id.clone(),
        metadata: None,
        tenant: None,
    };
    let canceled = turn
        .handler
        .cancel_task(&ServiceParams::new(), req)
        .await
        .unwrap();
    assert_eq!(canceled.status.state, TaskState::Canceled);

    let refused = tokio::time::timeout(Duration::from_secs(5), turn.reply)
        .await
        .expect("the reply still waits for a turn that was canceled")
        .unwrap()
        .expect_err("a reply to a canceled task must be refused");
    assert_eq!(
        refused.code,
        a2a::error_code::UNSUPPORTED_OPERATION,
        "{refused:?}"
    );
    assert_eq!(
        refused.message,
        format!("task {} has already reached a terminal state", turn.id)
    );
    turn.tail.notify_one();
    assert_eq!(*turn.calls.lock().unwrap(), vec!["start"]);
}

/// If the asking turn's executor panics, the turn is over and the task FAILED, so the waiting
/// reply is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_does_not_wait_for_a_turn_whose_executor_panicked() {
    // A grace far beyond the watchdog: a refusal within it is not the grace running out.
    let turn = reply_to_a_lingering_turn(Then::Panics, Some(Duration::from_secs(3600))).await;

    turn.tail.notify_one();
    let refused = tokio::time::timeout(Duration::from_secs(5), turn.reply)
        .await
        .expect("the reply still waits for a turn whose executor panicked")
        .unwrap()
        .expect_err("a reply to a failed task must be refused");
    assert_eq!(
        refused.code,
        a2a::error_code::UNSUPPORTED_OPERATION,
        "{refused:?}"
    );
    assert_eq!(
        refused.message,
        format!("task {} has already reached a terminal state", turn.id)
    );
    assert_eq!(*turn.calls.lock().unwrap(), vec!["start"]);
}

/// If the store panics during the asking turn, the driver is gone and the execution stays
/// registered. The waiting reply is released and refused as in progress.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_does_not_wait_for_a_turn_whose_store_panicked() {
    // A grace far beyond the watchdog: a refusal within it is not the grace running out.
    let turn = reply_to_a_lingering_turn(Then::Adds, Some(Duration::from_secs(3600))).await;

    turn.tail.notify_one();
    let refused = tokio::time::timeout(Duration::from_secs(5), turn.reply)
        .await
        .expect("the reply still waits for a turn whose driver is gone")
        .unwrap()
        .expect_err("the execution is still registered");
    assert_in_progress(&refused, &turn.id);
    assert_eq!(*turn.calls.lock().unwrap(), vec!["start"]);
}

fn assert_in_progress(refused: &A2AError, id: &str) {
    assert_eq!(
        refused.code,
        a2a::error_code::INVALID_REQUEST,
        "{refused:?}"
    );
    assert_eq!(
        refused.message,
        format!("task execution is already in progress: {id}")
    );
}

/// An executor that never ends its stream after it asks holds a waiting reply for the grace, and
/// no longer: the reply is then refused as in progress, the task's admission is free again, and
/// the task can still be canceled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_is_refused_once_the_grace_is_over() {
    let grace = Duration::from_secs(2);
    let mut turn = reply_to_a_lingering_turn(Then::Ends, Some(grace)).await;

    // 200 ms have passed in the helper: still within the grace
    let early = tokio::time::timeout(Duration::from_millis(500), &mut turn.reply)
        .await
        .ok();
    assert!(
        early.is_none(),
        "the reply was refused before the grace was over: {early:?}"
    );
    let refused = tokio::time::timeout(Duration::from_secs(5), &mut turn.reply)
        .await
        .expect("the reply still waits after the grace")
        .unwrap()
        .expect_err("a reply to a turn that outlasts its grace must be refused");
    assert_in_progress(&refused, &turn.id);

    // the admission was released: another reply is refused without waiting
    let params = ServiceParams::new();
    let again = tokio::time::timeout(
        Duration::from_secs(1),
        turn.handler
            .send_message(&params, send("B", Some(&turn.id))),
    )
    .await
    .expect("a second reply waited")
    .expect_err("a second reply after the grace must be refused");
    assert_in_progress(&again, &turn.id);
    assert_eq!(*turn.calls.lock().unwrap(), vec!["start"]);

    let req = CancelTaskRequest {
        id: turn.id.clone(),
        metadata: None,
        tenant: None,
    };
    let canceled = tokio::time::timeout(
        Duration::from_secs(5),
        turn.handler.cancel_task(&params, req),
    )
    .await
    .expect("the cancel did not finish")
    .unwrap();
    assert_eq!(canceled.status.state, TaskState::Canceled);
}

/// The grace is counted from when the question is published, not from when a reply arrives: a
/// reply sent after it is over is refused at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_after_the_grace_is_refused_at_once() {
    let grace = Duration::from_secs(2);
    let Lingering {
        executor, calls, ..
    } = lingering(Then::Ends);
    let handler = DefaultRequestHandler::new(executor, InMemoryTaskStore::new())
        .with_input_required_grace(grace);
    let id = ask(&handler).await;

    tokio::time::sleep(grace + Duration::from_millis(500)).await;
    let refused = tokio::time::timeout(
        Duration::from_secs(1),
        handler.send_message(&ServiceParams::new(), send("A", Some(&id))),
    )
    .await
    .expect("a reply after the grace waited")
    .expect_err("a reply after the grace must be refused");
    assert_in_progress(&refused, &id);
    assert_eq!(*calls.lock().unwrap(), vec!["start"]);
}

/// The held write of a question: the task's id once the write is reached, and the release it
/// waits for.
type HeldQuestion = Arc<Mutex<Option<(oneshot::Sender<String>, oneshot::Receiver<()>)>>>;

/// The in-memory store; the write of a task in INPUT_REQUIRED reports the task's id and waits
/// for a release before it is made, as a slow store would.
struct SlowQuestionStore {
    inner: Arc<InMemoryTaskStore>,
    held: HeldQuestion,
}

#[async_trait]
impl TaskStore for SlowQuestionStore {
    async fn create(&self, task: Task) -> Result<TaskVersion, A2AError> {
        self.inner.create(task).await
    }
    async fn update(&self, task: Task) -> Result<TaskVersion, A2AError> {
        if task.status.state == TaskState::InputRequired {
            let held = self.held.lock().unwrap().take();
            if let Some((reached, release)) = held {
                let _ = reached.send(task.id.clone());
                let _ = release.await;
            }
        }
        self.inner.update(task).await
    }
    async fn get(&self, task_id: &str) -> Result<Option<Task>, A2AError> {
        self.inner.get(task_id).await
    }
    async fn list(&self, req: &ListTasksRequest) -> Result<ListTasksResponse, A2AError> {
        self.inner.list(req).await
    }
    async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
        self.inner.begin_cancel(task_id).await
    }
}

/// While the question is still being stored, longer than the grace, a waiting reply is not
/// refused: the grace starts once the question is published, and the reply is refused only when
/// it is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_grace_starts_when_the_question_is_published() {
    let grace = Duration::from_secs(2);
    let (reached_tx, reached) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let Lingering {
        executor, calls, ..
    } = lingering(Then::Ends);
    let store = SlowQuestionStore {
        inner: Arc::new(InMemoryTaskStore::new()),
        held: Arc::new(Mutex::new(Some((reached_tx, release_rx)))),
    };
    let handler =
        Arc::new(DefaultRequestHandler::new(executor, store).with_input_required_grace(grace));
    let params = ServiceParams::new();

    let (h, p) = (handler.clone(), params.clone());
    let asking = tokio::spawn(async move { h.send_message(&p, start()).await });
    let id = tokio::time::timeout(Duration::from_secs(5), reached)
        .await
        .expect("the question was not written")
        .unwrap();

    // the reply arrives while the question is being stored, which takes longer than the grace
    let (h, p, i) = (handler.clone(), params.clone(), id.clone());
    let mut reply = tokio::spawn(async move { h.send_message(&p, send("A", Some(&i))).await });
    let early = tokio::time::timeout(grace * 3 / 2, &mut reply).await.ok();
    assert!(
        early.is_none(),
        "the reply was refused before the question was published: {early:?}"
    );

    release.send(()).unwrap();
    let asked = tokio::time::timeout(Duration::from_secs(5), asking)
        .await
        .expect("the question was not published")
        .unwrap()
        .unwrap();
    match asked {
        SendMessageResponse::Task(t) => assert_eq!(t.status.state, TaskState::InputRequired),
        other => panic!("expected a task, got {other:?}"),
    }
    let early = tokio::time::timeout(grace / 2, &mut reply).await.ok();
    assert!(
        early.is_none(),
        "the reply was refused before the grace was over: {early:?}"
    );
    let refused = tokio::time::timeout(Duration::from_secs(5), reply)
        .await
        .expect("the reply still waits after the grace")
        .unwrap()
        .expect_err("a reply to a turn that outlasts its grace must be refused");
    assert_in_progress(&refused, &id);
    assert_eq!(*calls.lock().unwrap(), vec!["start"]);
}

/// A grace too long for the clock to add leaves the wait unbounded: the reply waits for the turn
/// and is answered when it ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grace_beyond_the_clock_waits_for_the_turn() {
    let turn = reply_to_a_lingering_turn(Then::Ends, Some(Duration::MAX)).await;

    turn.tail.notify_one();
    let reply = tokio::time::timeout(Duration::from_secs(5), turn.reply)
        .await
        .expect("the reply did not finish")
        .unwrap()
        .unwrap();
    match reply {
        SendMessageResponse::Task(t) => assert_eq!(t.status.state, TaskState::Completed),
        other => panic!("expected a task, got {other:?}"),
    }
    assert_eq!(*turn.calls.lock().unwrap(), vec!["start", "A"]);
}
