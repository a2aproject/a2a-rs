// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Long-poll `GetTask` and resumed `SubscribeToTask` (spec §3.2.7, §3.1.6).
//!
//! A 1.1 `GetTask` with `currentGeneration` waits until the task moves past
//! it or ends, or until the wait times out. A 1.1 `SubscribeToTask` with
//! `lastSeenGeneration` goes on from it, with the events the caller missed
//! when the task's channel kept them all, and opens with the task otherwise.
//! A 1.0 caller has neither field.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use a2a::*;
use a2a_server::task_store::{StoredTask, TaskOrder, TaskVersion};
use a2a_server::{
    AgentExecutor, CallContext, DefaultRequestHandler, ExecutorContext, InMemoryTaskStore,
    RequestHandler, TaskStore,
};
use async_trait::async_trait;
use futures::stream::{self, BoxStream, StreamExt};
use futures::{Stream, future};
use tokio::sync::{Notify, oneshot};
use tokio::time::{Instant, timeout};

/// Runs the turn its message names. "ask" works, writes an artifact and asks
/// for input; "steps N" works, writes N artifacts, says so on `waiting` and
/// waits for the gate, then completes; anything else completes.
#[derive(Default)]
struct Turns {
    waiting: Arc<Notify>,
    gate: Arc<Notify>,
}

impl AgentExecutor for Turns {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let text = ctx.message.as_ref().and_then(Message::text).unwrap_or("");
        let (task_id, context_id) = ctx.task_info();
        let status = |state| {
            let update = TaskStatusUpdateEvent::new(&task_id, &context_id, TaskStatus::new(state));
            Some(StreamResponse::StatusUpdate(update))
        };
        let artifact = |n: usize| {
            let artifact = Artifact::new(format!("a-{n}"), vec![Part::text("chunk")]);
            let update = TaskArtifactUpdateEvent::new(&task_id, &context_id, artifact);
            Some(StreamResponse::ArtifactUpdate(update))
        };
        // `None` waits for the gate.
        let steps: Vec<_> = match text.strip_prefix("steps ") {
            Some(count) => [status(TaskState::Working)]
                .into_iter()
                .chain((0..count.parse().unwrap()).map(artifact))
                .chain([None, status(TaskState::Completed)])
                .collect(),
            None if text == "ask" => vec![
                status(TaskState::Working),
                artifact(0),
                status(TaskState::InputRequired),
            ],
            None => vec![status(TaskState::Completed)],
        };
        let (waiting, gate) = (self.waiting.clone(), self.gate.clone());
        stream::iter(steps)
            .then(move |step| {
                let (waiting, gate) = (waiting.clone(), gate.clone());
                async move {
                    // Every event before is published by now.
                    if step.is_none() {
                        waiting.notify_one();
                        gate.notified().await;
                    }
                    step.map(Ok)
                }
            })
            .filter_map(future::ready)
            .boxed()
    }

    fn cancel(&self, _: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        stream::empty().boxed()
    }
}

/// A read held once it has read the task: it reports the read, then waits
/// for its release before it returns what it read.
struct HeldRead {
    /// Reads to let through first.
    skip: usize,
    read: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

/// The in-memory store, whose reads `hold_read` can hold.
#[derive(Clone, Default)]
struct HeldReadStore {
    inner: Arc<InMemoryTaskStore>,
    held: Arc<Mutex<Option<HeldRead>>>,
}

impl HeldReadStore {
    /// Holds the read after the next `skip`; returns (it read, its release).
    fn hold_read(&self, skip: usize) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (read, read_rx) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        let held = HeldRead {
            skip,
            read,
            release: release_rx,
        };
        *self.held.lock().unwrap() = Some(held);
        (read_rx, release)
    }
}

#[async_trait]
impl TaskStore for HeldReadStore {
    async fn create(&self, task: &Task) -> Result<TaskVersion, A2AError> {
        self.inner.create(task).await
    }
    async fn update(&self, task: &Task, expected: TaskVersion) -> Result<TaskVersion, A2AError> {
        self.inner.update(task, expected).await
    }
    async fn get(&self, task_id: &str) -> Result<Option<StoredTask>, A2AError> {
        let read = self.inner.get(task_id).await;
        let held = {
            let mut held = self.held.lock().unwrap();
            match held.as_mut() {
                Some(next) if next.skip > 0 => {
                    next.skip -= 1;
                    None
                }
                _ => held.take(),
            }
        };
        if let Some(held) = held {
            let _ = held.read.send(());
            let _ = held.release.await;
        }
        read
    }
    async fn list(
        &self,
        req: &ListTasksRequest,
        order: TaskOrder,
    ) -> Result<ListTasksResponse, A2AError> {
        self.inner.list(req, order).await
    }
    async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
        self.inner.begin_cancel(task_id).await
    }
}

