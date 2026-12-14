// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Streams follow the task, not one turn of it.
//!
//! A 1.1 stream closes at a terminal state only, so it carries the turn that
//! follows `INPUT_REQUIRED` (spec §3.1.2: an interrupted state "SHOULD NOT by
//! itself close the stream"). A 1.0 stream still closes there. A stream
//! subscribes before it reads the task it opens with, and drops the events
//! that task already covers.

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
use tokio::time::timeout;

/// Runs the turn its message names. "ask" works, writes an artifact and asks
/// for input; "linger" does the same, then keeps its stream open until the
/// gate opens; "hold" works until the gate opens, then completes; "flood"
/// writes 40 artifacts and completes; "reply" answers with a Message;
/// anything else completes.
#[derive(Default)]
struct Turns {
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
        let steps = match text {
            "ask" => vec![
                status(TaskState::Working),
                artifact(0),
                status(TaskState::InputRequired),
            ],
            "linger" => vec![
                status(TaskState::Working),
                artifact(0),
                status(TaskState::InputRequired),
                None,
            ],
            "hold" => vec![
                status(TaskState::Working),
                None,
                status(TaskState::Completed),
            ],
            "flood" => (0..40)
                .map(artifact)
                .chain([status(TaskState::Completed)])
                .collect(),
            "reply" => vec![Some(StreamResponse::Message(Message::new(
                Role::Agent,
                vec![Part::text("noted")],
            )))],
            _ => vec![status(TaskState::Completed)],
        };
        let gate = self.gate.clone();
        stream::iter(steps)
            .then(move |step| {
                let gate = gate.clone();
                async move {
                    if step.is_none() {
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

fn caller(version: A2AVersion) -> CallContext {
    CallContext::default().with_version(version)
}

fn send(text: &str, task_id: Option<&str>) -> SendMessageRequest {
    let mut message = Message::new(Role::User, vec![Part::text(text)]);
    message.task_id = task_id.map(str::to_owned);
    SendMessageRequest::new(message)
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

fn state(event: &StreamResponse) -> Option<TaskState> {
    match event {
        StreamResponse::Task(task) => Some(task.status.state.clone()),
        StreamResponse::StatusUpdate(update) => Some(update.status.state.clone()),
        _ => None,
    }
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

/// The stream of a new task opens with the task as the writer created it:
/// generation 1, its client message the first timeline entry. The events
/// follow at 2, 3, ... with no gap or repeat. A 1.0 caller gets the same
/// stream without the 1.1 fields.
#[tokio::test]
async fn a_new_task_stream_opens_with_the_task_at_generation_1() {
    let handler = DefaultRequestHandler::new(Turns::default(), InMemoryTaskStore::new());
    let stream = handler
        .send_streaming_message(&caller(A2AVersion::V1_1), send("work", None))
        .await
        .unwrap();
    let events = all(stream).await;
    let generations: Vec<_> = events.iter().map(generation).collect();
    assert_eq!(generations, [Some(1), Some(2)], "{events:?}");
    let StreamResponse::Task(created) = &events[0] else {
        panic!("the stream must open with the task: {events:?}");
    };
    assert_eq!(created.status.state, TaskState::Submitted);
    assert!(created.created_at.is_some());
    assert_eq!(created.updated_at, created.created_at);
    let timeline = created.timeline.as_deref().unwrap_or_default();
    assert!(
        matches!(timeline, [entry] if entry.generation == Some(1)
            && matches!(&entry.entry, TimelineEntryKind::Message(m) if m.text() == Some("work"))),
        "{timeline:?}"
    );
    assert_eq!(state(&events[1]), Some(TaskState::Completed));

    let stream = handler
        .send_streaming_message(&caller(A2AVersion::V1_0), send("work", None))
        .await
        .unwrap();
    let events = all(stream).await;
    assert!(
        matches!(&events[..], [StreamResponse::Task(task), StreamResponse::StatusUpdate(_)]
            if task.status.state == TaskState::Submitted
                && task.history.as_ref().is_some_and(|history| history.len() == 1)),
        "{events:?}"
    );
    assert!(events.iter().all(|event| generation(event).is_none()));
    let StreamResponse::Task(task) = &events[0] else {
        unreachable!()
    };
    assert_eq!(
        (task.created_at, task.updated_at, &task.timeline),
        (None, None, &None)
    );
}

/// A 1.1 stream outlives the turn that asked for input and carries the next
/// one: the answer as a `MessageUpdate`, then the turn's events, until the
/// task completes. Generations run on with no gap.
#[tokio::test]
async fn a_1_1_stream_carries_the_next_turn_after_input_required() {
    let handler = DefaultRequestHandler::new(Turns::default(), InMemoryTaskStore::new());
    let v1_1 = caller(A2AVersion::V1_1);
    let mut stream = handler
        .send_streaming_message(&v1_1, send("ask", None))
        .await
        .unwrap();
    let mut events = Vec::new();
    while events.len() < 4 {
        events.push(within(stream.next()).await.unwrap().unwrap());
    }
    assert_eq!(state(&events[3]), Some(TaskState::InputRequired));
    // The turn ends; the stream stays open.
    assert!(
        timeout(Duration::from_millis(100), stream.next())
            .await
            .is_err(),
        "the stream closed with its turn"
    );

    let StreamResponse::Task(task) = &events[0] else {
        panic!("the stream must open with the task: {events:?}");
    };
    let answer = send("done", Some(&task.id));
    let answered = handler.send_message(&v1_1, answer).await.unwrap();
    assert!(
        matches!(&answered, SendMessageResponse::Task(task) if task.status.state == TaskState::Completed)
    );
    events.extend(all(stream).await);

    assert!(
        matches!(
            &events[..],
            [
                StreamResponse::Task(_),
                StreamResponse::StatusUpdate(_),
                StreamResponse::ArtifactUpdate(_),
                StreamResponse::StatusUpdate(_),
                StreamResponse::MessageUpdate(update),
                StreamResponse::StatusUpdate(_),
            ] if update.message.text() == Some("done")
        ),
        "{events:?}"
    );
    let generations: Vec<_> = events.iter().map(generation).collect();
    assert_eq!(generations, (1..=6).map(Some).collect::<Vec<_>>());
    assert_eq!(state(&events[5]), Some(TaskState::Completed));
}

/// A 1.0 stream closes at `INPUT_REQUIRED`, as 1.0 has it, even while the
/// turn that asked keeps its executor's stream open.
#[tokio::test]
async fn a_1_0_stream_still_closes_at_input_required() {
    let turns = Turns::default();
    let gate = turns.gate.clone();
    let handler = DefaultRequestHandler::new(turns, InMemoryTaskStore::new());
    let stream = handler
        .send_streaming_message(&caller(A2AVersion::V1_0), send("linger", None))
        .await
        .unwrap();
    let events = all(stream).await;
    let states: Vec<_> = events.iter().map(state).collect();
    assert_eq!(
        states,
        [
            Some(TaskState::Submitted),
            Some(TaskState::Working),
            None,
            Some(TaskState::InputRequired),
        ]
    );
    assert!(events.iter().all(|event| generation(event).is_none()));
    gate.notify_one();
}

/// Subscribed between turns, a 1.1 stream opens with the task awaiting input
/// and follows the next turn to the end; a 1.0 stream opens alike, then gets
/// the task as the turn found it, then the turn. The answer's own stream
/// opens with the task, which covers the answer: no `MessageUpdate` repeats it.
#[tokio::test]
async fn a_subscription_between_turns_follows_the_next_turn() {
    let handler = DefaultRequestHandler::new(Turns::default(), InMemoryTaskStore::new());
    let id = awaiting_input(&handler).await;
    let (v1_1, v1_0) = (caller(A2AVersion::V1_1), caller(A2AVersion::V1_0));
    let subscribe = |ctx| handler.subscribe_to_task(ctx, SubscribeToTaskRequest::new(id.clone()));
    let subscribed_1_1 = subscribe(&v1_1).await.unwrap();
    let subscribed_1_0 = subscribe(&v1_0).await.unwrap();
    let answer = handler
        .send_streaming_message(&v1_1, send("done", Some(&id)))
        .await
        .unwrap();
    let events = all(answer).await;
    assert!(
        matches!(&events[..], [StreamResponse::Task(found), StreamResponse::StatusUpdate(_)]
            if found.generation == Some(5) && found.status.state == TaskState::InputRequired),
        "{events:?}"
    );
    assert_eq!(generation(&events[1]), Some(6));

    let events = all(subscribed_1_1).await;
    assert!(
        matches!(
            &events[..],
            [
                StreamResponse::Task(asked),
                StreamResponse::MessageUpdate(_),
                StreamResponse::StatusUpdate(_),
            ] if asked.status.state == TaskState::InputRequired
        ),
        "{events:?}"
    );
    let generations: Vec<_> = events.iter().map(generation).collect();
    assert_eq!(generations, [Some(4), Some(5), Some(6)]);

    let events = all(subscribed_1_0).await;
    let states: Vec<_> = events.iter().map(state).collect();
    assert_eq!(
        states,
        [
            Some(TaskState::InputRequired),
            Some(TaskState::InputRequired),
            Some(TaskState::Completed),
        ]
    );
    let StreamResponse::Task(found) = &events[1] else {
        panic!("{events:?}");
    };
    let said: Vec<_> = found
        .history
        .iter()
        .flatten()
        .filter_map(Message::text)
        .collect();
    assert_eq!(said, ["ask", "done"]);
}

/// A Message answers one request and ends its stream (§3.1.2). A 1.1 stream
/// that another request opened skips it and follows the task on; a 1.0
/// stream follows that one turn and ends at it.
#[tokio::test]
async fn a_message_answer_ends_only_the_stream_it_answers() {
    let handler = DefaultRequestHandler::new(Turns::default(), InMemoryTaskStore::new());
    let id = awaiting_input(&handler).await;
    let (v1_1, v1_0) = (caller(A2AVersion::V1_1), caller(A2AVersion::V1_0));
    let subscribe = |ctx| handler.subscribe_to_task(ctx, SubscribeToTaskRequest::new(id.clone()));
    let observer_1_1 = subscribe(&v1_1).await.unwrap();
    let observer_1_0 = subscribe(&v1_0).await.unwrap();

    let reply = handler
        .send_streaming_message(&v1_1, send("reply", Some(&id)))
        .await
        .unwrap();
    let events = all(reply).await;
    assert!(
        matches!(events.last(), Some(StreamResponse::Message(_))),
        "{events:?}"
    );
    let events = all(observer_1_0).await;
    assert!(
        matches!(events.last(), Some(StreamResponse::Message(_))),
        "{events:?}"
    );

    // The task still awaits input: the next turn reaches the 1.1 observer.
    handler
        .send_message(&v1_1, send("done", Some(&id)))
        .await
        .unwrap();
    let events = all(observer_1_1).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, StreamResponse::Message(_))),
        "{events:?}"
    );
    let generations: Vec<_> = events.iter().map(generation).collect();
    assert_eq!(generations, [Some(4), Some(5), Some(6), Some(7)]);
    assert_eq!(
        events.last().and_then(state),
        Some(TaskState::Completed),
        "{events:?}"
    );
}

/// A held read: it reports that it started, then waits for its release.
type Hold = (oneshot::Sender<()>, oneshot::Receiver<()>);

/// The in-memory store. Once `hold_next_get` is called, its next `get` reports
/// that it started, then waits for the release before it reads.
#[derive(Clone, Default)]
struct HeldReadStore {
    inner: Arc<InMemoryTaskStore>,
    hold: Arc<Mutex<Option<Hold>>>,
}

impl HeldReadStore {
    /// Returns (the read started, its release).
    fn hold_next_get(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (started, started_rx) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        *self.hold.lock().unwrap() = Some((started, release_rx));
        (started_rx, release)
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
        let held = self.hold.lock().unwrap().take();
        if let Some((started, release)) = held {
            let _ = started.send(());
            let _ = release.await;
        }
        self.inner.get(task_id).await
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

/// A subscription takes its place on the task's channel before it reads the
/// task. Events published while it reads reach it, and those the task it
/// read already covers are dropped: the stream holds each generation once.
#[tokio::test]
async fn a_subscription_drops_the_live_events_its_snapshot_covers() {
    let store = HeldReadStore::default();
    let turns = Turns::default();
    let gate = turns.gate.clone();
    let handler = Arc::new(DefaultRequestHandler::new(turns, store.clone()));
    let id = awaiting_input(&handler).await;
    let v1_1 = caller(A2AVersion::V1_1);

    let (reading, release) = store.hold_next_get();
    let subscribing = tokio::spawn({
        let (handler, v1_1, id) = (handler.clone(), v1_1.clone(), id.clone());
        async move {
            let request = SubscribeToTaskRequest::new(id);
            handler.subscribe_to_task(&v1_1, request).await
        }
    });
    within(reading).await.unwrap();

    // The answer (5) and WORKING (6) are saved and published meanwhile.
    let answering = tokio::spawn({
        let (handler, v1_1, id) = (handler.clone(), v1_1.clone(), id.clone());
        async move { handler.send_message(&v1_1, send("hold", Some(&id))).await }
    });
    within(async {
        while store.inner.get(&id).await.unwrap().unwrap().task.generation != Some(6) {
            tokio::task::yield_now().await;
        }
    })
    .await;
    release.send(()).unwrap();
    let subscription = within(subscribing).await.unwrap().unwrap();

    gate.notify_one();
    let events = all(subscription).await;
    assert!(
        matches!(
            &events[..],
            [StreamResponse::Task(read), StreamResponse::StatusUpdate(done)]
                if read.status.state == TaskState::Working
                    && done.status.state == TaskState::Completed
        ),
        "{events:?}"
    );
    let generations: Vec<_> = events.iter().map(generation).collect();
    assert_eq!(generations, [Some(6), Some(7)]);
    within(answering).await.unwrap().unwrap();
}

/// A subscription that falls further behind its task than the channel holds
/// ends with an error instead of skipping events silently.
#[tokio::test]
async fn a_lagging_subscription_ends_with_an_error() {
    let handler = DefaultRequestHandler::new(Turns::default(), InMemoryTaskStore::new());
    let id = awaiting_input(&handler).await;
    let v1_1 = caller(A2AVersion::V1_1);
    let mut subscription = handler
        .subscribe_to_task(&v1_1, SubscribeToTaskRequest::new(id.clone()))
        .await
        .unwrap();

    // The turn runs while the subscription is not read; nobody else listens.
    drop(
        handler
            .send_streaming_message(&v1_1, send("flood", Some(&id)))
            .await
            .unwrap(),
    );
    within(async {
        let get = || GetTaskRequest::new(id.clone());
        while handler.get_task(&v1_1, get()).await.unwrap().status.state != TaskState::Completed {
            tokio::task::yield_now().await;
        }
    })
    .await;

    let first = within(subscription.next()).await.unwrap().unwrap();
    assert_eq!(state(&first), Some(TaskState::InputRequired));
    let lagged = within(subscription.next()).await.unwrap().unwrap_err();
    assert_eq!(lagged.code, error_code::INTERNAL_ERROR);
    assert!(within(subscription.next()).await.is_none());
}
