// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

// Two answers to one INPUT_REQUIRED (A2A v1.0.0 §3.4.3, docs/specification.md:634-635: "Agents can
// request additional input mid-processing by transitioning a task to the `input-required` state";
// "The client continues the interaction by sending a new message with the same `taskId`").
//
// `prepare_task_for_execution` reads the task and checks that it is not terminal (handler.rs:1000-1011);
// `execution_manager.start` registers the execution later (handler.rs:1117), after awaits, and refuses
// only an execution that is still registered (handler.rs:133-140). An answer whose read happens
// before another answer's whole turn, and whose start happens after it, is executed against the
// question the other answer already consumed, on a task that is COMPLETED by then.
//
// The store below is the in-memory store with one read held back: the read itself happens, then the
// request waits (a slow store; any `TaskStore` may take this long). Nothing else is changed. A runs in its
// own task and B is released when A is done, or after 2 s. The test requires one executed answer and one
// refused answer.

use a2a::{
    A2AError, ListTasksRequest, ListTasksResponse, Message, Part, Role, SendMessageRequest,
    SendMessageResponse, StreamResponse, Task, TaskState, TaskStatus, TaskStatusUpdateEvent,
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
        // A's execution unregisters after its last event is published (handler.rs:680)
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