fn caller(version: A2AVersion) -> CallContext {
    CallContext::default().with_version(version)
}

fn send(text: &str, task_id: Option<&str>) -> SendMessageRequest {
    let mut message = Message::new(Role::User, vec![Part::text(text)]);
    message.task_id = task_id.map(str::to_owned);
    SendMessageRequest::new(message)
}

fn poll(id: &str, current: i64) -> GetTaskRequest {
    GetTaskRequest::new(id).with_current_generation(current)
}

fn resume(id: &str, seen: i64) -> SubscribeToTaskRequest {
    SubscribeToTaskRequest::new(id).with_last_seen_generation(seen)
}

/// Bounds a wait, so a stream that stays open fails the test.
async fn within<T>(future: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(5), future)
        .await
        .expect("timed out")
}

/// The items of a stream until it ends, none of them an error.
async fn all(stream: impl Stream<Item = Result<StreamResponse, A2AError>>) -> Vec<StreamResponse> {
    within(stream.map(Result::unwrap).collect()).await
}

fn generation(event: &StreamResponse) -> Option<i64> {
    match event {
        StreamResponse::Task(task) => task.generation,
        StreamResponse::StatusUpdate(update) => update.generation,
        StreamResponse::ArtifactUpdate(update) => update.generation,
        StreamResponse::MessageUpdate(update) => update.generation,
        _ => None,
    }
}

fn generations(events: &[StreamResponse]) -> Vec<i64> {
    events.iter().filter_map(generation).collect()
}

/// A task left awaiting input by "ask", at generation 4.
async fn awaiting_input(handler: &DefaultRequestHandler) -> TaskId {
    let response = handler
        .send_message(&caller(A2AVersion::V1_1), send("ask", None))
        .await
        .unwrap();
    let SendMessageResponse::Task(task) = response else {
        panic!("expected a task: {response:?}");
    };
    assert_eq!(task.status.state, TaskState::InputRequired);
    assert_eq!(task.generation, Some(4));
    task.id
}

const HOUR: Duration = Duration::from_secs(60 * 60);

/// A long-poll returns as soon as the task moves past its generation: here
/// the answer is saved once the poll has read the task again and waits.
/// Time is paused, so a poll that waited for its timeout shows.
#[tokio::test(start_paused = true)]
async fn a_long_poll_returns_when_the_generation_passes() {
    let store = HeldReadStore::default();
    let handler = DefaultRequestHandler::new(Turns::default(), store.clone());
    let handler = Arc::new(handler.with_long_poll_timeout(HOUR));
    let id = awaiting_input(&handler).await;
    let v1_1 = caller(A2AVersion::V1_1);
    let start = Instant::now();

    let (read, release) = store.hold_read(1);
    let polling = tokio::spawn({
        let (handler, v1_1, id) = (handler.clone(), v1_1.clone(), id.clone());
        async move { handler.get_task(&v1_1, poll(&id, 4)).await }
    });
    read.await.unwrap();
    release.send(()).unwrap();
    handler
        .send_message(&v1_1, send("done", Some(&id)))
        .await
        .unwrap();

    let task = polling.await.unwrap().unwrap();
    assert!(task.generation > Some(4), "{task:?}");
    assert_eq!(start.elapsed(), Duration::ZERO);
}

/// The poll watches before it reads the task again: an answer saved while
/// that read is under way, which the read misses, still ends the wait.
#[tokio::test(start_paused = true)]
async fn a_long_poll_misses_no_change_made_while_it_reads() {
    let store = HeldReadStore::default();
    let handler = DefaultRequestHandler::new(Turns::default(), store.clone());
    let handler = Arc::new(handler.with_long_poll_timeout(HOUR));
    let id = awaiting_input(&handler).await;
    let v1_1 = caller(A2AVersion::V1_1);
    let start = Instant::now();

    let (read, release) = store.hold_read(1);
    let polling = tokio::spawn({
        let (handler, v1_1, id) = (handler.clone(), v1_1.clone(), id.clone());
        async move { handler.get_task(&v1_1, poll(&id, 4)).await }
    });
    // The poll's second read has the task at 4; the answer moves it on.
    read.await.unwrap();
    handler
        .send_message(&v1_1, send("done", Some(&id)))
        .await
        .unwrap();
    release.send(()).unwrap();

    let task = polling.await.unwrap().unwrap();
    assert_eq!(task.generation, Some(6));
    assert_eq!(task.status.state, TaskState::Completed);
    assert_eq!(start.elapsed(), Duration::ZERO);
}

/// With no change, a long-poll returns the task as it is at its timeout:
/// 30 seconds by default.
#[tokio::test(start_paused = true)]
async fn a_long_poll_returns_the_task_as_it_is_at_its_timeout() {
    for (configured, waits) in [
        (None, Duration::from_secs(30)),
        (Some(Duration::from_secs(10)), Duration::from_secs(10)),
        (Some(Duration::ZERO), Duration::ZERO),
    ] {
        let mut handler = DefaultRequestHandler::new(Turns::default(), InMemoryTaskStore::new());
        if let Some(configured) = configured {
            handler = handler.with_long_poll_timeout(configured);
        }
        let id = awaiting_input(&handler).await;
        let start = Instant::now();
        let v1_1 = caller(A2AVersion::V1_1);
        let task = handler.get_task(&v1_1, poll(&id, 4)).await.unwrap();
        assert_eq!(task.generation, Some(4));
        let waited = start.elapsed();
        assert!(
            waited >= waits && waited < waits + Duration::from_millis(100),
            "{configured:?}: {waited:?}"
        );
    }
}

/// A timeout too large to add to the clock leaves the wait unbounded: the
/// poll holds past any time, and returns when the task moves.
#[tokio::test(start_paused = true)]
async fn a_long_poll_with_no_timeout_waits_for_the_task_to_move() {
    let handler = DefaultRequestHandler::new(Turns::default(), InMemoryTaskStore::new())
        .with_long_poll_timeout(Duration::MAX);
    let handler = Arc::new(handler);
    let id = awaiting_input(&handler).await;
    let v1_1 = caller(A2AVersion::V1_1);
    let polling = tokio::spawn({
        let (handler, v1_1, id) = (handler.clone(), v1_1.clone(), id.clone());
        async move { handler.get_task(&v1_1, poll(&id, 4)).await }
    });

    tokio::time::sleep(HOUR).await;
    assert!(!polling.is_finished());
    handler
        .send_message(&v1_1, send("done", Some(&id)))
        .await
        .unwrap();

    let task = within(polling).await.unwrap().unwrap();
    assert!(task.generation > Some(4), "{task:?}");
}

/// A long-poll returns at once when there is nothing to wait for: the task
/// is past the generation or ended. A 1.0 caller never waits.
#[tokio::test(start_paused = true)]
async fn a_long_poll_returns_at_once_with_nothing_to_wait_for() {
    let handler = DefaultRequestHandler::new(Turns::default(), InMemoryTaskStore::new());
    let id = awaiting_input(&handler).await;
    let (v1_1, v1_0) = (caller(A2AVersion::V1_1), caller(A2AVersion::V1_0));
    let start = Instant::now();
    for (ctx, request) in [
        (&v1_1, poll(&id, 3)),
        (&v1_1, GetTaskRequest::new(&id)),
        (&v1_0, poll(&id, 4)),
        (&v1_0, poll(&id, 9)),
    ] {
        let task = handler.get_task(ctx, request.clone()).await.unwrap();
        assert_eq!(task.status.state, TaskState::InputRequired);
        assert_eq!(start.elapsed(), Duration::ZERO, "{request:?}");
    }

    handler
        .send_message(&v1_1, send("done", Some(&id)))
        .await
        .unwrap();
    for current in [6, 9] {
        let task = handler.get_task(&v1_1, poll(&id, current)).await.unwrap();
        assert_eq!(task.status.state, TaskState::Completed);
        assert_eq!(start.elapsed(), Duration::ZERO, "{current}");
    }
}

/// A long-poll returns a second before the caller's deadline, if that comes
/// before its timeout; with less than two seconds left, half of what is left,
/// so a short deadline still waits; and at once with none.
#[tokio::test(start_paused = true)]
async fn a_long_poll_returns_a_second_before_the_callers_deadline() {
    let handler = DefaultRequestHandler::new(Turns::default(), InMemoryTaskStore::new());
    let id = awaiting_input(&handler).await;
    for (deadline, waits) in [
        (Duration::from_secs(5), Duration::from_secs(4)),
        (Duration::from_secs(60), Duration::from_secs(30)),
        (Duration::from_millis(1500), Duration::from_millis(750)),
        (Duration::from_millis(500), Duration::from_millis(250)),
        (Duration::ZERO, Duration::ZERO),
    ] {
        let start = Instant::now();
        let ctx = caller(A2AVersion::V1_1).with_deadline(start + deadline);
        let task = handler.get_task(&ctx, poll(&id, 4)).await.unwrap();
        assert_eq!(task.generation, Some(4));
        let waited = start.elapsed();
        assert!(
            waited >= waits && waited < waits + Duration::from_millis(100),
            "{deadline:?}: {waited:?}"
        );
    }
}

/// A caller at the task's generation missed nothing: its stream goes on
/// with what follows, with no snapshot.
#[tokio::test]
async fn a_stream_resumed_at_the_tasks_generation_goes_on_from_it() {
    let handler = DefaultRequestHandler::new(Turns::default(), InMemoryTaskStore::new());
    let id = awaiting_input(&handler).await;
    let v1_1 = caller(A2AVersion::V1_1);
    let resumed = handler.subscribe_to_task(&v1_1, resume(&id, 4)).await;
    handler
        .send_message(&v1_1, send("done", Some(&id)))
        .await
        .unwrap();
    let events = all(resumed.unwrap()).await;
    assert!(
        matches!(
            &events[..],
            [StreamResponse::MessageUpdate(_), StreamResponse::StatusUpdate(done)]
                if done.status.state == TaskState::Completed
        ),
        "{events:?}"
    );
    assert_eq!(generations(&events), [5, 6]);
}

/// A task in a turn at its gate, which holds its channel open: the answer
/// (5), WORKING (6) and 70 artifacts (7 to 76) are published, and the
/// channel keeps the latest 64, 13 to 76. COMPLETED (77) waits.
async fn turn_at_its_gate(handler: &DefaultRequestHandler, waiting: &Notify) -> TaskId {
    let id = awaiting_input(handler).await;
    let v1_1 = caller(A2AVersion::V1_1);
    let stream = handler
        .send_streaming_message(&v1_1, send("steps 70", Some(&id)))
        .await
        .unwrap();
    // Nobody listens: the turn alone keeps the channel open.
    drop(stream);
    within(waiting.notified()).await;
    id
}

/// A caller behind the task, within what the channel kept, gets exactly the
/// events it missed, then the live ones, each once and with no snapshot.
#[tokio::test]
async fn a_stream_resumed_within_the_kept_events_gets_exactly_those_missed() {
    let turns = Turns::default();
    let (waiting, gate) = (turns.waiting.clone(), turns.gate.clone());
    let handler = DefaultRequestHandler::new(turns, InMemoryTaskStore::new());
    let id = turn_at_its_gate(&handler, &waiting).await;
    let v1_1 = caller(A2AVersion::V1_1);
    let from_40 = handler.subscribe_to_task(&v1_1, resume(&id, 40)).await;
    let from_12 = handler.subscribe_to_task(&v1_1, resume(&id, 12)).await;
    gate.notify_one();

    for (seen, resumed) in [(40, from_40), (12, from_12)] {
        let events = all(resumed.unwrap()).await;
        assert!(
            !matches!(events.first(), Some(StreamResponse::Task(_))),
            "{events:?}"
        );
        assert_eq!(generations(&events), (seen + 1..=77).collect::<Vec<_>>());
        assert_eq!(events.len(), generations(&events).len());
    }
}

/// A caller further behind than the channel kept, or ahead of the task,
/// gets the task first, as without the hint.
#[tokio::test]
async fn a_stream_resumed_outside_the_kept_events_opens_with_the_task() {
    let turns = Turns::default();
    let (waiting, gate) = (turns.waiting.clone(), turns.gate.clone());
    let handler = DefaultRequestHandler::new(turns, InMemoryTaskStore::new());
    let id = turn_at_its_gate(&handler, &waiting).await;
    let v1_1 = caller(A2AVersion::V1_1);
    let from_11 = handler.subscribe_to_task(&v1_1, resume(&id, 11)).await;
    let from_99 = handler.subscribe_to_task(&v1_1, resume(&id, 99)).await;
    gate.notify_one();

    for resumed in [from_11, from_99] {
        let events = all(resumed.unwrap()).await;
        assert!(
            matches!(
                &events[..],
                [StreamResponse::Task(_), StreamResponse::StatusUpdate(_)]
            ),
            "{events:?}"
        );
        assert_eq!(generations(&events), [76, 77]);
    }
}

/// A 1.0 caller's stream opens with the task whatever it sends, and a task
/// that has ended is refused as before.
#[tokio::test]
async fn a_1_0_stream_and_an_ended_task_ignore_the_hint() {
    let handler = DefaultRequestHandler::new(Turns::default(), InMemoryTaskStore::new());
    let id = awaiting_input(&handler).await;
    let (v1_1, v1_0) = (caller(A2AVersion::V1_1), caller(A2AVersion::V1_0));
    let mut stream = handler
        .subscribe_to_task(&v1_0, resume(&id, 4))
        .await
        .unwrap();
    let first = within(stream.next()).await.unwrap().unwrap();
    assert!(matches!(first, StreamResponse::Task(_)), "{first:?}");
    drop(stream);

    handler
        .send_message(&v1_1, send("done", Some(&id)))
        .await
        .unwrap();
    for seen in [5, 6] {
        let refused = handler.subscribe_to_task(&v1_1, resume(&id, seen)).await;
        let error = refused.err().expect("an ended task is refused");
        assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION, "{seen}");
    }
}
