// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use a2a::*;
use async_trait::async_trait;
use futures::{
    StreamExt, future,
    stream::{self, BoxStream},
};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{OwnedMutexGuard, RwLock, broadcast, oneshot, watch};
use tokio::time::Instant;

use crate::middleware::ServiceParams;
use crate::pagination::{resolve_page_offset, resolve_page_size};
use crate::task_store::apply_history_length;

const EXECUTION_BUFFER_CAPACITY: usize = 32;

/// How long a reply waits, by default, for the turn that asked for input to
/// end its stream; see [`DefaultRequestHandler::with_input_required_grace`].
const DEFAULT_INPUT_REQUIRED_GRACE: Duration = Duration::from_secs(5);

/// What a subscription attaches to: the events to come, the task as of the
/// last event already published, and that event's sequence.
type Resubscription = (broadcast::Receiver<ExecutionEvent>, Option<Task>, u64);

/// A started execution: the task's id, the task as the execution starts
/// from it, and the execution's events.
type StartedExecution = (
    TaskId,
    Task,
    BoxStream<'static, Result<StreamResponse, A2AError>>,
);

#[derive(Clone)]
struct ExecutionEvent {
    sequence: u64,
    result: Result<StreamResponse, A2AError>,
}

#[derive(Default)]
struct ActiveExecutionState {
    sequence: u64,
    snapshot_task: Option<Task>,
}

/// Where a registered execution stands for a message that continues its task.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Turn {
    /// The executor is at work: the message is refused.
    Working,
    /// The executor asked for input; the question is still being stored,
    /// pushed and published: the message waits.
    Asked,
    /// The question is stored, pushed and published, and the executor has
    /// yet to end its stream: the message waits until `until` at most.
    Published { until: Instant },
    /// The execution is no longer registered.
    Over,
    /// The driver stopped without deregistering the execution: its executor
    /// panicked.
    Abandoned,
}

struct ActiveExecution {
    sender: broadcast::Sender<ExecutionEvent>,
    state: RwLock<ActiveExecutionState>,
    /// Push admission: `true` once a cancel has committed. The execution
    /// reads it before each push, and a cancel sets it before it pushes,
    /// publishes and returns, so no push of the execution is admitted after
    /// the cancel has committed (one admitted before may still be sent after
    /// it returns). A cancel never waits for the execution's pushes.
    push_gate: AtomicBool,
    turn: watch::Sender<Turn>,
}

impl ActiveExecution {
    fn new(task: Task) -> Arc<Self> {
        let (sender, _) = broadcast::channel(EXECUTION_BUFFER_CAPACITY);
        Arc::new(Self {
            sender,
            state: RwLock::new(ActiveExecutionState {
                sequence: 0,
                snapshot_task: Some(task),
            }),
            push_gate: AtomicBool::new(false),
            turn: watch::Sender::new(Turn::Working),
        })
    }

    /// Records where the turn stands as its executor reports a status.
    fn follow(&self, event: &StreamResponse) {
        let state = match event {
            StreamResponse::Task(task) => &task.status.state,
            StreamResponse::StatusUpdate(update) => &update.status.state,
            _ => return,
        };
        let turn = match state {
            TaskState::InputRequired => Turn::Asked,
            _ => Turn::Working,
        };
        // `Over` stays: a cancel may have deregistered the execution already.
        self.turn.send_if_modified(|current| {
            let changed = *current != Turn::Over && *current != turn;
            if changed {
                *current = turn;
            }
            changed
        });
    }

    /// Starts the grace of a turn whose question has just been published.
    /// Only a turn still at `Asked`: one that is over or abandoned stays so.
    fn published(&self, grace: Duration) {
        // A grace beyond the clock's range leaves the wait unbounded.
        let Some(until) = Instant::now().checked_add(grace) else {
            return;
        };
        self.turn.send_if_modified(|turn| {
            let asked = *turn == Turn::Asked;
            if asked {
                *turn = Turn::Published { until };
            }
            asked
        });
    }

    /// Whether a message may continue the task: waits while the turn has
    /// asked for input, until the turn's grace runs out once the question is
    /// published, then tells whether the execution deregistered (true) or is
    /// still registered, its executor back at work, gone or slow to end its
    /// stream (false).
    async fn gave_way(&self) -> bool {
        let mut turn = self.turn.subscribe();
        loop {
            let current = *turn.borrow_and_update();
            let changed = match current {
                Turn::Over => return true,
                Turn::Working | Turn::Abandoned => return false,
                // Storing and pushing the question have bounds of their own.
                Turn::Asked => turn.changed().await,
                // Fixed when the question was published: a message that
                // arrives later is refused at once.
                Turn::Published { until } => {
                    match tokio::time::timeout_at(until, turn.changed()).await {
                        Ok(changed) => changed,
                        Err(_) => return false,
                    }
                }
            };
            if changed.is_err() {
                return false;
            }
        }
    }

    fn subscribe(&self) -> broadcast::Receiver<ExecutionEvent> {
        self.sender.subscribe()
    }

    async fn resubscribe(&self) -> Resubscription {
        let receiver = self.sender.subscribe();
        let state = self.state.read().await;
        (receiver, state.snapshot_task.clone(), state.sequence)
    }

    async fn publish(
        &self,
        result: Result<&StreamResponse, &A2AError>,
        snapshot_task: Option<Task>,
    ) {
        let mut state = self.state.write().await;
        // An event can be persisted before cancellation, but held up while
        // its push notification is sent. It must not restore the old snapshot
        // or reach subscribers after the cancellation has been published.
        if state
            .snapshot_task
            .as_ref()
            .is_some_and(|task| task.status.state.is_terminal())
        {
            return;
        }
        if let Some(task) = snapshot_task {
            state.snapshot_task = Some(task);
        }
        state.sequence += 1;
        let sequence = state.sequence;

        // Task state remains available for a later subscription, but transient
        // events do not need to be allocated when no subscriber is listening.
        if self.sender.receiver_count() == 0 {
            return;
        }

        let event = ExecutionEvent {
            sequence,
            result: result.cloned().map_err(Clone::clone),
        };
        // Keep sequence assignment and broadcast ordered with the snapshot.
        let _ = self.sender.send(event);
    }

    async fn snapshot_is_terminal(&self) -> bool {
        let state = self.state.read().await;
        state
            .snapshot_task
            .as_ref()
            .is_some_and(|task| task.status.state.is_terminal())
    }
}

#[derive(Default)]
struct ExecutionManager {
    executions: RwLock<HashMap<TaskId, Arc<ActiveExecution>>>,
    /// Subscriptions to tasks with no registered execution, which `start`
    /// attaches to the next one. Taken under `executions` by `start` and
    /// `subscribe`, alone by `Waiter::drop` and `release`, never across an
    /// await.
    waiting: Mutex<HashMap<TaskId, Vec<oneshot::Sender<Resubscription>>>>,
    /// One admission lock per task with a message in admission: a message
    /// that continues a task reads the task and registers its execution under
    /// it, so no other turn of that task can run between the read and the
    /// registration. Entries are dropped by the last holder or waiter.
    admissions: Mutex<HashMap<TaskId, Arc<tokio::sync::Mutex<()>>>>,
}

/// Holds a task's admission lock; see `ExecutionManager::admissions`.
struct Admission {
    manager: Arc<ExecutionManager>,
    task_id: TaskId,
    /// `None` while the lock is awaited.
    guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for Admission {
    fn drop(&mut self) {
        self.guard.take();
        let mut admissions = self
            .manager
            .admissions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // This holder's reference is gone, and new ones are only taken under
        // the map's lock: the map alone means nobody holds or waits.
        if admissions
            .get(&self.task_id)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            admissions.remove(&self.task_id);
        }
    }
}

impl ExecutionManager {
    async fn admit(self: &Arc<Self>, task_id: &str) -> Admission {
        let lock = {
            let mut admissions = self
                .admissions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            Arc::clone(admissions.entry(task_id.to_owned()).or_default())
        };
        // Built before the wait, so a waiter dropped at any point, even with
        // the lock just handed to it, still clears its entry.
        let mut admission = Admission {
            manager: Arc::clone(self),
            task_id: task_id.to_owned(),
            guard: None,
        };
        admission.guard = Some(lock.lock_owned().await);
        admission
    }

    fn waiting(&self) -> MutexGuard<'_, HashMap<TaskId, Vec<oneshot::Sender<Resubscription>>>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn start(&self, task: Task) -> Result<Arc<ActiveExecution>, A2AError> {
        let mut executions = self.executions.write().await;
        if executions.contains_key(&task.id) {
            return Err(A2AError::invalid_request(format!(
                "task execution is already in progress: {}",
                task.id
            )));
        }

        let active = ActiveExecution::new(task.clone());
        executions.insert(task.id.clone(), active.clone());
        // Subscribed before the executor runs, so they miss none of its events.
        let waiting = self.waiting().remove(&task.id).unwrap_or_default();
        for waiter in waiting {
            let _ = waiter.send((active.subscribe(), Some(task.clone()), 0));
        }
        Ok(active)
    }

    async fn get(&self, task_id: &str) -> Option<Arc<ActiveExecution>> {
        let executions = self.executions.read().await;
        executions.get(task_id).cloned()
    }

    /// Closes the push gate of the task's registered execution, if any.
    async fn close_push_gate(&self, task_id: &str) {
        if let Some(active) = self.get(task_id).await {
            active.push_gate.store(true, Ordering::SeqCst);
        }
    }

    /// Subscribes to the task's registered execution or, when there is none,
    /// to the next one `start` registers. Decided under the registry lock, so
    /// an execution registering meanwhile is either found here or finds the
    /// waiter.
    async fn subscribe(self: &Arc<Self>, task_id: &str) -> Waiter {
        let (sender, receiver) = oneshot::channel();
        let executions = self.executions.read().await;
        match executions.get(task_id) {
            Some(active) => {
                let _ = sender.send(active.resubscribe().await);
            }
            None => {
                self.waiting()
                    .entry(task_id.to_owned())
                    .or_default()
                    .push(sender);
            }
        }
        drop(executions);
        Waiter {
            manager: Arc::clone(self),
            task_id: task_id.to_owned(),
            attached: Some(receiver),
        }
    }

    /// Ends the subscriptions still waiting for the task's next execution
    /// with its final snapshot: a canceled task has no execution for them to
    /// follow, and a terminal snapshot closes their streams. A cancel takes the
    /// subscriptions waiting when it starts (`get_or_take_waiting`) and gives
    /// them its events (`ParkedCancel`); this ends those registered later.
    fn release(&self, task: &Task) {
        let waiting = self.waiting().remove(&task.id).unwrap_or_default();
        for waiter in waiting {
            let (_, events) = broadcast::channel(1);
            let _ = waiter.send((events, Some(task.clone()), 0));
        }
    }

    /// The task's registered execution or, when none is registered, the
    /// subscriptions waiting for its next one, taken out under the registry
    /// lock: an execution `start`ing concurrently registers under the write
    /// lock, so it either is found here or finds no waiters to take over.
    async fn get_or_take_waiting(
        &self,
        task_id: &str,
    ) -> Result<Arc<ActiveExecution>, Vec<oneshot::Sender<Resubscription>>> {
        let executions = self.executions.read().await;
        match executions.get(task_id) {
            Some(active) => Ok(active.clone()),
            None => Err(self.waiting().remove(task_id).unwrap_or_default()),
        }
    }

    async fn finish(&self, task_id: &str, active: &Arc<ActiveExecution>) {
        let mut executions = self.executions.write().await;
        let should_remove = executions
            .get(task_id)
            .is_some_and(|current| Arc::ptr_eq(current, active));
        if should_remove {
            executions.remove(task_id);
        }
        // Under the registry lock: a message that waited for this turn goes
        // on to its own registration only after this one is gone.
        active.turn.send_replace(Turn::Over);
    }
}

/// Marks a turn abandoned if its driver stops without deregistering the
/// execution, as when the executor panics: a message that waits for the turn
/// must not wait for a driver that is gone.
struct AbandonOnDrop(Arc<ActiveExecution>);

impl Drop for AbandonOnDrop {
    fn drop(&mut self) {
        self.0.turn.send_if_modified(|turn| {
            let abandoned = *turn != Turn::Over;
            if abandoned {
                *turn = Turn::Abandoned;
            }
            abandoned
        });
    }
}

/// The subscriptions a cancel took while the task was between turns, and the
/// cancellation's items for them (§3.5.2: events are broadcast to all active
/// streams for a task). When dropped, however the cancel ends, each gets the
/// items in order, as a subscription attached to an execution would. Unless they
/// end with a terminal event or an error, the committed CANCELED follows as a
/// status update, as `FinishCancelOnDrop` publishes it to an attached execution
/// on every exit. Built only when at least one subscription was waiting.
struct ParkedCancel {
    waiters: Vec<oneshot::Sender<Resubscription>>,
    items: Vec<Result<StreamResponse, A2AError>>,
    /// The task `begin_cancel` returned.
    task: Task,
}

impl Drop for ParkedCancel {
    fn drop(&mut self) {
        let waiters = std::mem::take(&mut self.waiters);
        let mut items = std::mem::take(&mut self.items);
        let closed = items.last().is_some_and(|item| match item {
            Ok(event) => is_terminal_event(event),
            Err(_) => true,
        });
        if !closed {
            items.push(Ok(status_update(&self.task)));
        }
        let (sender, _) = broadcast::channel(items.len());
        let receivers: Vec<_> = waiters.iter().map(|_| sender.subscribe()).collect();
        for (i, item) in items.into_iter().enumerate() {
            let _ = sender.send(ExecutionEvent {
                sequence: i as u64 + 1,
                result: item,
            });
        }
        drop(sender);
        // No snapshot: the stream already began with the task (see
        // `subscribe_to_task`, which adds it when this release comes first).
        for (waiter, receiver) in waiters.into_iter().zip(receivers) {
            let _ = waiter.send((receiver, None, 0));
        }
    }
}

/// Ends the subscriptions still waiting for a task when dropped, so a cancel
/// that fails part-way leaves none of them behind.
struct ReleaseOnDrop<'a> {
    manager: &'a ExecutionManager,
    task: Task,
}

impl Drop for ReleaseOnDrop<'_> {
    fn drop(&mut self) {
        self.manager.release(&self.task);
    }
}

/// Complete an attached execution when cancellation exits after `begin_cancel`
/// returned the committed final state, including when its future is dropped.
struct FinishCancelOnDrop {
    manager: Arc<ExecutionManager>,
    active: Option<Arc<ActiveExecution>>,
    task: Task,
    armed: bool,
    runtime: Option<tokio::runtime::Handle>,
}

impl FinishCancelOnDrop {
    async fn finish(&mut self, publish_canceled: bool) {
        if self.armed {
            if let Some(active) = &self.active {
                if publish_canceled {
                    active
                        .publish(Ok(&status_update(&self.task)), Some(self.task.clone()))
                        .await;
                }
                self.manager.finish(&self.task.id, active).await;
            }
            self.armed = false;
        }
    }
}

async fn finish_cancel(
    manager: Arc<ExecutionManager>,
    active: Option<Arc<ActiveExecution>>,
    task: Task,
) {
    let active = match active {
        Some(active) => Some(active),
        None => manager.get(&task.id).await,
    };
    if let Some(active) = active {
        active
            .publish(Ok(&status_update(&task)), Some(task.clone()))
            .await;
        manager.finish(&task.id, &active).await;
    }
}

impl Drop for FinishCancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            let manager = self.manager.clone();
            let active = self.active.take();
            let task = self.task.clone();
            if let Some(runtime) = &self.runtime {
                runtime.spawn(finish_cancel(manager, active, task));
            }
        }
    }
}

/// A subscription that `ExecutionManager::start` attaches to the task's next
/// execution. Dropped first, it leaves nothing behind in the registry.
struct Waiter {
    manager: Arc<ExecutionManager>,
    task_id: TaskId,
    attached: Option<oneshot::Receiver<Resubscription>>,
}

impl Waiter {
    /// The execution attached so far, if any.
    fn attached(&mut self) -> Option<Resubscription> {
        self.attached.as_mut()?.try_recv().ok()
    }

    /// The events of the execution once attached; none if the handler goes
    /// away first.
    fn into_stream(mut self) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        stream::once(async move { self.attached.as_mut()?.await.ok() })
            .filter_map(future::ready)
            .flat_map(|(receiver, snapshot_task, sequence)| {
                subscription_stream(receiver, snapshot_task, sequence)
            })
            .boxed()
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        // Closing the receiver is what marks this waiter's own sender closed.
        self.attached = None;
        let mut waiting = self.manager.waiting();
        if let Some(waiters) = waiting.get_mut(&self.task_id) {
            waiters.retain(|waiter| !waiter.is_closed());
            if waiters.is_empty() {
                waiting.remove(&self.task_id);
            }
        }
    }
}

struct ExecutionRuntime {
    executor: Arc<dyn crate::AgentExecutor>,
    task_store: Arc<dyn crate::TaskStore>,
    push_config_store: Option<Arc<dyn crate::PushConfigStore>>,
    push_sender: Option<Arc<crate::HttpPushSender>>,
    execution_manager: Arc<ExecutionManager>,
    input_required_grace: Duration,
}

struct SubscriptionState {
    receiver: broadcast::Receiver<ExecutionEvent>,
    snapshot_task: Option<Task>,
    min_sequence: u64,
    done: bool,
}

fn is_terminal_event(event: &StreamResponse) -> bool {
    match event {
        StreamResponse::Task(task) => task.status.state.is_terminal(),
        StreamResponse::StatusUpdate(update) => update.status.state.is_terminal(),
        _ => false,
    }
}

fn task_id_for_event(event: &StreamResponse) -> Option<&str> {
    match event {
        StreamResponse::Task(task) => Some(&task.id),
        StreamResponse::StatusUpdate(update) => Some(&update.task_id),
        StreamResponse::ArtifactUpdate(update) => Some(&update.task_id),
        StreamResponse::Message(_) => None,
    }
}

fn should_interrupt_non_streaming(
    req: &SendMessageRequest,
    event: &StreamResponse,
) -> Option<TaskId> {
    if req
        .configuration
        .as_ref()
        .and_then(|config| config.return_immediately)
        .unwrap_or(false)
    {
        return match event {
            StreamResponse::Message(_) => None,
            _ => task_id_for_event(event).map(ToOwned::to_owned),
        };
    }

    match event {
        StreamResponse::Task(task) if task.status.state == TaskState::AuthRequired => {
            Some(task.id.clone())
        }
        StreamResponse::StatusUpdate(update) if update.status.state == TaskState::AuthRequired => {
            Some(update.task_id.clone())
        }
        _ => None,
    }
}

async fn send_push_notifications(
    task_id: &str,
    push_config_store: Option<&dyn crate::PushConfigStore>,
    push_sender: Option<&crate::HttpPushSender>,
    event: &StreamResponse,
) -> Result<(), A2AError> {
    let Some(push_config_store) = push_config_store else {
        return Ok(());
    };
    let Some(push_sender) = push_sender else {
        return Ok(());
    };

    let configs = push_config_store.list(task_id).await?;
    for config in configs {
        push_sender.send_push(&config, event.clone()).await?;
    }

    Ok(())
}

/// `send_push_notifications` for an execution's own event: the push gate is
/// read after the configuration lookup, before each push, and the push is
/// skipped once a cancel has committed. A push admitted before that may still
/// be sent and delivered after the cancel returns.
async fn send_execution_push(
    active: &ActiveExecution,
    task_id: &str,
    push_config_store: Option<&dyn crate::PushConfigStore>,
    push_sender: Option<&crate::HttpPushSender>,
    event: &StreamResponse,
) -> Result<(), A2AError> {
    let Some(push_config_store) = push_config_store else {
        return Ok(());
    };
    let Some(push_sender) = push_sender else {
        return Ok(());
    };

    let configs = push_config_store.list(task_id).await?;
    for config in configs {
        if active.push_gate.load(Ordering::SeqCst) {
            return Ok(());
        }
        push_sender.send_push(&config, event.clone()).await?;
    }

    Ok(())
}

async fn save_task(task_store: &dyn crate::TaskStore, mut task: Task) -> Result<Task, A2AError> {
    // DM-SERIAL-001: a persisted/returned task status must carry a timestamp.
    // This is the single persistence chokepoint for executor events, so
    // backfilling here covers the task-snapshot and status-update paths
    // alike, while preserving any timestamp the executor already supplied.
    if task.status.timestamp.is_none() {
        task.status.timestamp = Some(chrono::Utc::now());
    }
    match task_store.update(task.clone()).await {
        Ok(_) => Ok(task),
        Err(error) if error.code == error_code::TASK_NOT_FOUND => {
            task_store.create(task.clone()).await?;
            Ok(task)
        }
        Err(error) => Err(error),
    }
}

/// DM-SERIAL-001: backfills a missing status timestamp on the event itself,
/// before it is both persisted (via `apply_event_to_task`/`save_task`) and
/// broadcast to any live subscriber -- `save_task`'s own backfill only
/// covers what gets persisted; a subscriber watching `send_streaming_message`
/// or `subscribe_to_task` receives the broadcast event directly, never a
/// reload from the store, so backfilling only at persistence time still
/// leaves a live subscriber seeing a timestamp-less status.
fn backfill_status_timestamp(event: &mut StreamResponse) {
    let status = match event {
        StreamResponse::Task(task) => &mut task.status,
        StreamResponse::StatusUpdate(update) => &mut update.status,
        StreamResponse::ArtifactUpdate(_) | StreamResponse::Message(_) => return,
    };
    if status.timestamp.is_none() {
        status.timestamp = Some(chrono::Utc::now());
    }
}

async fn apply_event_to_task(
    task_store: &dyn crate::TaskStore,
    current_task: Option<Task>,
    event: &StreamResponse,
) -> Result<Option<Task>, A2AError> {
    match event {
        StreamResponse::Task(task) => save_task(task_store, task.clone()).await.map(Some),
        StreamResponse::StatusUpdate(update) => {
            let mut task = match current_task {
                Some(task) => task,
                None => task_store
                    .get(&update.task_id)
                    .await?
                    .ok_or_else(|| A2AError::task_not_found(&update.task_id))?,
            };
            task.status = update.status.clone();
            save_task(task_store, task).await.map(Some)
        }
        StreamResponse::ArtifactUpdate(update) => {
            let mut task = match current_task {
                Some(task) => task,
                None => task_store
                    .get(&update.task_id)
                    .await?
                    .ok_or_else(|| A2AError::task_not_found(&update.task_id))?,
            };
            let artifacts = task.artifacts.get_or_insert_with(Vec::new);
            let existing = artifacts
                .iter_mut()
                .find(|artifact| artifact.artifact_id == update.artifact.artifact_id);
            if update.append.unwrap_or(false) {
                let artifact = existing.ok_or_else(A2AError::invalid_agent_response)?;
                artifact.parts.extend(update.artifact.parts.iter().cloned());
                if let Some(metadata) = &update.artifact.metadata {
                    artifact
                        .metadata
                        .get_or_insert_with(Default::default)
                        .extend(metadata.clone());
                }
            } else if let Some(artifact) = existing {
                *artifact = update.artifact.clone();
            } else {
                artifacts.push(update.artifact.clone());
            }
            save_task(task_store, task).await.map(Some)
        }
        StreamResponse::Message(_) => Ok(current_task),
    }
}

/// The task an execution that failed midway leaves behind: FAILED, so a
/// caller polling `GetTask` or listing tasks sees it end. The status message
/// is the sanitized error; the error itself still reaches the live
/// subscribers. A task already terminal (canceled meanwhile) is left alone.
///
/// The FAILED state is pushed to the task's webhooks (§4.3.3); a failed push
/// is dropped, as the task is already FAILED.
async fn fail_task(
    runtime: &ExecutionRuntime,
    task: Option<Task>,
    error: &A2AError,
) -> Option<Task> {
    let mut task = task.filter(|task| !task.status.state.is_terminal())?;
    let text = crate::sanitized_internal_error(&error.message).message;
    task.status = TaskStatus {
        state: TaskState::Failed,
        message: Some(Message {
            task_id: Some(task.id.clone()),
            context_id: Some(task.context_id.clone()),
            ..Message::new(Role::Agent, vec![Part::text(text)])
        }),
        timestamp: Some(chrono::Utc::now()),
    };
    let task = save_task(runtime.task_store.as_ref(), task).await.ok()?;
    let _ = send_push_notifications(
        &task.id,
        runtime.push_config_store.as_deref(),
        runtime.push_sender.as_deref(),
        &status_update(&task),
    )
    .await;
    Some(task)
}

/// The status update that delivers a task's current status: the shape a
/// transition the handler commits itself (FAILED on an execution error,
/// CANCELED on `begin_cancel`) is pushed in, like one the executor emits.
fn status_update(task: &Task) -> StreamResponse {
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
        task_id: task.id.clone(),
        context_id: task.context_id.clone(),
        status: task.status.clone(),
        metadata: None,
    })
}

/// A subscription released by a cancel between turns before its stream began:
/// the task as read first (§3.1.6), then the cancellation's events. A task
/// already terminal ends the stream, as a terminal snapshot does in
/// [`subscription_stream`] (§3.1.6: the stream terminates at a terminal state).
fn task_then_events(
    task: Task,
    receiver: broadcast::Receiver<ExecutionEvent>,
    sequence: u64,
) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
    if task.status.state.is_terminal() {
        return stream::once(async move { Ok(StreamResponse::Task(task)) }).boxed();
    }
    stream::once(async move { Ok(StreamResponse::Task(task)) })
        .chain(subscription_stream(receiver, None, sequence))
        .boxed()
}

fn subscription_stream(
    receiver: broadcast::Receiver<ExecutionEvent>,
    snapshot_task: Option<Task>,
    min_sequence: u64,
) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
    Box::pin(futures::stream::unfold(
        SubscriptionState {
            receiver,
            snapshot_task,
            min_sequence,
            done: false,
        },
        |mut state| async move {
            if state.done {
                return None;
            }

            if let Some(task) = state.snapshot_task.take() {
                if task.status.state.is_terminal() {
                    state.done = true;
                }
                return Some((Ok(StreamResponse::Task(task)), state));
            }

            loop {
                match state.receiver.recv().await {
                    Ok(event) if event.sequence <= state.min_sequence => continue,
                    Ok(event) => {
                        state.min_sequence = event.sequence;
                        match &event.result {
                            Ok(item) if is_terminal_event(item) => state.done = true,
                            // §3.1.2: a Message answer is "exactly one Message
                            // object and then close immediately". Nothing may
                            // follow an answering Message on that execution, so
                            // attached and waiting subscriptions (§3.1.6), which
                            // follow the same execution, end at the Message too,
                            // and a pending cancellation's later items do not
                            // follow it.
                            Ok(StreamResponse::Message(_)) | Err(_) => state.done = true,
                            _ => {}
                        }
                        return Some((event.result.clone(), state));
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        state.done = true;
                        return Some((
                            Err(crate::sanitized_internal_error(
                                "subscription fell behind active execution",
                            )),
                            state,
                        ));
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    ))
}

/// §3.1.2: a task lifecycle stream "MUST begin with the Task object". An
/// executor may open its turn with a status or artifact update instead; the
/// response stream then begins with `task`, the task as the execution
/// started from it, before that update applies, so the update is not
/// delivered twice. A first Task or Message, or an error, passes untouched.
fn open_with_task(
    events: BoxStream<'static, Result<StreamResponse, A2AError>>,
    task: Task,
) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
    let mut task = Some(task);
    events
        .flat_map(move |item| {
            let opens_task = matches!(
                item,
                Ok(StreamResponse::StatusUpdate(_) | StreamResponse::ArtifactUpdate(_))
            );
            let lead = task.take().filter(|_| opens_task);
            stream::iter(
                lead.map(|task| Ok(StreamResponse::Task(task)))
                    .into_iter()
                    .chain([item]),
            )
        })
        .boxed()
}

async fn drive_execution(
    runtime: ExecutionRuntime,
    task_id: TaskId,
    active: Arc<ActiveExecution>,
    exec_ctx: crate::ExecutorContext,
) {
    let _abandon = AbandonOnDrop(Arc::clone(&active));
    let mut current_task = {
        let state = active.state.read().await;
        state.snapshot_task.clone()
    };
    let mut stream = runtime.executor.execute(exec_ctx);
    let mut failure = None;
    // §3.1.2: a response is one Message, or a Task and its updates, not both.
    let (mut answered, mut tracked) = (false, false);

    while let Some(result) = stream.next().await {
        if active.snapshot_is_terminal().await {
            break;
        }

        match result {
            Ok(mut event) => {
                let message = matches!(event, StreamResponse::Message(_));
                if answered || (message && tracked) {
                    failure = Some(A2AError::invalid_agent_response());
                    break;
                }
                answered = message;
                tracked |= !message;
                backfill_status_timestamp(&mut event);
                // Before the status is stored, so a reply to it finds the turn
                // at `Asked`.
                active.follow(&event);
                match apply_event_to_task(runtime.task_store.as_ref(), current_task.clone(), &event)
                    .await
                {
                    Ok(updated_task) => {
                        current_task = updated_task.clone();
                        if let Err(error) = send_execution_push(
                            &active,
                            &task_id,
                            runtime.push_config_store.as_deref(),
                            runtime.push_sender.as_deref(),
                            &event,
                        )
                        .await
                        {
                            failure = Some(error);
                            break;
                        }
                        active.publish(Ok(&event), updated_task).await;
                        // Only now: a slow push must not use up the grace.
                        active.published(runtime.input_required_grace);
                        if is_terminal_event(&event) {
                            break;
                        }
                    }
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }

    if let Some(error) = failure {
        let failed = fail_task(&runtime, current_task, &error).await;
        active.publish(Err(&error), failed).await;
    }

    runtime.execution_manager.finish(&task_id, &active).await;
}

/// Transport-agnostic request handler interface.
///
/// This is the core interface consumed by all protocol bindings
/// (JSON-RPC, REST, gRPC). The [`DefaultRequestHandler`] provides a
/// standard implementation that orchestrates task lifecycle, storage,
/// and executor dispatch.
#[async_trait]
pub trait RequestHandler: Send + Sync + 'static {
    async fn send_message(
        &self,
        params: &ServiceParams,
        req: SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError>;

    async fn send_streaming_message(
        &self,
        params: &ServiceParams,
        req: SendMessageRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError>;

    async fn get_task(&self, params: &ServiceParams, req: GetTaskRequest)
    -> Result<Task, A2AError>;

    async fn list_tasks(
        &self,
        params: &ServiceParams,
        req: ListTasksRequest,
    ) -> Result<ListTasksResponse, A2AError>;

    async fn cancel_task(
        &self,
        params: &ServiceParams,
        req: CancelTaskRequest,
    ) -> Result<Task, A2AError>;

    async fn subscribe_to_task(
        &self,
        params: &ServiceParams,
        req: SubscribeToTaskRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError>;

    async fn create_push_config(
        &self,
        params: &ServiceParams,
        req: TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError>;

    async fn get_push_config(
        &self,
        params: &ServiceParams,
        req: GetTaskPushNotificationConfigRequest,
    ) -> Result<TaskPushNotificationConfig, A2AError>;

    async fn list_push_configs(
        &self,
        params: &ServiceParams,
        req: ListTaskPushNotificationConfigsRequest,
    ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError>;

    async fn delete_push_config(
        &self,
        params: &ServiceParams,
        req: DeleteTaskPushNotificationConfigRequest,
    ) -> Result<(), A2AError>;

    async fn get_extended_agent_card(
        &self,
        params: &ServiceParams,
        req: GetExtendedAgentCardRequest,
    ) -> Result<AgentCard, A2AError>;
}

/// Decides whether a request may proceed.
///
/// The handler never treats a non-empty header as a principal. An
/// implementation must validate whatever credential it accepts (token, DID,
/// session) and return [`A2AError`] when that check fails. `task_id` is set
/// when the method addresses one task and is reserved for owner checks.
pub trait RequestAuthorizer: Send + Sync {
    fn authorize(&self, params: &ServiceParams, task_id: Option<&str>) -> Result<(), A2AError>;
}

impl<F> RequestAuthorizer for F
where
    F: Fn(&ServiceParams, Option<&str>) -> Result<(), A2AError> + Send + Sync,
{
    fn authorize(&self, params: &ServiceParams, task_id: Option<&str>) -> Result<(), A2AError> {
        self(params, task_id)
    }
}

/// Default implementation of [`RequestHandler`] that orchestrates
/// task lifecycle management, storage, and executor dispatch.
pub struct DefaultRequestHandler {
    executor: Arc<dyn crate::AgentExecutor>,
    task_store: Arc<dyn crate::TaskStore>,
    execution_manager: Arc<ExecutionManager>,
    push_config_store: Option<Arc<dyn crate::PushConfigStore>>,
    push_sender: Option<Arc<crate::HttpPushSender>>,
    capabilities: AgentCapabilities,
    default_input_modes: Vec<String>,
    authorizer: Option<Arc<dyn RequestAuthorizer>>,
    extended_agent_card: Option<Arc<dyn ExtendedAgentCardResolver>>,
    input_required_grace: Duration,
}

/// Supplies the authenticated extended Agent Card (§12.4, §10.1).
///
/// A resolver rather than a stored card because §12.4 has the extended card
/// fetched *under a security scheme*: which skills an agent reveals can
/// legitimately differ by caller, and `ServiceParams` is where the caller's
/// credentials arrive. An agent serving one card to everyone can ignore the
/// argument — [`DefaultRequestHandler::with_extended_agent_card`] wraps a
/// plain card for exactly that case.
pub trait ExtendedAgentCardResolver: Send + Sync {
    fn resolve(&self, params: &ServiceParams) -> Result<AgentCard, A2AError>;
}

impl<F> ExtendedAgentCardResolver for F
where
    F: Fn(&ServiceParams) -> Result<AgentCard, A2AError> + Send + Sync,
{
    fn resolve(&self, params: &ServiceParams) -> Result<AgentCard, A2AError> {
        self(params)
    }
}

impl DefaultRequestHandler {
    pub fn new(executor: impl crate::AgentExecutor, task_store: impl crate::TaskStore) -> Self {
        DefaultRequestHandler {
            executor: Arc::new(executor),
            task_store: Arc::new(task_store),
            execution_manager: Arc::new(ExecutionManager::default()),
            push_config_store: None,
            push_sender: None,
            capabilities: AgentCapabilities::default(),
            default_input_modes: Vec::new(),
            authorizer: None,
            extended_agent_card: None,
            input_required_grace: DEFAULT_INPUT_REQUIRED_GRACE,
        }
    }

    /// Serve `card` as the extended Agent Card, identically for every caller.
    ///
    /// Also declares the `extendedAgentCard` capability, since serving one
    /// and advertising it should not be two separate things to remember —
    /// an explicit `with_capabilities(..)` still overrides it either way.
    pub fn with_extended_agent_card(mut self, card: AgentCard) -> Self {
        self.capabilities.extended_agent_card.get_or_insert(true);
        self.with_extended_agent_card_resolver(move |_: &ServiceParams| Ok(card.clone()))
    }

    /// Serve an extended Agent Card computed per caller, so an agent can
    /// reveal different skills to different principals (§12.4).
    pub fn with_extended_agent_card_resolver(
        mut self,
        resolver: impl ExtendedAgentCardResolver + 'static,
    ) -> Self {
        self.capabilities.extended_agent_card.get_or_insert(true);
        self.extended_agent_card = Some(Arc::new(resolver));
        self
    }

    /// Install an authorizer. The default handler does not enforce one.
    pub fn with_authorizer(mut self, authorizer: impl RequestAuthorizer + 'static) -> Self {
        self.authorizer = Some(Arc::new(authorizer));
        self
    }

    fn authorize(&self, params: &ServiceParams, task_id: Option<&str>) -> Result<(), A2AError> {
        self.require_extensions(params)?;
        match &self.authorizer {
            Some(authorizer) => authorizer.authorize(params, task_id),
            None => Ok(()),
        }
    }

    /// §3.3.4: a request that does not activate every extension the card
    /// marks `required` is refused. Activation is the `A2A-Extensions`
    /// service parameter, comma-separated or repeated (§9.2, §10.2, §11.2).
    fn require_extensions(&self, params: &ServiceParams) -> Result<(), A2AError> {
        let Some(extensions) = &self.capabilities.extensions else {
            return Ok(());
        };
        let activated: Vec<&str> = params
            .get(&SVC_PARAM_EXTENSIONS.to_ascii_lowercase())
            .into_iter()
            .flatten()
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .collect();
        match extensions
            .iter()
            .find(|ext| ext.required == Some(true) && !activated.contains(&ext.uri.as_str()))
        {
            Some(missing) => Err(A2AError::extension_support_required(&missing.uri)),
            None => Ok(()),
        }
    }

    pub fn with_push_config_store(
        mut self,
        push_config_store: impl crate::PushConfigStore,
    ) -> Self {
        self.push_sender = Some(Arc::new(crate::HttpPushSender::new(None)));
        self.push_config_store = Some(Arc::new(push_config_store));
        // Only a default: an explicit `Some(false)` from `with_capabilities`
        // stands, so the result no longer depends on which builder method was
        // called last.
        self.capabilities.push_notifications.get_or_insert(true);
        self
    }

    pub fn with_push_notifications(
        mut self,
        push_config_store: impl crate::PushConfigStore,
        push_sender: crate::HttpPushSender,
    ) -> Self {
        self.push_config_store = Some(Arc::new(push_config_store));
        self.push_sender = Some(Arc::new(push_sender));
        self.capabilities.push_notifications.get_or_insert(true);
        self
    }

    pub fn with_capabilities(mut self, capabilities: AgentCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Declares the media types incoming message parts may use (§5.1's
    /// `defaultInputModes`). Empty (the default) means unrestricted, so
    /// embedders that never call this see no change in behavior.
    pub fn with_default_input_modes(mut self, modes: impl Into<Vec<String>>) -> Self {
        self.default_input_modes = modes.into();
        self
    }

    /// How long a reply to a task in `INPUT_REQUIRED` waits for the turn
    /// that asked to end its executor's stream, counted from when the
    /// question is published to subscribers. Storing and pushing the
    /// question come before and do not count. A reply still waiting when the
    /// grace runs out, or arriving after it, is refused as in progress, and
    /// so is one whose turn goes back to work meanwhile. Zero refuses a
    /// reply as soon as the question is published while the stream is still
    /// open. Each question the turn publishes starts the grace again. A
    /// grace too long to add to the clock leaves the wait unbounded.
    /// Defaults to 5 seconds.
    pub fn with_input_required_grace(mut self, grace: Duration) -> Self {
        self.input_required_grace = grace;
        self
    }

    /// A part with a declared, non-empty media type that isn't among the
    /// advertised `defaultInputModes` is rejected; a part that declares none
    /// is unrestricted, and so is every part when no modes were declared.
    fn validate_content_types(&self, message: &Message) -> Result<(), A2AError> {
        if self.default_input_modes.is_empty() {
            return Ok(());
        }
        let supported = message.parts.iter().all(|part| {
            part.media_type.as_deref().is_none_or(|media_type| {
                media_type.is_empty() || self.default_input_modes.iter().any(|m| m == media_type)
            })
        });
        if supported {
            Ok(())
        } else {
            Err(A2AError::content_type_not_supported())
        }
    }

    /// §13.3: refuse a capability-gated operation the card does not declare.
    ///
    /// `None` means "not restricted", not "refused". `AgentCapabilities::
    /// default()` leaves every field `None` and most embedders never call
    /// [`Self::with_capabilities`], so treating `None` as a refusal would
    /// break all of them at once. Only an explicit `Some(false)` refuses.
    fn require_capability(
        declared: Option<bool>,
        unsupported: impl FnOnce() -> A2AError,
    ) -> Result<(), A2AError> {
        match declared {
            Some(false) => Err(unsupported()),
            _ => Ok(()),
        }
    }

    fn require_streaming(&self) -> Result<(), A2AError> {
        Self::require_capability(self.capabilities.streaming, || {
            A2AError::unsupported_operation("the agent card does not declare streaming")
        })
    }

    fn require_push_notifications(&self) -> Result<(), A2AError> {
        Self::require_capability(
            self.capabilities.push_notifications,
            A2AError::push_notification_not_supported,
        )
    }

    /// The push-config store, refusing first when the card declares that the
    /// agent does not support push notifications (§13.3). Distinct from
    /// [`Self::push_config_store`], which reports the *deployment* state — a
    /// store that was never supplied — with the same error code.
    fn push_config_store_checked(&self) -> Result<&dyn crate::PushConfigStore, A2AError> {
        self.require_push_notifications()?;
        self.push_config_store()
    }

    fn push_config_store(&self) -> Result<&dyn crate::PushConfigStore, A2AError> {
        self.push_config_store
            .as_deref()
            .ok_or_else(A2AError::push_notification_not_supported)
    }

    async fn load_task(&self, task_id: &str) -> Result<Task, A2AError> {
        self.task_store
            .get(task_id)
            .await?
            .ok_or_else(|| A2AError::task_not_found(task_id))
    }

    async fn prepare_task_for_execution(
        &self,
        req: &SendMessageRequest,
    ) -> Result<(Task, Option<Task>, String), A2AError> {
        // A2A §3.4.2: a client-provided taskId MUST reference an existing task,
        // and client-provided ids for *creating* tasks are not supported. Only
        // an absent taskId may mint a new one.
        let task_id = match req.message.task_id.clone() {
            Some(id) => id,
            None => new_task_id(),
        };
        let stored = self.task_store.get(&task_id).await?;
        if stored.is_none() && req.message.task_id.is_some() {
            return Err(A2AError::task_not_found(&task_id));
        }
        if stored
            .as_ref()
            .is_some_and(|task| task.status.state.is_terminal())
        {
            return Err(A2AError::unsupported_operation(format!(
                "task {task_id} has already reached a terminal state"
            )));
        }

        // A2A §3.4.3: reject a mismatching contextId/taskId pair, and infer
        // contextId from the task when only taskId is given.
        let context_id = match stored.as_ref() {
            Some(task) => {
                if let Some(requested) = req.message.context_id.as_deref() {
                    if requested != task.context_id {
                        return Err(A2AError::invalid_params(format!(
                            "contextId {requested} does not match task {task_id}, \
                             which belongs to context {}",
                            task.context_id
                        )));
                    }
                }
                task.context_id.clone()
            }
            None => req
                .message
                .context_id
                .clone()
                .unwrap_or_else(new_context_id),
        };

        let task = if let Some(mut existing) = stored.clone() {
            // A continuation turn's own incoming message was never otherwise
            // recorded anywhere: the executor only sees it via `ctx.message`
            // for deciding this turn's behavior, and `apply_event_to_task`
            // only ever merges status/artifact deltas onto the snapshot
            // started here, never anything content-derived. Append it so
            // `history` actually accumulates across turns. The agent's last
            // word (an INPUT_REQUIRED question) lives only in `status.message`
            // and the next status replaces it, so it goes in first.
            let asked = existing.status.message.clone();
            let history = existing.history.get_or_insert_with(Vec::new);
            if let Some(asked) = asked.filter(|asked| {
                history
                    .iter()
                    .all(|seen| seen.message_id != asked.message_id)
            }) {
                history.push(asked);
            }
            history.push(req.message.clone());
            existing
        } else {
            let task = Task {
                id: task_id,
                context_id: context_id.clone(),
                status: TaskStatus {
                    state: TaskState::Submitted,
                    message: None,
                    timestamp: Some(chrono::Utc::now()),
                },
                artifacts: None,
                history: Some(vec![req.message.clone()]),
                metadata: None,
            };
            self.task_store.create(task.clone()).await?;
            task
        };

        Ok((task, stored, context_id))
    }

    async fn save_request_push_config(
        &self,
        task_id: &str,
        req: &SendMessageRequest,
    ) -> Result<(), A2AError> {
        let Some(config) = req
            .configuration
            .as_ref()
            .and_then(|configuration| configuration.task_push_notification_config.clone())
        else {
            return Ok(());
        };

        let mut config = config;
        config.task_id = task_id.to_string();
        if config.tenant.is_none() {
            config.tenant = req.tenant.clone();
        }
        self.push_config_store_checked()?.save(config).await?;
        Ok(())
    }

    async fn start_execution(
        &self,
        params: &ServiceParams,
        req: SendMessageRequest,
        include_task_snapshot_in_context: bool,
    ) -> Result<StartedExecution, A2AError> {
        if req.message.role != Role::User {
            let received = match req.message.role {
                Role::Agent => "ROLE_AGENT",
                Role::Unspecified => "ROLE_UNSPECIFIED",
                Role::User => "ROLE_USER",
            };
            return Err(A2AError::invalid_params(format!(
                "client messages must have role ROLE_USER, got decoded role {received}"
            )));
        }
        self.validate_content_types(&req.message)?;
        // A continuation reads the task and registers its execution under the
        // task's admission lock: another turn of the task cannot run between
        // the read and the registration.
        // The registry is checked first: while an earlier turn runs, its
        // events could be persisted between this read and the registration.
        // A turn that asked for input stays registered until its executor
        // ends its stream; a reply waits for that, within the grace, instead
        // of being refused. Refused, it drops the admission with it.
        let admission = match req.message.task_id.as_deref() {
            Some(task_id) => {
                let admission = self.execution_manager.admit(task_id).await;
                if let Some(active) = self.execution_manager.get(task_id).await {
                    if !active.gave_way().await {
                        return Err(A2AError::invalid_request(format!(
                            "task execution is already in progress: {task_id}"
                        )));
                    }
                }
                Some(admission)
            }
            None => None,
        };
        let (task, stored_task, context_id) = self.prepare_task_for_execution(&req).await?;
        let task_id = task.id.clone();
        self.save_request_push_config(&task_id, &req).await?;
        let active = self.execution_manager.start(task.clone()).await?;
        drop(admission);
        let receiver = active.subscribe();

        let exec_ctx = crate::ExecutorContext {
            message: Some(req.message),
            task_id: task_id.clone(),
            stored_task: if include_task_snapshot_in_context {
                Some(task.clone())
            } else {
                stored_task
            },
            context_id,
            metadata: req.metadata,
            user: None,
            service_params: params.clone(),
            tenant: req.tenant,
        };

        let runtime = ExecutionRuntime {
            executor: Arc::clone(&self.executor),
            task_store: Arc::clone(&self.task_store),
            push_config_store: self.push_config_store.clone(),
            push_sender: self.push_sender.clone(),
            execution_manager: Arc::clone(&self.execution_manager),
            input_required_grace: self.input_required_grace,
        };
        let active_execution = active.clone();
        let execution_task_id = task_id.clone();

        tokio::spawn(async move {
            drive_execution(runtime, execution_task_id, active_execution, exec_ctx).await;
        });

        Ok((task_id, task, subscription_stream(receiver, None, 0)))
    }
}

#[async_trait]
impl RequestHandler for DefaultRequestHandler {
    async fn send_message(
        &self,
        params: &ServiceParams,
        req: SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError> {
        self.authorize(params, req.message.task_id.as_deref())?;
        // ACTS CORE-HIST-003: configuration.historyLength governs this
        // response's own inline task the same way it governs a later
        // GetTask, so it has to be applied here too, not just there.
        let history_length = req
            .configuration
            .as_ref()
            .and_then(|configuration| configuration.history_length);
        let (task_id, _, mut stream) = self.start_execution(params, req.clone(), true).await?;
        let mut last_event = None;

        while let Some(item) = stream.next().await {
            let event = item?;

            if let Some(interrupt_task_id) = should_interrupt_non_streaming(&req, &event) {
                let mut task = self.load_task(&interrupt_task_id).await?;
                apply_history_length(&mut task, history_length);
                return Ok(SendMessageResponse::Task(task));
            }

            match event {
                StreamResponse::Message(message) => {
                    return Ok(SendMessageResponse::Message(message));
                }
                other => last_event = Some(other),
            }
        }

        match last_event {
            Some(StreamResponse::Task(mut task)) => {
                apply_history_length(&mut task, history_length);
                Ok(SendMessageResponse::Task(task))
            }
            Some(StreamResponse::StatusUpdate(update)) => {
                let mut task = self.load_task(&update.task_id).await?;
                apply_history_length(&mut task, history_length);
                Ok(SendMessageResponse::Task(task))
            }
            Some(StreamResponse::ArtifactUpdate(update)) => {
                let mut task = self.load_task(&update.task_id).await?;
                apply_history_length(&mut task, history_length);
                Ok(SendMessageResponse::Task(task))
            }
            Some(StreamResponse::Message(message)) => Ok(SendMessageResponse::Message(message)),
            None => {
                let mut task = self.load_task(&task_id).await?;
                apply_history_length(&mut task, history_length);
                Ok(SendMessageResponse::Task(task))
            }
        }
    }

    async fn send_streaming_message(
        &self,
        params: &ServiceParams,
        req: SendMessageRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.authorize(params, req.message.task_id.as_deref())?;
        self.require_streaming()?;
        // The history cap binds every Task in the response, streamed ones too.
        let history_length = req
            .configuration
            .as_ref()
            .and_then(|configuration| configuration.history_length);
        let (_, initial_task, stream) = self.start_execution(params, req, false).await?;
        let stream = open_with_task(stream, initial_task);
        Ok(Box::pin(stream.map(move |item| {
            item.map(|mut event| {
                if let StreamResponse::Task(task) = &mut event {
                    apply_history_length(task, history_length);
                }
                event
            })
        })))
    }

    async fn get_task(
        &self,
        params: &ServiceParams,
        req: GetTaskRequest,
    ) -> Result<Task, A2AError> {
        self.authorize(params, Some(&req.id))?;
        let mut task = self
            .task_store
            .get(&req.id)
            .await?
            .ok_or_else(|| A2AError::task_not_found(&req.id))?;
        apply_history_length(&mut task, req.history_length);
        Ok(task)
    }

    /// Bounds the page twice, and neither is redundant: `TaskStore` is a
    /// public trait.
    ///
    /// Clamping `page_size` before the call bounds a store that honours it
    /// -- the ordinary case, and the one that turns `pageSize=999999999`
    /// into a real query. Truncating the response bounds a store that
    /// ignores it, which cannot be detected from here.
    ///
    /// On truncation the store's `next_page_token` is left alone: paging is
    /// the store's own scheme (the in-tree stores use offsets, another may
    /// use an opaque cursor) so no correct token can be synthesised. See
    /// [`TaskStore::list`](crate::TaskStore::list).
    async fn list_tasks(
        &self,
        params: &ServiceParams,
        req: ListTasksRequest,
    ) -> Result<ListTasksResponse, A2AError> {
        self.authorize(params, None)?;
        let page_size = resolve_page_size(req.page_size);
        let req = ListTasksRequest {
            page_size: Some(page_size as i32),
            ..req
        };
        let mut response = self.task_store.list(&req).await?;
        response.tasks.truncate(page_size);
        for task in &mut response.tasks {
            apply_history_length(task, req.history_length);
            // §3.1.4: artifacts are omitted unless the caller asks for them.
            if req.include_artifacts != Some(true) {
                task.artifacts = None;
            }
        }
        Ok(response)
    }

    async fn cancel_task(
        &self,
        params: &ServiceParams,
        req: CancelTaskRequest,
    ) -> Result<Task, A2AError> {
        self.authorize(params, Some(&req.id))?;
        let task = self.load_task(&req.id).await?;

        // Idempotent: re-cancelling an already-canceled task is a no-op that
        // returns the current task (matching a2a-go). Other terminal states
        // are still not cancelable, per A2A and a2a-cli SPEC.md §10.4.
        if task.status.state == TaskState::Canceled {
            // The cancel that committed CANCELED may not have closed the
            // push gate yet; this one must not be acknowledged before it is.
            self.execution_manager.close_push_gate(&req.id).await;
            return Ok(task);
        }
        if task.status.state.is_terminal() {
            return Err(A2AError::task_not_cancelable(&req.id));
        }

        // Atomically transition the task to CANCELED so two concurrent cancel
        // requests cannot both pass the check-then-act window.
        let task = match self.task_store.begin_cancel(&req.id).await {
            Ok(task) => task,
            Err(error) if error.code == error_code::TASK_NOT_CANCELABLE => {
                // Raced with another cancel or with task completion. Keep the
                // same semantics as the upfront check: a task another cancel
                // already moved to CANCELED is returned (idempotent); any
                // other terminal state is still not cancelable.
                let raced = self.load_task(&req.id).await?;
                if raced.status.state == TaskState::Canceled {
                    self.execution_manager.close_push_gate(&req.id).await;
                    return Ok(raced);
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };

        // The task is canceled in the store from here on, however the rest of
        // this ends, so no subscription may stay waiting for its next turn.
        let _release = ReleaseOnDrop {
            manager: &self.execution_manager,
            task: task.clone(),
        };

        let mut finish_cancel_guard = FinishCancelOnDrop {
            manager: Arc::clone(&self.execution_manager),
            active: None,
            task: task.clone(),
            armed: true,
            runtime: tokio::runtime::Handle::try_current().ok(),
        };
        let (active_execution, mut parked) =
            match self.execution_manager.get_or_take_waiting(&req.id).await {
                Ok(active) => (Some(active), None),
                Err(waiters) if waiters.is_empty() => (None, None),
                Err(waiters) => (
                    None,
                    Some(ParkedCancel {
                        waiters,
                        items: Vec::new(),
                        task: task.clone(),
                    }),
                ),
            };
        finish_cancel_guard.active = active_execution.clone();
        // No push of the execution is admitted from here on (see `push_gate`).
        if let Some(active) = &active_execution {
            active.push_gate.store(true, Ordering::SeqCst);
        }

        let exec_ctx = crate::ExecutorContext {
            message: None,
            task_id: req.id.clone(),
            stored_task: Some(task.clone()),
            context_id: task.context_id.clone(),
            metadata: req.metadata,
            user: None,
            service_params: params.clone(),
            tenant: req.tenant,
        };

        let mut stream = self.executor.cancel(exec_ctx);
        let mut current_task = Some(task);
        let mut terminal_pushed = false;

        while let Some(event) = stream.next().await {
            match event {
                Ok(mut event) => {
                    backfill_status_timestamp(&mut event);
                    let updated_task = match apply_event_to_task(
                        self.task_store.as_ref(),
                        current_task.clone(),
                        &event,
                    )
                    .await
                    {
                        Ok(task) => task,
                        Err(error) => {
                            finish_cancel_guard.finish(true).await;
                            return Err(error);
                        }
                    };
                    current_task = updated_task.clone();

                    if let Err(error) = send_push_notifications(
                        &req.id,
                        self.push_config_store.as_deref(),
                        self.push_sender.as_deref(),
                        &event,
                    )
                    .await
                    {
                        // The push error belongs to this caller. Subscribers
                        // instead receive the already-committed cancellation.
                        finish_cancel_guard.finish(true).await;
                        return Err(error);
                    }

                    if let Some(active) = &active_execution {
                        active.publish(Ok(&event), updated_task).await;
                    } else if let Some(parked) = &mut parked {
                        parked.items.push(Ok(event.clone()));
                    }

                    if is_terminal_event(&event) {
                        terminal_pushed = true;
                        break;
                    }
                }
                Err(error) => {
                    if let Some(active) = &active_execution {
                        active.publish(Err(&error), None).await;
                    } else if let Some(parked) = &mut parked {
                        parked.items.push(Err(error.clone()));
                    }
                    // CANCELED is committed: push it before the error returns,
                    // without letting a failed push replace that error.
                    if let Ok(task) = self.load_task(&req.id).await {
                        let _ = send_push_notifications(
                            &req.id,
                            self.push_config_store.as_deref(),
                            self.push_sender.as_deref(),
                            &status_update(&task),
                        )
                        .await;
                    }
                    return Err(error);
                }
            }
        }

        finish_cancel_guard.finish(!terminal_pushed).await;
        // The subscriptions taken above get the cancellation's events when
        // `parked` is dropped. One that registers later read the store after
        // `begin_cancel`, so it finds the task terminal; `release` ends any
        // still waiting with the final snapshot.
        let task = self.load_task(&req.id).await?;
        // `begin_cancel` committed CANCELED on its own; an executor whose
        // cancel emits no terminal event leaves that update to push here.
        if !terminal_pushed {
            send_push_notifications(
                &req.id,
                self.push_config_store.as_deref(),
                self.push_sender.as_deref(),
                &status_update(&task),
            )
            .await?;
        }
        drop(parked);
        self.execution_manager.release(&task);
        Ok(task)
    }

    async fn subscribe_to_task(
        &self,
        params: &ServiceParams,
        req: SubscribeToTaskRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.authorize(params, Some(&req.id))?;
        self.require_streaming()?;
        // Registered before the store is read: an execution that starts from
        // here on attaches this subscription itself, so nothing is missed.
        let mut waiter = self.execution_manager.subscribe(&req.id).await;
        if let Some((receiver, snapshot_task, sequence)) = waiter.attached() {
            if snapshot_task.is_none() {
                // Released by a cancel between turns before this stream began:
                // the Task first (§3.1.6), then the cancellation's events. The
                // store is read after the cancel, so this Task is CANCELED and
                // ends the stream (`task_then_events`).
                let task = self.load_task(&req.id).await?;
                return Ok(task_then_events(task, receiver, sequence));
            }
            return Ok(subscription_stream(receiver, snapshot_task, sequence));
        }

        // A registry miss also happens once a task finishes and its
        // execution is cleaned up, so it doesn't by itself mean the task
        // never existed -- check the store to tell the two apart before
        // reporting TaskNotFoundError.
        let task = self.load_task(&req.id).await?;
        // An execution that started while the store was read may have moved
        // the task on already; the waiter has everything it published.
        if let Some((receiver, snapshot_task, sequence)) = waiter.attached() {
            if snapshot_task.is_none() {
                // Released by a cancel between turns while the store was read:
                // the Task first (§3.1.6), then the cancellation's events.
                return Ok(task_then_events(task, receiver, sequence));
            }
            return Ok(subscription_stream(receiver, snapshot_task, sequence));
        }
        if task.status.state.is_terminal() {
            return Err(A2AError::unsupported_operation(format!(
                "task {} has already reached a terminal state",
                req.id
            )));
        }

        // The task is between turns, in an interrupted state; §3.1.6 allows
        // subscribing to any non-terminal task. The stream opens with the
        // task as stored, then follows the execution the next message starts
        // to its end, as a resubscription would (TCK STREAM-SUB-002).
        Ok(stream::once(async move { Ok(StreamResponse::Task(task)) })
            .chain(waiter.into_stream())
            .boxed())
    }

    async fn create_push_config(
        &self,
        params: &ServiceParams,
        req: TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        self.authorize(params, Some(&req.task_id))?;
        self.push_config_store_checked()?.save(req).await
    }

    async fn get_push_config(
        &self,
        params: &ServiceParams,
        req: GetTaskPushNotificationConfigRequest,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        self.authorize(params, Some(&req.task_id))?;
        self.push_config_store_checked()?
            .get(&req.task_id, &req.id)
            .await
    }

    async fn list_push_configs(
        &self,
        params: &ServiceParams,
        req: ListTaskPushNotificationConfigsRequest,
    ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError> {
        self.authorize(params, Some(&req.task_id))?;
        let mut configs = self.push_config_store_checked()?.list(&req.task_id).await?;
        configs.sort_by(|left, right| left.id.cmp(&right.id));

        // Paging for push configs is done here, not in the store: the store
        // is asked for every config for the task and the page is cut from
        // that. PushConfigStore is public, so this clamp is what bounds the
        // response for an implementation with no per-task limit of its own.
        let page_size = resolve_page_size(req.page_size);
        let start = resolve_page_offset(req.page_token.as_deref())?;
        let start = start.min(configs.len());
        let end = (start + page_size).min(configs.len());
        let next_page_token = (end < configs.len()).then(|| end.to_string());

        Ok(ListTaskPushNotificationConfigsResponse {
            configs: configs[start..end].to_vec(),
            next_page_token,
        })
    }

    async fn delete_push_config(
        &self,
        params: &ServiceParams,
        req: DeleteTaskPushNotificationConfigRequest,
    ) -> Result<(), A2AError> {
        self.authorize(params, Some(&req.task_id))?;
        self.push_config_store_checked()?
            .delete(&req.task_id, &req.id)
            .await
    }

    async fn get_extended_agent_card(
        &self,
        params: &ServiceParams,
        _req: GetExtendedAgentCardRequest,
    ) -> Result<AgentCard, A2AError> {
        self.authorize(params, None)?;
        Self::require_capability(self.capabilities.extended_agent_card, || {
            A2AError::unsupported_operation(
                "the agent card does not declare an extended agent card",
            )
        })?;
        match (
            &self.extended_agent_card,
            self.capabilities.extended_agent_card,
        ) {
            (Some(resolver), _) => resolver.resolve(params),
            // A2A defines a code for exactly this condition: the card
            // declares an extended card, but this deployment has not
            // configured one. The client can act on that difference.
            (None, Some(true)) => Err(A2AError::extended_card_not_configured()),
            // §3.3.4: when `extendedAgentCard` is "false or not present" the
            // operation MUST be UNSUPPORTED_OPERATION. Undeclared stays
            // permissive above when a card is configured (no embedder that
            // serves one breaks); with none configured the call could never
            // succeed, so it says what the spec says instead.
            (None, _) => Err(A2AError::unsupported_operation(
                "the agent card does not declare an extended agent card",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::ExecutorContext;
    use crate::pagination::{DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE};
    use crate::push::{InMemoryPushConfigStore, PushConfigStore};
    use crate::task_store::{InMemoryTaskStore, TaskStore, TaskVersion};

    use crate::test_util::install_crypto_provider;
    use axum::{
        Router,
        body::Bytes,
        extract::State,
        http::{HeaderMap, StatusCode, header},
        routing::post,
    };
    use futures::stream;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI32, Ordering};
    use tokio::{
        net::TcpListener,
        sync::{Notify, mpsc, oneshot},
        time::{Duration, timeout},
    };

    struct EchoExecutor;

    struct CountingExecutor(Arc<AtomicI32>);

    impl crate::AgentExecutor for CountingExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            EchoExecutor.execute(ctx)
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            EchoExecutor.cancel(ctx)
        }
    }

    struct PushEventExecutor;

    struct ResumableExecutor {
        release: Arc<Notify>,
    }

    #[derive(Debug)]
    struct CapturedPush {
        authorization: Option<String>,
        notification_token: Option<String>,
        event: StreamResponse,
    }

    impl crate::AgentExecutor for EchoExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let task = Task {
                id: ctx.task_id.clone(),
                context_id: ctx.context_id.clone(),
                status: TaskStatus {
                    state: TaskState::Completed,
                    message: ctx.message,
                    timestamp: None,
                },
                artifacts: None,
                history: None,
                metadata: None,
            };
            Box::pin(stream::once(async move { Ok(StreamResponse::Task(task)) }))
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let task = Task {
                id: ctx.task_id.clone(),
                context_id: ctx.context_id.clone(),
                status: TaskStatus {
                    state: TaskState::Canceled,
                    message: None,
                    timestamp: None,
                },
                artifacts: None,
                history: None,
                metadata: None,
            };
            Box::pin(stream::once(async move { Ok(StreamResponse::Task(task)) }))
        }
    }

    impl crate::AgentExecutor for PushEventExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let working = StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                task_id: ctx.task_id.clone(),
                context_id: ctx.context_id.clone(),
                status: TaskStatus {
                    state: TaskState::Working,
                    message: None,
                    timestamp: None,
                },
                metadata: None,
            });
            let completed = StreamResponse::Task(Task {
                id: ctx.task_id.clone(),
                context_id: ctx.context_id.clone(),
                status: TaskStatus {
                    state: TaskState::Completed,
                    message: ctx.message,
                    timestamp: None,
                },
                artifacts: None,
                history: ctx.stored_task.and_then(|task| task.history),
                metadata: None,
            });

            Box::pin(stream::iter(vec![Ok(working), Ok(completed)]))
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let task = Task {
                id: ctx.task_id.clone(),
                context_id: ctx.context_id.clone(),
                status: TaskStatus {
                    state: TaskState::Canceled,
                    message: None,
                    timestamp: None,
                },
                artifacts: None,
                history: None,
                metadata: None,
            };
            Box::pin(stream::once(async move { Ok(StreamResponse::Task(task)) }))
        }
    }

    impl crate::AgentExecutor for ResumableExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let release = self.release.clone();
            let working_task = Task {
                id: ctx.task_id.clone(),
                context_id: ctx.context_id.clone(),
                status: TaskStatus {
                    state: TaskState::Working,
                    message: None,
                    timestamp: None,
                },
                artifacts: None,
                history: ctx.stored_task.and_then(|task| task.history),
                metadata: None,
            };
            let completed_task = Task {
                id: working_task.id.clone(),
                context_id: working_task.context_id.clone(),
                status: TaskStatus {
                    state: TaskState::Completed,
                    message: None,
                    timestamp: None,
                },
                artifacts: None,
                history: working_task.history.clone(),
                metadata: None,
            };

            Box::pin(stream::unfold(
                (Some(working_task), Some((release, completed_task))),
                |(working_task, completion)| async move {
                    if let Some(task) = working_task {
                        return Some((Ok(StreamResponse::Task(task)), (None, completion)));
                    }

                    if let Some((release, task)) = completion {
                        release.notified().await;
                        return Some((Ok(StreamResponse::Task(task)), (None, None)));
                    }

                    None
                },
            ))
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let task = Task {
                id: ctx.task_id.clone(),
                context_id: ctx.context_id.clone(),
                status: TaskStatus {
                    state: TaskState::Canceled,
                    message: None,
                    timestamp: None,
                },
                artifacts: None,
                history: None,
                metadata: None,
            };
            Box::pin(stream::once(async move { Ok(StreamResponse::Task(task)) }))
        }
    }

    /// Plays the events a test scripts for each call: `execute` gets the
    /// context with the incoming message, `cancel` the one without. A step
    /// can wait on a `Notify` first, so a test orders the executor against
    /// its own calls without sleeping.
    struct ScriptedExecutor<F>(F);

    type Step = (Option<Arc<Notify>>, Result<StreamResponse, A2AError>);

    impl<F> crate::AgentExecutor for ScriptedExecutor<F>
    where
        F: Fn(&ExecutorContext) -> Vec<Step> + Send + Sync + 'static,
    {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            play((self.0)(&ctx))
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            play((self.0)(&ctx))
        }
    }

    fn play(steps: Vec<Step>) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        Box::pin(stream::iter(steps).then(|(gate, event)| async move {
            if let Some(gate) = gate {
                gate.notified().await;
            }
            event
        }))
    }

    fn status_event(
        ctx: &ExecutorContext,
        state: TaskState,
        message: Option<Message>,
    ) -> StreamResponse {
        StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
            task_id: ctx.task_id.clone(),
            context_id: ctx.context_id.clone(),
            status: TaskStatus {
                state,
                message,
                timestamp: None,
            },
            metadata: None,
        })
    }

    /// Mirrors itk's own `tck-multi-turn` ACTS behavior: only ever emits a
    /// `StatusUpdate`, never a full `Task`, so a test against it exercises
    /// exactly the path a real executor that never touches `history` relies
    /// on the server to handle.
    struct MultiTurnExecutor;

    impl crate::AgentExecutor for MultiTurnExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let done = ctx
                .message
                .as_ref()
                .and_then(Message::text)
                .is_some_and(|text| text.trim().eq_ignore_ascii_case("done"));
            let state = if done {
                TaskState::Completed
            } else {
                TaskState::InputRequired
            };
            let update = StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                task_id: ctx.task_id.clone(),
                context_id: ctx.context_id.clone(),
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
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let task = Task {
                id: ctx.task_id.clone(),
                context_id: ctx.context_id.clone(),
                status: TaskStatus {
                    state: TaskState::Canceled,
                    message: None,
                    timestamp: None,
                },
                artifacts: None,
                history: None,
                metadata: None,
            };
            Box::pin(stream::once(async move { Ok(StreamResponse::Task(task)) }))
        }
    }

    /// A `TaskStore` that behaves exactly like `InMemoryTaskStore` except
    /// for `list`, which it drives from the fields below.
    ///
    /// `TaskStore` is public, so nothing obliges a third-party
    /// implementation to bound its own response. Only a decorator can model
    /// that; everything else delegates, so a cap test cannot accidentally
    /// depend on stub behaviour.
    struct PagingTaskStore {
        inner: InMemoryTaskStore,
        count: usize,
        /// `true` models a well-behaved store, bounded by the handler
        /// clamping the request; `false` models one that ignores
        /// `page_size`, bounded only by the handler truncating the response.
        honour_page_size: bool,
        /// The `page_size` the handler actually asked for. Recorded because
        /// the response bound alone cannot distinguish a clamped request
        /// from an unclamped one -- both end up 100 items wide.
        seen_page_size: Arc<AtomicI32>,
        /// Continuation token the store reports, so truncation's handling of
        /// it can be observed.
        next_page_token: String,
    }

    impl PagingTaskStore {
        fn new(count: usize, honour_page_size: bool) -> Self {
            Self {
                inner: InMemoryTaskStore::new(),
                count,
                honour_page_size,
                seen_page_size: Arc::new(AtomicI32::new(-1)),
                next_page_token: String::new(),
            }
        }

        fn with_next_page_token(mut self, token: &str) -> Self {
            self.next_page_token = token.to_string();
            self
        }
    }

    #[async_trait]
    impl TaskStore for PagingTaskStore {
        async fn create(&self, task: Task) -> Result<TaskVersion, A2AError> {
            self.inner.create(task).await
        }

        async fn update(&self, task: Task) -> Result<TaskVersion, A2AError> {
            self.inner.update(task).await
        }

        async fn get(&self, task_id: &str) -> Result<Option<Task>, A2AError> {
            self.inner.get(task_id).await
        }

        async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
            self.inner.begin_cancel(task_id).await
        }

        async fn list(&self, req: &ListTasksRequest) -> Result<ListTasksResponse, A2AError> {
            self.seen_page_size
                .store(req.page_size.unwrap_or(-1), Ordering::SeqCst);
            let served = if self.honour_page_size {
                req.page_size.unwrap_or(i32::MAX).max(0) as usize
            } else {
                self.count
            }
            .min(self.count);
            let tasks = (0..served)
                .map(|i| Task {
                    id: format!("t-{i:04}"),
                    context_id: "c1".into(),
                    status: TaskStatus {
                        state: TaskState::Completed,
                        message: None,
                        timestamp: None,
                    },
                    artifacts: None,
                    history: None,
                    metadata: None,
                })
                .collect::<Vec<_>>();
            let total = tasks.len() as i32;
            Ok(ListTasksResponse {
                tasks,
                next_page_token: self.next_page_token.clone(),
                page_size: total,
                total_size: total,
            })
        }
    }

    /// The push-config equivalent, and the only way to reach the handler's
    /// page cap on that path: `InMemoryPushConfigStore` caps a task at
    /// `MAX_PUSH_CONFIGS_PER_TASK` (50), below the page cap of 100, so
    /// nothing routed through it can make the clamp bind. Everything but
    /// `list` delegates.
    struct PagingPushConfigStore {
        inner: InMemoryPushConfigStore,
        count: usize,
    }

    impl PagingPushConfigStore {
        fn new(count: usize) -> Self {
            Self {
                inner: InMemoryPushConfigStore::new(),
                count,
            }
        }
    }

    #[async_trait]
    impl crate::PushConfigStore for PagingPushConfigStore {
        async fn save(
            &self,
            config: TaskPushNotificationConfig,
        ) -> Result<TaskPushNotificationConfig, A2AError> {
            self.inner.save(config).await
        }

        async fn get(
            &self,
            task_id: &str,
            config_id: &str,
        ) -> Result<TaskPushNotificationConfig, A2AError> {
            self.inner.get(task_id, config_id).await
        }

        async fn list(&self, task_id: &str) -> Result<Vec<TaskPushNotificationConfig>, A2AError> {
            Ok((0..self.count)
                .map(|i| TaskPushNotificationConfig {
                    task_id: task_id.to_string(),
                    url: format!("https://example.com/hook/{i}"),
                    id: Some(format!("cfg-{i:04}")),
                    token: None,
                    authentication: None,
                    tenant: None,
                })
                .collect())
        }

        async fn delete(&self, task_id: &str, config_id: &str) -> Result<(), A2AError> {
            self.inner.delete(task_id, config_id).await
        }

        async fn delete_all(&self, task_id: &str) -> Result<(), A2AError> {
            self.inner.delete_all(task_id).await
        }
    }

    /// How the cancel of an `InputRequiredExecutor` ends.
    enum Cancel {
        Cancels,
        Fails,
        /// Appends to an artifact the task does not have, which the handler
        /// cannot apply to the task.
        SendsAnInapplicableEvent,
    }

    /// Asks for input on the task's first turn and completes on the next;
    /// its cancel reports the task canceled, or ends as asked to.
    struct InputRequiredExecutor {
        cancel: Cancel,
    }

    impl crate::AgentExecutor for InputRequiredExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let state = match ctx.stored_task.as_ref().map(|task| &task.status.state) {
                Some(TaskState::InputRequired) => TaskState::Completed,
                _ => TaskState::InputRequired,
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
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let event = match self.cancel {
                Cancel::Fails => Err(A2AError::internal("cancel failed")),
                Cancel::SendsAnInapplicableEvent => {
                    Ok(StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
                        task_id: ctx.task_id,
                        context_id: ctx.context_id,
                        artifact: Artifact {
                            artifact_id: "missing".into(),
                            name: None,
                            description: None,
                            parts: vec![Part::text("tail")],
                            metadata: None,
                            extensions: None,
                        },
                        append: Some(true),
                        last_chunk: None,
                        metadata: None,
                    }))
                }
                Cancel::Cancels => Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                    task_id: ctx.task_id,
                    context_id: ctx.context_id,
                    status: TaskStatus {
                        state: TaskState::Canceled,
                        message: None,
                        timestamp: None,
                    },
                    metadata: None,
                })),
            };
            Box::pin(stream::once(async move { event }))
        }
    }

    /// Pre-create a task so a message may legitimately reference it: A2A
    /// §3.4.2 forbids client-provided taskIds for *creating* tasks.
    async fn seed_task(handler: &DefaultRequestHandler, task_id: &str, context_id: &str) {
        handler
            .task_store
            .create(Task {
                id: task_id.into(),
                context_id: context_id.into(),
                status: TaskStatus {
                    state: TaskState::Submitted,
                    message: None,
                    timestamp: None,
                },
                artifacts: None,
                history: None,
                metadata: None,
            })
            .await
            .unwrap();
    }

    fn make_handler() -> DefaultRequestHandler {
        DefaultRequestHandler::new(EchoExecutor, InMemoryTaskStore::new())
    }

    fn make_handler_with_push_configs() -> DefaultRequestHandler {
        DefaultRequestHandler::new(EchoExecutor, InMemoryTaskStore::new())
            .with_push_config_store(InMemoryPushConfigStore::new())
    }

    fn make_push_delivery_handler() -> DefaultRequestHandler {
        // URL validation is disabled because the test webhook runs on
        // 127.0.0.1; the default HttpPushSender rejects loopback targets.
        DefaultRequestHandler::new(PushEventExecutor, InMemoryTaskStore::new())
            .with_push_notifications(
                InMemoryPushConfigStore::new(),
                crate::HttpPushSender::new(Some(crate::HttpPushSenderConfig {
                    validate_urls: false,
                    ..Default::default()
                })),
            )
    }

    fn make_resumable_handler() -> (DefaultRequestHandler, Arc<Notify>) {
        let release = Arc::new(Notify::new());
        (
            DefaultRequestHandler::new(
                ResumableExecutor {
                    release: release.clone(),
                },
                InMemoryTaskStore::new(),
            ),
            release,
        )
    }

    fn make_input_required_handler() -> DefaultRequestHandler {
        DefaultRequestHandler::new(
            InputRequiredExecutor {
                cancel: Cancel::Cancels,
            },
            InMemoryTaskStore::new(),
        )
    }

    /// A task whose first turn ended asking for input: stored, but with no
    /// execution registered any more.
    async fn task_awaiting_input(handler: &DefaultRequestHandler) -> Task {
        let response = handler
            .send_message(
                &ServiceParams::new(),
                SendMessageRequest {
                    message: make_message(),
                    configuration: None,
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        let mut task = None;
        if let SendMessageResponse::Task(sent) = response {
            task = Some(sent);
        }
        let task = task.expect("expected a task");
        assert_eq!(task.status.state, TaskState::InputRequired);
        assert!(handler.execution_manager.get(&task.id).await.is_none());
        task
    }

    #[tokio::test]
    async fn an_admission_dropped_while_waiting_leaves_no_entry() {
        let manager = Arc::new(ExecutionManager::default());
        let first = manager.admit("t").await;
        let mut second = Box::pin(manager.admit("t"));
        assert!(futures::poll!(&mut second).is_pending());

        // The lock is handed to the waiter, which is dropped before it runs
        // again.
        drop(first);
        drop(second);

        assert!(manager.admissions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_continuation_holds_its_admission_until_it_is_registered() {
        let handler = Arc::new(make_input_required_handler());
        let task = task_awaiting_input(&handler).await;

        // Registration takes the registry's write lock, held back here.
        let registry = handler.execution_manager.executions.read().await;
        let answer = tokio::spawn({
            let handler = Arc::clone(&handler);
            let req = send_req(Some(&task.id), None);
            async move { handler.send_message(&ServiceParams::new(), req).await }
        });
        // Readers queue behind a waiting writer: the answer is at its
        // registration once a read is no longer granted.
        timeout(Duration::from_secs(5), async {
            while handler.execution_manager.executions.try_read().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the answer did not reach its registration");

        let mut next = Box::pin(handler.execution_manager.admit(&task.id));
        assert!(
            futures::poll!(&mut next).is_pending(),
            "the admission was released before the execution was registered"
        );
        drop(next);
        drop(registry);

        let answered = timeout(Duration::from_secs(5), answer)
            .await
            .expect("the answer did not finish")
            .unwrap()
            .unwrap();
        let mut state = None;
        if let SendMessageResponse::Task(task) = answered {
            state = Some(task.status.state);
        }
        assert_eq!(state, Some(TaskState::Completed));
    }

    fn make_message() -> Message {
        Message::new(Role::User, vec![Part::text("hello")])
    }

    async fn capture_push(
        State(sender): State<mpsc::UnboundedSender<CapturedPush>>,
        headers: HeaderMap,
        body: Bytes,
    ) -> StatusCode {
        let captured = CapturedPush {
            authorization: headers
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .map(ToOwned::to_owned),
            notification_token: headers
                .get("A2A-Notification-Token")
                .and_then(|value| value.to_str().ok())
                .map(ToOwned::to_owned),
            event: serde_json::from_slice(&body).unwrap(),
        };
        sender.send(captured).unwrap();
        StatusCode::ACCEPTED
    }

    async fn start_push_webhook() -> (
        String,
        mpsc::UnboundedReceiver<CapturedPush>,
        oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let app = Router::new()
            .route("/", post(capture_push))
            .with_state(sender);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });

        (format!("http://{address}/"), receiver, shutdown_tx, server)
    }

    async fn next_push(receiver: &mut mpsc::UnboundedReceiver<CapturedPush>) -> CapturedPush {
        timeout(Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn test_client_role_validation_precedes_task_creation_and_execution() {
        for role in [Role::Agent, Role::Unspecified] {
            for streaming in [false, true] {
                let executions = Arc::new(AtomicI32::new(0));
                let handler = DefaultRequestHandler::new(
                    CountingExecutor(executions.clone()),
                    InMemoryTaskStore::new(),
                );
                let mut message = make_message();
                message.role = role.clone();
                let req = SendMessageRequest {
                    message,
                    configuration: None,
                    metadata: None,
                    tenant: None,
                };
                let error = if streaming {
                    match handler
                        .send_streaming_message(&ServiceParams::new(), req)
                        .await
                    {
                        Ok(_) => panic!("invalid role was accepted"),
                        Err(error) => error,
                    }
                } else {
                    handler
                        .send_message(&ServiceParams::new(), req)
                        .await
                        .unwrap_err()
                };
                assert_eq!(error.code, error_code::INVALID_PARAMS);
                let received = match role {
                    Role::Agent => "ROLE_AGENT",
                    Role::Unspecified => "ROLE_UNSPECIFIED",
                    Role::User => "ROLE_USER",
                };
                assert_eq!(
                    error.message,
                    format!(
                        "client messages must have role ROLE_USER, got decoded role {received}"
                    )
                );
                assert_eq!(executions.load(Ordering::SeqCst), 0);
                let tasks = handler
                    .task_store
                    .list(&ListTasksRequest {
                        context_id: None,
                        status: None,
                        page_size: None,
                        page_token: None,
                        history_length: None,
                        status_timestamp_after: None,
                        include_artifacts: None,
                        tenant: None,
                    })
                    .await
                    .unwrap();
                assert!(tasks.tasks.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn test_invalid_client_role_does_not_change_existing_task() {
        for streaming in [false, true] {
            let executions = Arc::new(AtomicI32::new(0));
            let handler = DefaultRequestHandler::new(
                CountingExecutor(executions.clone()),
                InMemoryTaskStore::new(),
            );
            seed_task(&handler, "existing-task", "existing-context").await;
            let before = handler.task_store.get("existing-task").await.unwrap();
            let mut message = make_message();
            message.role = Role::Agent;
            message.task_id = Some("existing-task".into());
            message.context_id = Some("existing-context".into());
            let request = SendMessageRequest {
                message,
                configuration: None,
                metadata: None,
                tenant: None,
            };
            let error = if streaming {
                match handler
                    .send_streaming_message(&ServiceParams::new(), request)
                    .await
                {
                    Ok(_) => panic!("invalid role was accepted"),
                    Err(error) => error,
                }
            } else {
                handler
                    .send_message(&ServiceParams::new(), request)
                    .await
                    .unwrap_err()
            };
            assert_eq!(error.code, error_code::INVALID_PARAMS);
            assert_eq!(
                handler.task_store.get("existing-task").await.unwrap(),
                before
            );
            assert_eq!(executions.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn test_user_role_executes_in_unary_and_streaming_requests() {
        use futures::StreamExt;

        for streaming in [false, true] {
            let executions = Arc::new(AtomicI32::new(0));
            let handler = DefaultRequestHandler::new(
                CountingExecutor(executions.clone()),
                InMemoryTaskStore::new(),
            );
            let request = SendMessageRequest {
                message: make_message(),
                configuration: None,
                metadata: None,
                tenant: None,
            };
            let task = if streaming {
                let mut stream = handler
                    .send_streaming_message(&ServiceParams::new(), request)
                    .await
                    .unwrap();
                match stream.next().await.unwrap().unwrap() {
                    StreamResponse::Task(task) => task,
                    other => panic!("expected task response, got {other:?}"),
                }
            } else {
                match handler
                    .send_message(&ServiceParams::new(), request)
                    .await
                    .unwrap()
                {
                    SendMessageResponse::Task(task) => task,
                    other => panic!("expected task response, got {other:?}"),
                }
            };
            assert_eq!(task.status.state, TaskState::Completed);
            assert_eq!(executions.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn test_role_validation_does_not_block_canceling_existing_task() {
        let executions = Arc::new(AtomicI32::new(0));
        let handler = DefaultRequestHandler::new(
            CountingExecutor(executions.clone()),
            InMemoryTaskStore::new(),
        );
        seed_task(&handler, "pending-task", "pending-context").await;
        let task = handler
            .cancel_task(
                &ServiceParams::new(),
                CancelTaskRequest {
                    id: "pending-task".into(),
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(task.status.state, TaskState::Canceled);
        assert_eq!(executions.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_send_message_creates_task() {
        let handler = make_handler();
        let params = ServiceParams::new();
        let req = SendMessageRequest {
            message: make_message(),
            configuration: None,
            metadata: None,
            tenant: None,
        };
        let result = handler.send_message(&params, req).await.unwrap();
        match result {
            SendMessageResponse::Task(task) => {
                assert_eq!(task.status.state, TaskState::Completed);
            }
            _ => panic!("expected Task response"),
        }
    }

    #[tokio::test]
    async fn test_send_streaming_message() {
        use futures::StreamExt;
        let handler = make_handler();
        let params = ServiceParams::new();
        let req = SendMessageRequest {
            message: make_message(),
            configuration: None,
            metadata: None,
            tenant: None,
        };
        let mut stream = handler.send_streaming_message(&params, req).await.unwrap();
        let event = stream.next().await.unwrap().unwrap();
        assert!(matches!(event, StreamResponse::Task(_)));
    }

    /// DM-SERIAL-001: `save_task`'s backfill only covers what gets persisted
    /// -- a live subscriber receives the broadcast event directly, never a
    /// reload from the store, so the timestamp must also be backfilled on
    /// the event itself before it is published.
    #[tokio::test]
    async fn test_streamed_task_event_has_a_backfilled_timestamp() {
        use futures::StreamExt;
        let handler = make_handler();
        let params = ServiceParams::new();
        let req = SendMessageRequest {
            message: make_message(),
            configuration: None,
            metadata: None,
            tenant: None,
        };
        let mut stream = handler.send_streaming_message(&params, req).await.unwrap();
        let event = stream.next().await.unwrap().unwrap();
        match event {
            StreamResponse::Task(task) => assert!(
                task.status.timestamp.is_some(),
                "a live-streamed task event must carry a backfilled timestamp"
            ),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    /// `ArtifactUpdate` and `Message` carry no status of their own, so the
    /// backfill must leave them alone rather than panic on the missing arm.
    #[test]
    fn test_backfill_status_timestamp_ignores_events_without_a_status() {
        let mut artifact_update = StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
            task_id: "t1".into(),
            context_id: "c1".into(),
            artifact: Artifact {
                artifact_id: "a1".into(),
                name: None,
                description: None,
                parts: vec![Part::text("payload")],
                metadata: None,
                extensions: None,
            },
            append: None,
            last_chunk: None,
            metadata: None,
        });
        let before = artifact_update.clone();
        backfill_status_timestamp(&mut artifact_update);
        assert_eq!(artifact_update, before);

        let mut message = StreamResponse::Message(make_message());
        let before = message.clone();
        backfill_status_timestamp(&mut message);
        assert_eq!(message, before);
    }

    /// DM-SERIAL-001: a status update whose status omits a timestamp must be
    /// backfilled before the task is persisted, so a returned task never
    /// carries a timestamp-less status.
    #[tokio::test]
    async fn test_status_update_backfills_missing_timestamp() {
        let store = InMemoryTaskStore::new();
        store
            .create(Task {
                id: "t-backfill".into(),
                context_id: "ctx".into(),
                status: TaskStatus {
                    state: TaskState::Submitted,
                    message: None,
                    timestamp: Some(chrono::Utc::now()),
                },
                artifacts: None,
                history: None,
                metadata: None,
            })
            .await
            .unwrap();

        let updated = apply_event_to_task(
            &store,
            None,
            &StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                task_id: "t-backfill".into(),
                context_id: "ctx".into(),
                status: TaskStatus {
                    state: TaskState::Working,
                    message: None,
                    timestamp: None,
                },
                metadata: None,
            }),
        )
        .await
        .unwrap()
        .expect("status update yields a task");

        assert_eq!(updated.status.state, TaskState::Working);
        assert!(
            updated.status.timestamp.is_some(),
            "missing status timestamp must be backfilled"
        );
    }

    /// A timestamp supplied by the executor is authoritative and must be kept
    /// verbatim, not overwritten by the backfill.
    #[tokio::test]
    async fn test_status_update_preserves_supplied_timestamp() {
        let store = InMemoryTaskStore::new();
        store
            .create(Task {
                id: "t-preserve".into(),
                context_id: "ctx".into(),
                status: TaskStatus {
                    state: TaskState::Submitted,
                    message: None,
                    timestamp: None,
                },
                artifacts: None,
                history: None,
                metadata: None,
            })
            .await
            .unwrap();

        let supplied = chrono::DateTime::parse_from_rfc3339("2020-01-02T03:04:05Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        let updated = apply_event_to_task(
            &store,
            None,
            &StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                task_id: "t-preserve".into(),
                context_id: "ctx".into(),
                status: TaskStatus {
                    state: TaskState::Working,
                    message: None,
                    timestamp: Some(supplied),
                },
                metadata: None,
            }),
        )
        .await
        .unwrap()
        .expect("status update yields a task");

        assert_eq!(updated.status.timestamp, Some(supplied));
    }

    /// The task-snapshot arm persists through the same `save_task` chokepoint,
    /// so an executor `Task` event whose status omits a timestamp must also be
    /// backfilled (DM-SERIAL-001).
    #[tokio::test]
    async fn test_task_snapshot_backfills_missing_timestamp() {
        let store = InMemoryTaskStore::new();

        let returned = apply_event_to_task(
            &store,
            None,
            &StreamResponse::Task(Task {
                id: "t-snapshot".into(),
                context_id: "ctx".into(),
                status: TaskStatus {
                    state: TaskState::Completed,
                    message: None,
                    timestamp: None,
                },
                artifacts: None,
                history: None,
                metadata: None,
            }),
        )
        .await
        .unwrap()
        .expect("task event yields a task");

        assert!(
            returned.status.timestamp.is_some(),
            "missing status timestamp must be backfilled on the task-snapshot path"
        );
        let persisted = store.get("t-snapshot").await.unwrap().unwrap();
        assert!(
            persisted.status.timestamp.is_some(),
            "the persisted task must carry a timestamp"
        );
    }

    /// A timestamp already present on a task snapshot is authoritative and
    /// must survive the persistence chokepoint unchanged.
    #[tokio::test]
    async fn test_task_snapshot_preserves_supplied_timestamp() {
        let store = InMemoryTaskStore::new();

        let supplied = chrono::DateTime::parse_from_rfc3339("2021-06-07T08:09:10Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        let returned = apply_event_to_task(
            &store,
            None,
            &StreamResponse::Task(Task {
                id: "t-snapshot-kept".into(),
                context_id: "ctx".into(),
                status: TaskStatus {
                    state: TaskState::Completed,
                    message: None,
                    timestamp: Some(supplied),
                },
                artifacts: None,
                history: None,
                metadata: None,
            }),
        )
        .await
        .unwrap()
        .expect("task event yields a task");

        assert_eq!(returned.status.timestamp, Some(supplied));
        let persisted = store.get("t-snapshot-kept").await.unwrap().unwrap();
        assert_eq!(persisted.status.timestamp, Some(supplied));
    }

    #[tokio::test]
    async fn test_stream_disconnect_preserves_execution_for_resubscription() {
        use futures::StreamExt;

        let (handler, release) = make_resumable_handler();
        let params = ServiceParams::new();
        let mut message = make_message();
        message.task_id = Some("t-disconnect".into());
        message.context_id = Some("c-disconnect".into());
        seed_task(&handler, "t-disconnect", "c-disconnect").await;

        let mut stream = handler
            .send_streaming_message(
                &params,
                SendMessageRequest {
                    message,
                    configuration: None,
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();

        let initial = stream.next().await.unwrap().unwrap();
        match initial {
            StreamResponse::Task(task) => assert_eq!(task.status.state, TaskState::Working),
            _ => panic!("expected initial working task"),
        }
        drop(stream);

        let mut resumed = handler
            .subscribe_to_task(
                &params,
                SubscribeToTaskRequest {
                    id: "t-disconnect".into(),
                    tenant: None,
                },
            )
            .await
            .unwrap();

        let snapshot = resumed.next().await.unwrap().unwrap();
        match snapshot {
            StreamResponse::Task(task) => assert_eq!(task.status.state, TaskState::Working),
            _ => panic!("expected working task snapshot"),
        }

        release.notify_waiters();

        let terminal = resumed.next().await.unwrap().unwrap();
        match terminal {
            StreamResponse::Task(task) => {
                assert_eq!(task.status.state, TaskState::Completed)
            }
            _ => panic!("expected terminal task"),
        }
        assert!(resumed.next().await.is_none());
    }

    #[tokio::test]
    async fn test_active_execution_keeps_snapshot_without_subscribers() {
        let task = Task {
            id: "t-buffering".into(),
            context_id: "c-buffering".into(),
            status: TaskStatus {
                state: TaskState::Working,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: None,
            metadata: None,
        };
        let active = ActiveExecution::new(task.clone());

        let event = StreamResponse::Task(task.clone());
        active.publish(Ok(&event), Some(task)).await;

        let (mut receiver, snapshot_task, sequence) = active.resubscribe().await;
        assert_eq!(snapshot_task.unwrap().id, "t-buffering");
        assert_eq!(sequence, 1);
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_active_execution_publishes_errors_to_subscribers() {
        let task = Task {
            id: "t-buffering-error".into(),
            context_id: "c-buffering-error".into(),
            status: TaskStatus {
                state: TaskState::Working,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: None,
            metadata: None,
        };
        let active = ActiveExecution::new(task);
        let mut receiver = active.subscribe();
        let error = A2AError::internal("execution failed");

        active.publish(Err(&error), None).await;

        let event = receiver.recv().await.unwrap();
        assert_eq!(event.sequence, 1);
        assert_eq!(event.result.unwrap_err().code, error.code);
    }

    /// An execution that fails midway leaves its task FAILED with a
    /// sanitized status message; the error itself still reaches the caller.
    #[tokio::test]
    async fn test_execution_error_leaves_the_task_failed() {
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(|ctx: &ExecutorContext| {
                vec![
                    (None, Ok(status_event(ctx, TaskState::Working, None))),
                    (None, Err(A2AError::internal("executor exploded"))),
                ]
            }),
            InMemoryTaskStore::new(),
        );
        let events: Vec<_> = handler
            .send_streaming_message(&ServiceParams::new(), send_request())
            .await
            .unwrap()
            .collect()
            .await;
        assert!(matches!(events.last(), Some(Err(error)) if error.message == "executor exploded"));
        let task_id = task_id_for_event(events[0].as_ref().unwrap())
            .unwrap()
            .to_owned();

        let task = handler
            .get_task(
                &ServiceParams::new(),
                GetTaskRequest {
                    id: task_id,
                    history_length: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(task.status.state, TaskState::Failed);
        assert_eq!(
            task.status.message.as_ref().and_then(Message::text),
            Some("Internal error")
        );
    }

    /// An event the server cannot apply fails the task the same way.
    #[tokio::test]
    async fn test_unappliable_event_leaves_the_task_failed() {
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(|ctx: &ExecutorContext| {
                let append = StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
                    task_id: ctx.task_id.clone(),
                    context_id: ctx.context_id.clone(),
                    artifact: Artifact {
                        artifact_id: "unknown".into(),
                        name: None,
                        description: None,
                        parts: vec![Part::text("more")],
                        metadata: None,
                        extensions: None,
                    },
                    append: Some(true),
                    last_chunk: None,
                    metadata: None,
                });
                vec![(None, Ok(append))]
            }),
            InMemoryTaskStore::new(),
        );
        let error = handler
            .send_message(&ServiceParams::new(), send_request())
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::INVALID_AGENT_RESPONSE);

        let listed = handler
            .list_tasks(
                &ServiceParams::new(),
                ListTasksRequest {
                    context_id: None,
                    status: None,
                    page_size: None,
                    page_token: None,
                    history_length: None,
                    status_timestamp_after: None,
                    include_artifacts: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(listed.tasks[0].status.state, TaskState::Failed);
    }

    /// A push the sender cannot deliver, with `fail_on_error`, fails the task
    /// as well.
    #[tokio::test]
    async fn test_failed_push_leaves_the_task_failed() {
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(|ctx: &ExecutorContext| {
                vec![(None, Ok(status_event(ctx, TaskState::Working, None)))]
            }),
            InMemoryTaskStore::new(),
        )
        .with_push_notifications(
            InMemoryPushConfigStore::new(),
            crate::HttpPushSender::new(Some(crate::HttpPushSenderConfig {
                fail_on_error: true,
                ..Default::default()
            })),
        );
        let mut request = send_request();
        request.configuration = Some(SendMessageConfiguration {
            accepted_output_modes: None,
            // A loopback webhook is refused by the default URL validation.
            task_push_notification_config: Some(TaskPushNotificationConfig {
                url: "http://127.0.0.1:9/callback".into(),
                ..push_config("")
            }),
            history_length: None,
            return_immediately: None,
        });
        handler
            .send_message(&ServiceParams::new(), request)
            .await
            .unwrap_err();

        let listed = handler
            .list_tasks(
                &ServiceParams::new(),
                ListTasksRequest {
                    context_id: None,
                    status: None,
                    page_size: None,
                    page_token: None,
                    history_length: None,
                    status_timestamp_after: None,
                    include_artifacts: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(listed.tasks[0].status.state, TaskState::Failed);
    }

    /// Cancelling a running task leaves it CANCELED: the execution the cancel
    /// stops is not a failure.
    #[tokio::test]
    async fn test_canceled_task_is_not_marked_failed() {
        let gate = Arc::new(Notify::new());
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(move |ctx: &ExecutorContext| {
                if ctx.message.is_some() {
                    vec![
                        (None, Ok(status_event(ctx, TaskState::Working, None))),
                        (
                            Some(gate.clone()),
                            Ok(status_event(ctx, TaskState::Working, None)),
                        ),
                    ]
                } else {
                    vec![(None, Ok(status_event(ctx, TaskState::Canceled, None)))]
                }
            }),
            InMemoryTaskStore::new(),
        );
        let mut request = send_request();
        request.configuration = Some(SendMessageConfiguration {
            accepted_output_modes: None,
            task_push_notification_config: None,
            history_length: None,
            return_immediately: Some(true),
        });
        handler
            .send_message(&ServiceParams::new(), request)
            .await
            .unwrap();
        let task_id = handler
            .list_tasks(
                &ServiceParams::new(),
                ListTasksRequest {
                    context_id: None,
                    status: None,
                    page_size: None,
                    page_token: None,
                    history_length: None,
                    status_timestamp_after: None,
                    include_artifacts: None,
                    tenant: None,
                },
            )
            .await
            .unwrap()
            .tasks[0]
            .id
            .clone();
        let canceled = handler
            .cancel_task(
                &ServiceParams::new(),
                CancelTaskRequest {
                    id: task_id.clone(),
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(canceled.status.state, TaskState::Canceled);

        let stored = handler
            .get_task(
                &ServiceParams::new(),
                GetTaskRequest {
                    id: task_id,
                    history_length: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(stored.status.state, TaskState::Canceled);
    }

    /// The agent's INPUT_REQUIRED question stays in history between the
    /// turn that asked it and the answer.
    #[tokio::test]
    async fn test_continuation_keeps_the_question_in_history() {
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(|ctx: &ExecutorContext| {
                let asked = ctx
                    .message
                    .as_ref()
                    .and_then(Message::text)
                    .is_some_and(|text| text == "ask");
                let event = if asked {
                    let question = Message::new(Role::Agent, vec![Part::text("Which file?")]);
                    status_event(ctx, TaskState::InputRequired, Some(question))
                } else {
                    status_event(ctx, TaskState::Completed, None)
                };
                vec![(None, Ok(event))]
            }),
            InMemoryTaskStore::new(),
        );
        let params = ServiceParams::new();
        let ask = SendMessageRequest {
            message: Message::new(Role::User, vec![Part::text("ask")]),
            ..send_request()
        };
        handler.send_message(&params, ask).await.unwrap();
        let task_id = handler
            .list_tasks(
                &params,
                ListTasksRequest {
                    context_id: None,
                    status: None,
                    page_size: None,
                    page_token: None,
                    history_length: None,
                    status_timestamp_after: None,
                    include_artifacts: None,
                    tenant: None,
                },
            )
            .await
            .unwrap()
            .tasks[0]
            .id
            .clone();
        let answer = SendMessageRequest {
            message: Message {
                task_id: Some(task_id.clone()),
                ..Message::new(Role::User, vec![Part::text("main.rs")])
            },
            ..send_request()
        };
        handler.send_message(&params, answer).await.unwrap();

        let task = handler
            .get_task(
                &params,
                GetTaskRequest {
                    id: task_id,
                    history_length: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        let said: Vec<_> = task
            .history
            .unwrap()
            .iter()
            .map(|message| message.text().unwrap().to_owned())
            .collect();
        assert_eq!(said, ["ask", "Which file?", "main.rs"]);
    }

    /// An agent that asks "Which file?" on "ask" and completes on any other
    /// message. With `in_history`, the question is already in the `history`
    /// of the task snapshot it emits, as an agent that records it itself does.
    fn asking_handler(in_history: bool) -> DefaultRequestHandler {
        DefaultRequestHandler::new(
            ScriptedExecutor(move |ctx: &ExecutorContext| {
                let asked = ctx
                    .message
                    .as_ref()
                    .and_then(Message::text)
                    .is_some_and(|text| text == "ask");
                let event = match (asked, &ctx.message) {
                    (true, Some(ask)) if in_history => {
                        let question = Message::new(Role::Agent, vec![Part::text("Which file?")]);
                        StreamResponse::Task(Task {
                            id: ctx.task_id.clone(),
                            context_id: ctx.context_id.clone(),
                            status: TaskStatus {
                                state: TaskState::InputRequired,
                                message: Some(question.clone()),
                                timestamp: None,
                            },
                            artifacts: None,
                            history: Some(vec![ask.clone(), question]),
                            metadata: None,
                        })
                    }
                    (true, _) => {
                        let question = Message::new(Role::Agent, vec![Part::text("Which file?")]);
                        status_event(ctx, TaskState::InputRequired, Some(question))
                    }
                    (false, _) => status_event(ctx, TaskState::Completed, None),
                };
                vec![(None, Ok(event))]
            }),
            InMemoryTaskStore::new(),
        )
    }

    /// Sends "ask", then "main.rs" to the task it created, and returns the
    /// task's history as text.
    async fn answer_the_question(handler: &DefaultRequestHandler, streaming: bool) -> Vec<String> {
        async fn turn(handler: &DefaultRequestHandler, streaming: bool, message: Message) {
            let params = ServiceParams::new();
            let request = SendMessageRequest {
                message,
                ..send_request()
            };
            if streaming {
                let _: Vec<_> = handler
                    .send_streaming_message(&params, request)
                    .await
                    .unwrap()
                    .collect()
                    .await;
            } else {
                handler.send_message(&params, request).await.unwrap();
            }
        }

        let params = ServiceParams::new();
        turn(
            handler,
            streaming,
            Message::new(Role::User, vec![Part::text("ask")]),
        )
        .await;
        let task_id = handler
            .list_tasks(
                &params,
                ListTasksRequest {
                    context_id: None,
                    status: None,
                    page_size: None,
                    page_token: None,
                    history_length: None,
                    status_timestamp_after: None,
                    include_artifacts: None,
                    tenant: None,
                },
            )
            .await
            .unwrap()
            .tasks[0]
            .id
            .clone();
        let answer = Message {
            task_id: Some(task_id.clone()),
            ..Message::new(Role::User, vec![Part::text("main.rs")])
        };
        turn(handler, streaming, answer).await;
        let task = handler
            .get_task(
                &params,
                GetTaskRequest {
                    id: task_id,
                    history_length: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        task.history
            .unwrap()
            .iter()
            .map(|message| message.text().unwrap().to_owned())
            .collect()
    }

    /// `send_streaming_message` continues a task through the same path.
    #[tokio::test]
    async fn test_streamed_continuation_keeps_the_question_in_history() {
        let said = answer_the_question(&asking_handler(false), true).await;
        assert_eq!(said, ["ask", "Which file?", "main.rs"]);
    }

    /// A question the agent already put in `history` is not added twice.
    #[tokio::test]
    async fn test_continuation_does_not_repeat_a_question_already_in_history() {
        let said = answer_the_question(&asking_handler(true), false).await;
        assert_eq!(said, ["ask", "Which file?", "main.rs"]);
    }

    /// `configuration.historyLength` caps the Task snapshots of a stream as
    /// it caps the task a blocking send returns.
    #[tokio::test]
    async fn test_streamed_task_snapshots_respect_history_length() {
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(|ctx: &ExecutorContext| {
                let history = ["one", "two", "three"]
                    .map(|text| Message::new(Role::User, vec![Part::text(text)]))
                    .to_vec();
                let task = Task {
                    id: ctx.task_id.clone(),
                    context_id: ctx.context_id.clone(),
                    status: TaskStatus {
                        state: TaskState::Completed,
                        message: None,
                        timestamp: None,
                    },
                    artifacts: None,
                    history: Some(history),
                    metadata: None,
                };
                vec![(None, Ok(StreamResponse::Task(task)))]
            }),
            InMemoryTaskStore::new(),
        );
        let request = SendMessageRequest {
            configuration: Some(SendMessageConfiguration {
                accepted_output_modes: None,
                task_push_notification_config: None,
                history_length: Some(1),
                return_immediately: None,
            }),
            ..send_request()
        };
        let events: Vec<_> = handler
            .send_streaming_message(&ServiceParams::new(), request)
            .await
            .unwrap()
            .collect()
            .await;
        assert!(matches!(
            &events[..],
            [Ok(StreamResponse::Task(task))] if task.history.as_ref().map(Vec::len) == Some(1)
        ));
    }

    /// A Message after the task's own events is an invalid agent response,
    /// not the answer (§3.1.2), and the task fails.
    #[tokio::test]
    async fn test_message_after_task_events_is_an_invalid_agent_response() {
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(|ctx: &ExecutorContext| {
                vec![
                    (None, Ok(status_event(ctx, TaskState::Working, None))),
                    (
                        None,
                        Ok(StreamResponse::Message(Message::new(
                            Role::Agent,
                            vec![Part::text("late")],
                        ))),
                    ),
                ]
            }),
            InMemoryTaskStore::new(),
        );
        let error = handler
            .send_message(&ServiceParams::new(), send_request())
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::INVALID_AGENT_RESPONSE);
    }

    /// Nothing may follow a Message that answered the request: the response
    /// stream ends at the Message (§3.1.2), and the later event fails the
    /// task in the store.
    #[tokio::test]
    async fn test_event_after_an_answering_message_fails_the_task_behind_the_closed_stream() {
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(|ctx: &ExecutorContext| {
                vec![
                    (
                        None,
                        Ok(StreamResponse::Message(Message::new(
                            Role::Agent,
                            vec![Part::text("answer")],
                        ))),
                    ),
                    (None, Ok(status_event(ctx, TaskState::Completed, None))),
                ]
            }),
            InMemoryTaskStore::new(),
        );
        let stream = handler
            .send_streaming_message(&ServiceParams::new(), send_request())
            .await
            .unwrap();
        let events = within(stream.collect::<Vec<_>>()).await;
        assert!(
            matches!(&events[..], [Ok(StreamResponse::Message(_))]),
            "{events:?}"
        );

        let task_id = only_task_id(&handler).await;
        timeout(Duration::from_secs(5), async {
            while handler.execution_manager.get(&task_id).await.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let task = handler
            .get_task(
                &ServiceParams::new(),
                GetTaskRequest {
                    id: task_id,
                    history_length: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(task.status.state, TaskState::Failed);
    }

    /// The id of the one task the handler stores.
    async fn only_task_id(handler: &DefaultRequestHandler) -> TaskId {
        let listed = handler
            .list_tasks(
                &ServiceParams::new(),
                ListTasksRequest {
                    context_id: None,
                    status: None,
                    page_size: None,
                    page_token: None,
                    history_length: None,
                    status_timestamp_after: None,
                    include_artifacts: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(listed.tasks.len(), 1);
        listed.tasks[0].id.clone()
    }

    /// An event after an answering Message is classified at the execution
    /// layer as an invalid agent response, before any response stream.
    #[tokio::test]
    async fn test_event_after_an_answering_message_is_published_as_an_invalid_agent_response() {
        let late = Arc::new(Notify::new());
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor({
                let late = late.clone();
                move |ctx: &ExecutorContext| {
                    let message = Message::new(Role::Agent, vec![Part::text("answer")]);
                    vec![
                        (None, Ok(StreamResponse::Message(message))),
                        (
                            Some(late.clone()),
                            Ok(status_event(ctx, TaskState::Completed, None)),
                        ),
                    ]
                }
            }),
            InMemoryTaskStore::new(),
        );
        let _stream = handler
            .send_streaming_message(&ServiceParams::new(), send_request())
            .await
            .unwrap();
        let task_id = only_task_id(&handler).await;
        // The execution waits for `late`, so it is still registered.
        let mut events = handler
            .execution_manager
            .get(&task_id)
            .await
            .expect("the execution waits for its late event")
            .subscribe();
        late.notify_one();
        let result = within(async {
            loop {
                match events.recv().await.unwrap().result {
                    Ok(StreamResponse::Message(_)) => continue,
                    other => break other,
                }
            }
        })
        .await;
        assert!(
            matches!(&result, Err(error) if error.code == error_code::INVALID_AGENT_RESPONSE),
            "{result:?}"
        );
    }

    /// Bounds a wait of a test, so a stream that stays open fails it.
    async fn within<T>(future: impl Future<Output = T>) -> T {
        timeout(Duration::from_secs(5), future)
            .await
            .expect("timed out")
    }

    /// The gates of `cancel_race_handler`'s executor.
    #[derive(Default)]
    struct CancelRace {
        /// Releases the Message that answers any message but "ask".
        answer: Arc<Notify>,
        /// Notified when the cancel calls the executor: CANCELED is then
        /// committed and the cancel holds the execution.
        canceling: Arc<Notify>,
        /// Releases the cancel's CANCELED status.
        cancel_ends: Arc<Notify>,
    }

    /// An executor that leaves the task awaiting input on "ask", answers any
    /// other message with a Message, and is canceled with CANCELED, each
    /// step behind the gates of the returned `CancelRace`.
    fn cancel_race_handler() -> (Arc<DefaultRequestHandler>, CancelRace) {
        let race = CancelRace::default();
        let (answer, canceling, cancel_ends) = (
            race.answer.clone(),
            race.canceling.clone(),
            race.cancel_ends.clone(),
        );
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(move |ctx: &ExecutorContext| match &ctx.message {
                Some(message) if message.text() == Some("ask") => {
                    vec![(None, Ok(status_event(ctx, TaskState::InputRequired, None)))]
                }
                Some(_) => {
                    let message = Message::new(Role::Agent, vec![Part::text("answer")]);
                    vec![(Some(answer.clone()), Ok(StreamResponse::Message(message)))]
                }
                None => {
                    canceling.notify_one();
                    vec![(
                        Some(cancel_ends.clone()),
                        Ok(status_event(ctx, TaskState::Canceled, None)),
                    )]
                }
            }),
            InMemoryTaskStore::new(),
        );
        (Arc::new(handler), race)
    }

    fn start_cancel(
        handler: &Arc<DefaultRequestHandler>,
        task_id: &str,
    ) -> tokio::task::JoinHandle<Result<Task, A2AError>> {
        let handler = Arc::clone(handler);
        let request = CancelTaskRequest {
            id: task_id.into(),
            metadata: None,
            tenant: None,
        };
        tokio::spawn(async move { handler.cancel_task(&ServiceParams::new(), request).await })
    }

    /// Releases a cancel `start_cancel` started and checks its own answer.
    async fn finish_cancel(
        race: &CancelRace,
        cancel: tokio::task::JoinHandle<Result<Task, A2AError>>,
    ) {
        race.cancel_ends.notify_one();
        let canceled = within(cancel).await.unwrap().unwrap();
        assert_eq!(canceled.status.state, TaskState::Canceled);
    }

    /// §3.1.2: a Message answer is "exactly one Message object and then close
    /// immediately", also while a cancel of the request's task waits for the
    /// executor: the stream closes before the cancel ends, its CANCELED
    /// status never follows the Message, and the cancel itself succeeds.
    #[tokio::test]
    async fn test_message_answer_ends_the_stream_before_a_pending_cancel() {
        let (handler, race) = cancel_race_handler();
        let mut stream = handler
            .send_streaming_message(&ServiceParams::new(), send_request())
            .await
            .unwrap();
        let task_id = only_task_id(&handler).await;
        let cancel = start_cancel(&handler, &task_id);
        within(race.canceling.notified()).await;
        race.answer.notify_one();

        assert!(matches!(
            within(stream.next()).await,
            Some(Ok(StreamResponse::Message(_)))
        ));
        assert!(within(stream.next()).await.is_none());
        assert!(!cancel.is_finished(), "the cancel is still pending");
        finish_cancel(&race, cancel).await;
    }

    /// A subscription attached to the running execution ends at its Message
    /// too, while the cancel is pending.
    #[tokio::test]
    async fn test_message_answer_ends_an_attached_subscription_before_a_pending_cancel() {
        let (handler, race) = cancel_race_handler();
        let _stream = handler
            .send_streaming_message(&ServiceParams::new(), send_request())
            .await
            .unwrap();
        let task_id = only_task_id(&handler).await;
        let subscription = handler
            .subscribe_to_task(
                &ServiceParams::new(),
                SubscribeToTaskRequest {
                    id: task_id.clone(),
                    tenant: None,
                },
            )
            .await
            .unwrap();
        let cancel = start_cancel(&handler, &task_id);
        within(race.canceling.notified()).await;
        race.answer.notify_one();

        let items = within(subscription.collect::<Vec<_>>()).await;
        assert!(
            matches!(
                &items[..],
                [Ok(StreamResponse::Task(task)), Ok(StreamResponse::Message(_))]
                    if task.status.state == TaskState::Submitted
            ),
            "{items:?}"
        );
        assert!(!cancel.is_finished(), "the cancel is still pending");
        finish_cancel(&race, cancel).await;
    }

    /// A subscription waiting for a task's next turn follows that turn to its
    /// Message and ends there, while the cancel is pending.
    #[tokio::test]
    async fn test_message_answer_ends_a_waiting_subscription_before_a_pending_cancel() {
        let (handler, race) = cancel_race_handler();
        let params = ServiceParams::new();
        let ask = SendMessageRequest {
            message: Message::new(Role::User, vec![Part::text("ask")]),
            ..send_request()
        };
        let SendMessageResponse::Task(task) = handler.send_message(&params, ask).await.unwrap()
        else {
            panic!("expected a task awaiting input");
        };
        assert_eq!(task.status.state, TaskState::InputRequired);
        let subscription = handler
            .subscribe_to_task(
                &params,
                SubscribeToTaskRequest {
                    id: task.id.clone(),
                    tenant: None,
                },
            )
            .await
            .unwrap();

        let follow_up = SendMessageRequest {
            message: Message {
                task_id: Some(task.id.clone()),
                ..Message::new(Role::User, vec![Part::text("go")])
            },
            ..send_request()
        };
        let _stream = handler
            .send_streaming_message(&params, follow_up)
            .await
            .unwrap();
        let cancel = start_cancel(&handler, &task.id);
        within(race.canceling.notified()).await;
        race.answer.notify_one();

        // The stored task, the task as the turn found it, then the answer.
        let items = within(subscription.collect::<Vec<_>>()).await;
        assert!(
            matches!(
                &items[..],
                [
                    Ok(StreamResponse::Task(stored)),
                    Ok(StreamResponse::Task(found)),
                    Ok(StreamResponse::Message(_)),
                ] if stored.status.state == TaskState::InputRequired
                    && found.status.state == TaskState::InputRequired
            ),
            "{items:?}"
        );
        assert!(!cancel.is_finished(), "the cancel is still pending");
        finish_cancel(&race, cancel).await;
    }

    /// The payload of a stream item of the given variant; any other variant fails the test.
    macro_rules! item {
        ($item:expr, $variant:ident) => {
            match $item {
                StreamResponse::$variant(payload) => payload,
                other => panic!("expected {}, got {other:?}", stringify!($variant)),
            }
        };
    }

    /// The items of a streaming send's response, none of them an error,
    /// collected within a bound so a stream that never closes fails.
    async fn streamed(
        handler: &DefaultRequestHandler,
        request: SendMessageRequest,
    ) -> Vec<StreamResponse> {
        let stream = handler
            .send_streaming_message(&ServiceParams::new(), request)
            .await
            .unwrap();
        timeout(
            Duration::from_secs(5),
            stream.map(Result::unwrap).collect::<Vec<_>>(),
        )
        .await
        .expect("the response stream must close")
    }

    async fn stored_task(handler: &DefaultRequestHandler, id: &str) -> Task {
        handler
            .get_task(
                &ServiceParams::new(),
                GetTaskRequest {
                    id: id.into(),
                    history_length: None,
                    tenant: None,
                },
            )
            .await
            .unwrap()
    }

    fn artifact_event(ctx: &ExecutorContext, text: &str, append: Option<bool>) -> StreamResponse {
        StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
            task_id: ctx.task_id.clone(),
            context_id: ctx.context_id.clone(),
            artifact: Artifact {
                artifact_id: "a-1".into(),
                name: None,
                description: None,
                parts: vec![Part::text(text)],
                metadata: None,
                extensions: None,
            },
            append,
            last_chunk: None,
            metadata: None,
        })
    }

    fn status_first_handler() -> DefaultRequestHandler {
        DefaultRequestHandler::new(
            ScriptedExecutor(|ctx: &ExecutorContext| {
                vec![
                    (None, Ok(status_event(ctx, TaskState::Working, None))),
                    (None, Ok(status_event(ctx, TaskState::Completed, None))),
                ]
            }),
            InMemoryTaskStore::new(),
        )
    }

    /// §3.1.2: the stream "MUST begin with the Task object", also when the
    /// executor opens the task with a status update.
    #[tokio::test]
    async fn test_status_first_stream_begins_with_the_task() {
        let handler = status_first_handler();
        let events = streamed(&handler, send_request()).await;
        assert!(
            matches!(
                &events[..],
                [
                    StreamResponse::Task(_),
                    StreamResponse::StatusUpdate(_),
                    StreamResponse::StatusUpdate(_)
                ]
            ),
            "expected Task, Working, Completed: {events:?}"
        );
        let task = item!(&events[0], Task);
        let working = item!(&events[1], StatusUpdate);
        let completed = item!(&events[2], StatusUpdate);
        assert_eq!(task.status.state, TaskState::Submitted);
        assert_eq!(task.id, working.task_id);
        assert_eq!(task.context_id, working.context_id);
        assert_eq!(
            task.history.as_ref().and_then(|history| history[0].text()),
            Some("hi")
        );
        assert_eq!(working.status.state, TaskState::Working);
        assert_eq!(completed.status.state, TaskState::Completed);

        // The Task item is a stream item only: the store holds the turn's end.
        let stored = stored_task(&handler, &task.id).await;
        assert_eq!(stored.status.state, TaskState::Completed);
        assert_eq!(stored.history.as_ref().map(Vec::len), Some(1));
    }

    /// The Task item the server inserts obeys `configuration.historyLength`
    /// like any other Task of the stream.
    #[tokio::test]
    async fn test_inserted_task_respects_history_length() {
        let request = SendMessageRequest {
            configuration: Some(SendMessageConfiguration {
                accepted_output_modes: None,
                task_push_notification_config: None,
                history_length: Some(0),
                return_immediately: None,
            }),
            ..send_request()
        };
        let events = streamed(&status_first_handler(), request).await;
        assert!(
            matches!(
                &events[..],
                [StreamResponse::Task(task), _, _]
                    if task.history.as_ref().is_none_or(Vec::is_empty)
            ),
            "{events:?}"
        );
    }

    /// An artifact and its append delta follow the Task object, which does
    /// not hold the artifact yet: the client applies each part once.
    #[tokio::test]
    async fn test_artifact_first_stream_begins_with_the_task_without_the_artifact() {
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(|ctx: &ExecutorContext| {
                vec![
                    (None, Ok(artifact_event(ctx, "one", None))),
                    (None, Ok(artifact_event(ctx, "two", Some(true)))),
                    (None, Ok(status_event(ctx, TaskState::Completed, None))),
                ]
            }),
            InMemoryTaskStore::new(),
        );
        let events = streamed(&handler, send_request()).await;
        assert!(
            matches!(
                &events[..],
                [
                    StreamResponse::Task(_),
                    StreamResponse::ArtifactUpdate(_),
                    StreamResponse::ArtifactUpdate(_),
                    StreamResponse::StatusUpdate(_)
                ]
            ),
            "expected Task, artifact, append, Completed: {events:?}"
        );
        let task = item!(&events[0], Task);
        let first = item!(&events[1], ArtifactUpdate);
        let delta = item!(&events[2], ArtifactUpdate);
        let completed = item!(&events[3], StatusUpdate);
        assert_eq!(task.status.state, TaskState::Submitted);
        assert!(
            task.artifacts.is_none(),
            "the artifact must not arrive twice"
        );
        assert_eq!(first.append, None);
        assert_eq!(delta.append, Some(true));
        assert_eq!(completed.status.state, TaskState::Completed);

        let stored = stored_task(&handler, &task.id).await;
        let artifacts = stored.artifacts.unwrap();
        let texts: Vec<_> = artifacts[0]
            .parts
            .iter()
            .filter_map(Part::as_text)
            .collect();
        assert_eq!((artifacts.len(), texts), (1, vec!["one", "two"]));
    }

    /// A Task the executor emits first opens the stream itself; none is added.
    #[tokio::test]
    async fn test_task_first_stream_is_unchanged() {
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(|ctx: &ExecutorContext| {
                let working = StreamResponse::Task(Task {
                    id: ctx.task_id.clone(),
                    context_id: ctx.context_id.clone(),
                    status: TaskStatus {
                        state: TaskState::Working,
                        message: None,
                        timestamp: None,
                    },
                    artifacts: None,
                    history: None,
                    metadata: None,
                });
                vec![
                    (None, Ok(working)),
                    (None, Ok(status_event(ctx, TaskState::Completed, None))),
                ]
            }),
            InMemoryTaskStore::new(),
        );
        let events = streamed(&handler, send_request()).await;
        assert!(
            matches!(
                &events[..],
                [StreamResponse::Task(task), StreamResponse::StatusUpdate(_)]
                    if task.status.state == TaskState::Working
            ),
            "{events:?}"
        );
    }

    /// §3.1.2: a Message answer is the whole stream; no Task precedes it.
    #[tokio::test]
    async fn test_message_first_stream_is_unchanged() {
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(|_ctx: &ExecutorContext| {
                vec![(
                    None,
                    Ok(StreamResponse::Message(Message::new(
                        Role::Agent,
                        vec![Part::text("answer")],
                    ))),
                )]
            }),
            InMemoryTaskStore::new(),
        );
        let events = streamed(&handler, send_request()).await;
        assert!(
            matches!(&events[..], [StreamResponse::Message(_)]),
            "{events:?}"
        );
    }

    /// A continuation's stream begins with the Task as well: S:187 binds
    /// the stream of every request. The Task is the one the turn started
    /// from, with the new message in its history, before the turn's update.
    #[tokio::test]
    async fn test_continuation_stream_begins_with_the_task() {
        let handler = DefaultRequestHandler::new(MultiTurnExecutor, InMemoryTaskStore::new());
        let first = streamed(&handler, send_request()).await;
        assert!(
            matches!(
                &first[..],
                [StreamResponse::Task(_), StreamResponse::StatusUpdate(_)]
            ),
            "expected Task, InputRequired: {first:?}"
        );
        let task = item!(&first[0], Task);
        let asked = item!(&first[1], StatusUpdate);
        assert_eq!(asked.status.state, TaskState::InputRequired);

        let answer = SendMessageRequest {
            message: Message {
                task_id: Some(task.id.clone()),
                ..Message::new(Role::User, vec![Part::text("done")])
            },
            ..send_request()
        };
        let second = streamed(&handler, answer).await;
        assert!(
            matches!(
                &second[..],
                [StreamResponse::Task(_), StreamResponse::StatusUpdate(_)]
            ),
            "expected Task, Completed: {second:?}"
        );
        let found = item!(&second[0], Task);
        let done = item!(&second[1], StatusUpdate);
        assert_eq!(found.id, task.id);
        assert_eq!(found.status.state, TaskState::InputRequired);
        let said: Vec<_> = found
            .history
            .iter()
            .flatten()
            .filter_map(Message::text)
            .collect();
        assert_eq!(said, ["hi", "done"]);
        assert_eq!(done.status.state, TaskState::Completed);
        assert_eq!(
            stored_task(&handler, &task.id).await.status.state,
            TaskState::Completed
        );
    }

    #[tokio::test]
    async fn test_active_execution_drops_errors_without_subscribers() {
        let task = Task {
            id: "t-error-no-sub".into(),
            context_id: "c-error-no-sub".into(),
            status: TaskStatus {
                state: TaskState::Working,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: None,
            metadata: None,
        };
        let active = ActiveExecution::new(task.clone());
        let error = A2AError::internal("execution failed");

        // Publish error without any subscribers
        active.publish(Err(&error), Some(task.clone())).await;

        // Resubscribe to verify snapshot was updated but no event was buffered
        let (mut receiver, snapshot_task, sequence) = active.resubscribe().await;
        assert_eq!(snapshot_task.unwrap().id, "t-error-no-sub");
        assert_eq!(sequence, 1);
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_active_execution_publishes_events_with_snapshot_updates() {
        let initial_task = Task {
            id: "t-snapshot-update".into(),
            context_id: "c-snapshot-update".into(),
            status: TaskStatus {
                state: TaskState::Working,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: None,
            metadata: None,
        };
        let active = ActiveExecution::new(initial_task.clone());
        let mut receiver = active.subscribe();

        let updated_task = Task {
            id: "t-snapshot-update".into(),
            context_id: "c-snapshot-update".into(),
            status: TaskStatus {
                state: TaskState::Working,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: None,
            metadata: None,
        };

        let event = StreamResponse::Task(updated_task.clone());
        active.publish(Ok(&event), Some(updated_task.clone())).await;

        // Verify event was published to subscriber
        let published = receiver.recv().await.unwrap();
        assert_eq!(published.sequence, 1);
        match published.result {
            Ok(StreamResponse::Task(task)) => {
                assert_eq!(task.id, "t-snapshot-update");
            }
            _ => panic!("expected Ok(Task) event"),
        }

        // Verify snapshot was updated
        let (_, snapshot_task, sequence) = active.resubscribe().await;
        assert_eq!(snapshot_task.unwrap().id, "t-snapshot-update");
        assert_eq!(sequence, 1);
    }

    #[tokio::test]
    async fn test_active_execution_broadcasts_to_multiple_subscribers() {
        let task = Task {
            id: "t-multi-sub".into(),
            context_id: "c-multi-sub".into(),
            status: TaskStatus {
                state: TaskState::Working,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: None,
            metadata: None,
        };
        let active = ActiveExecution::new(task.clone());

        // Create two subscribers
        let mut sub1 = active.subscribe();
        let mut sub2 = active.subscribe();

        let event = StreamResponse::Task(task);
        active.publish(Ok(&event), None).await;

        // Both subscribers should receive the same event
        let evt1 = sub1.recv().await.unwrap();
        let evt2 = sub2.recv().await.unwrap();

        assert_eq!(evt1.sequence, 1);
        assert_eq!(evt2.sequence, 1);
        assert!(matches!(evt1.result, Ok(StreamResponse::Task(_))));
        assert!(matches!(evt2.result, Ok(StreamResponse::Task(_))));
    }

    #[tokio::test]
    async fn test_get_task_not_found() {
        let handler = make_handler();
        let params = ServiceParams::new();
        let req = GetTaskRequest {
            id: "nonexistent".into(),
            history_length: None,
            tenant: None,
        };
        let result = handler.get_task(&params, req).await;
        assert!(result.is_err());
    }

    // A2A §3.4.2 / §3.4.3: taskId and contextId rules on send_message (#248).

    fn send_req(task_id: Option<&str>, context_id: Option<&str>) -> SendMessageRequest {
        let mut msg = make_message();
        msg.task_id = task_id.map(Into::into);
        msg.context_id = context_id.map(Into::into);
        SendMessageRequest {
            message: msg,
            configuration: None,
            metadata: None,
            tenant: None,
        }
    }

    #[tokio::test]
    async fn test_send_message_rejects_unsupported_content_type() {
        install_crypto_provider();
        let handler = make_handler().with_default_input_modes(vec!["text/plain".into()]);
        let mut req = send_req(None, None);
        req.message.parts = vec![
            Part::data(serde_json::json!({"value": "unsupported"}))
                .with_media_type("application/x-unsupported-type-12345"),
        ];
        let err = handler
            .send_message(&ServiceParams::new(), req)
            .await
            .expect_err("an undeclared content type must be rejected");
        assert_eq!(err.code, error_code::CONTENT_TYPE_NOT_SUPPORTED);
    }

    #[tokio::test]
    async fn test_send_message_accepts_a_declared_content_type() {
        install_crypto_provider();
        let handler = make_handler().with_default_input_modes(vec!["text/plain".into()]);
        let mut req = send_req(None, None);
        req.message.parts = vec![Part::text("hello").with_media_type("text/plain")];
        handler
            .send_message(&ServiceParams::new(), req)
            .await
            .expect("a declared content type must be accepted");
    }

    #[tokio::test]
    async fn test_send_message_allows_any_content_type_when_none_declared() {
        install_crypto_provider();
        let handler = make_handler();
        let mut req = send_req(None, None);
        req.message.parts = vec![
            Part::data(serde_json::json!({"value": "x"})).with_media_type("application/x-anything"),
        ];
        handler
            .send_message(&ServiceParams::new(), req)
            .await
            .expect("no declared modes means no restriction");
    }

    #[tokio::test]
    async fn test_send_message_unknown_task_id_is_not_found() {
        install_crypto_provider();
        let handler = make_handler();
        // §3.4.2: a client-provided taskId MUST reference an existing task, and
        // MUST NOT create one. Silently minting a task here is what let a
        // mistyped or replayed id start a fresh conversation.
        let err = handler
            .send_message(&ServiceParams::new(), send_req(Some("t-absent"), None))
            .await
            .expect_err("an unknown taskId must not create a task");
        assert_eq!(err.code, error_code::TASK_NOT_FOUND);
        assert!(
            handler.task_store.get("t-absent").await.unwrap().is_none(),
            "the rejected id must not have been created"
        );
    }

    #[tokio::test]
    async fn test_send_message_to_terminal_task_is_rejected() {
        install_crypto_provider();
        let handler = make_handler();
        handler
            .task_store
            .create(Task {
                id: "t-done".into(),
                context_id: "c-done".into(),
                status: TaskStatus {
                    state: TaskState::Completed,
                    message: None,
                    timestamp: None,
                },
                artifacts: None,
                history: None,
                metadata: None,
            })
            .await
            .unwrap();
        let err = handler
            .send_message(&ServiceParams::new(), send_req(Some("t-done"), None))
            .await
            .expect_err("a follow-up to a terminal task must not be accepted");
        assert_eq!(err.code, error_code::UNSUPPORTED_OPERATION);
    }

    #[tokio::test]
    async fn test_send_message_mismatched_context_id_is_rejected() {
        install_crypto_provider();
        let handler = make_handler();
        seed_task(&handler, "t-ctx", "c-real").await;
        // §3.4.3: previously the stored contextId silently won, so a client
        // addressing the wrong conversation was never told.
        let err = handler
            .send_message(
                &ServiceParams::new(),
                send_req(Some("t-ctx"), Some("c-wrong")),
            )
            .await
            .expect_err("a mismatching contextId must be rejected");
        assert_eq!(err.code, error_code::INVALID_PARAMS);
        assert!(
            err.message.contains("c-wrong"),
            "error names the bad id: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn test_send_message_matching_context_id_is_accepted() {
        install_crypto_provider();
        let handler = make_handler();
        seed_task(&handler, "t-ok", "c-ok").await;
        handler
            .send_message(&ServiceParams::new(), send_req(Some("t-ok"), Some("c-ok")))
            .await
            .expect("a matching pair must be accepted");
    }

    #[tokio::test]
    async fn test_send_message_accumulates_history_across_turns() {
        // ACTS CORE-HIST-005/006: a multi-turn conversation's history must
        // include every turn's message, not just the one that created the
        // task. MultiTurnExecutor only ever emits a StatusUpdate, so this
        // exercises prepare_task_for_execution's continuation path exactly
        // as a real executor (which never touches history itself) does.
        install_crypto_provider();
        let handler = DefaultRequestHandler::new(MultiTurnExecutor, InMemoryTaskStore::new());

        let mut turn1 = make_message();
        turn1.parts = vec![Part::text("turn one")];
        let resp1 = handler
            .send_message(
                &ServiceParams::new(),
                SendMessageRequest {
                    message: turn1,
                    configuration: None,
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        let task_id = match resp1 {
            SendMessageResponse::Task(t) => t.id,
            SendMessageResponse::Message(_) => panic!("expected a task"),
        };

        for text in ["turn two", "done"] {
            let mut turn = make_message();
            turn.task_id = Some(task_id.clone());
            turn.parts = vec![Part::text(text)];
            handler
                .send_message(
                    &ServiceParams::new(),
                    SendMessageRequest {
                        message: turn,
                        configuration: None,
                        metadata: None,
                        tenant: None,
                    },
                )
                .await
                .unwrap();
        }

        let task = handler.task_store.get(&task_id).await.unwrap().unwrap();
        let history = task.history.expect("history must accumulate across turns");
        let texts: Vec<_> = history.iter().map(|m| m.text()).collect();
        assert_eq!(
            texts,
            vec![Some("turn one"), Some("turn two"), Some("done")]
        );
    }

    #[tokio::test]
    async fn test_send_message_applies_configuration_history_length_to_its_own_response() {
        // ACTS CORE-HIST-003: configuration.historyLength must govern
        // SendMessage's own inline task the same way history_length governs
        // a later GetTask, rather than always including the just-sent
        // message regardless of what was asked for.
        install_crypto_provider();
        let handler = DefaultRequestHandler::new(MultiTurnExecutor, InMemoryTaskStore::new());
        let mut message = make_message();
        message.parts = vec![Part::text("done")];
        let resp = handler
            .send_message(
                &ServiceParams::new(),
                SendMessageRequest {
                    message,
                    configuration: Some(SendMessageConfiguration {
                        accepted_output_modes: None,
                        task_push_notification_config: None,
                        history_length: Some(0),
                        return_immediately: None,
                    }),
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        let task = match resp {
            SendMessageResponse::Task(t) => t,
            SendMessageResponse::Message(_) => panic!("expected a task"),
        };
        assert!(
            task.history.is_none_or(|h| h.is_empty()),
            "historyLength=0 must clear history on SendMessage's own response"
        );
    }

    #[tokio::test]
    async fn test_send_message_infers_context_id_from_the_task() {
        install_crypto_provider();
        let handler = make_handler();
        seed_task(&handler, "t-infer", "c-infer").await;
        // §3.4.3: contextId MUST be inferred when only taskId is given.
        handler
            .send_message(&ServiceParams::new(), send_req(Some("t-infer"), None))
            .await
            .unwrap();
        let task = handler.task_store.get("t-infer").await.unwrap().unwrap();
        assert_eq!(task.context_id, "c-infer");
    }

    #[tokio::test]
    async fn test_send_message_without_task_id_still_creates_one() {
        install_crypto_provider();
        let handler = make_handler();
        // The server generates the id. A contextId alone is allowed and starts
        // a new task within that conversation.
        let resp = handler
            .send_message(&ServiceParams::new(), send_req(None, Some("c-new")))
            .await
            .expect("a message with no taskId must still create a task");
        let _ = resp;
        let listed = handler
            .task_store
            .list(&ListTasksRequest {
                context_id: Some("c-new".into()),
                status: None,
                page_size: None,
                page_token: None,
                history_length: None,
                include_artifacts: None,
                status_timestamp_after: None,
                tenant: None,
            })
            .await
            .unwrap();
        assert_eq!(listed.tasks.len(), 1);
        assert_eq!(listed.tasks[0].context_id, "c-new");
    }

    #[tokio::test]
    async fn test_get_task_after_send() {
        let handler = make_handler();
        let params = ServiceParams::new();
        let mut msg = make_message();
        msg.task_id = Some("t1".into());
        msg.context_id = Some("c1".into());
        seed_task(&handler, "t1", "c1").await;
        let req = SendMessageRequest {
            message: msg,
            configuration: None,
            metadata: None,
            tenant: None,
        };
        handler.send_message(&params, req).await.unwrap();
        let task = handler
            .get_task(
                &params,
                GetTaskRequest {
                    id: "t1".into(),
                    history_length: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(task.id, "t1");
    }

    #[tokio::test]
    async fn test_list_tasks() {
        let handler = make_handler();
        let params = ServiceParams::new();
        let req = ListTasksRequest {
            context_id: None,
            status: None,
            page_size: None,
            page_token: None,
            history_length: None,
            status_timestamp_after: None,
            include_artifacts: None,
            tenant: None,
        };
        let resp = handler.list_tasks(&params, req).await.unwrap();
        assert!(resp.tasks.is_empty());
    }

    /// ListTasks omits artifacts unless `includeArtifacts` is true (§3.1.4).
    #[tokio::test]
    async fn test_list_tasks_includes_artifacts_only_on_request() {
        let store = InMemoryTaskStore::new();
        store
            .create(Task {
                id: "t-artifact".into(),
                context_id: "ctx".into(),
                status: TaskStatus {
                    state: TaskState::Completed,
                    message: None,
                    timestamp: Some(chrono::Utc::now()),
                },
                artifacts: Some(vec![Artifact {
                    artifact_id: "a1".into(),
                    name: None,
                    description: None,
                    parts: vec![Part::text("result")],
                    metadata: None,
                    extensions: None,
                }]),
                history: None,
                metadata: None,
            })
            .await
            .unwrap();
        let handler = DefaultRequestHandler::new(EchoExecutor, store);
        let params = ServiceParams::new();
        for (include_artifacts, expected) in
            [(None, false), (Some(false), false), (Some(true), true)]
        {
            let resp = handler
                .list_tasks(
                    &params,
                    ListTasksRequest {
                        context_id: None,
                        status: None,
                        page_size: None,
                        page_token: None,
                        history_length: None,
                        status_timestamp_after: None,
                        include_artifacts,
                        tenant: None,
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                resp.tasks[0].artifacts.is_some(),
                expected,
                "include_artifacts={include_artifacts:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_cancel_task_not_found() {
        let handler = make_handler();
        let params = ServiceParams::new();
        let req = CancelTaskRequest {
            id: "nonexistent".into(),
            metadata: None,
            tenant: None,
        };
        let result = handler.cancel_task(&params, req).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_cancel_task_working() {
        let handler = make_handler();
        let params = ServiceParams::new();
        // First create a task via the store directly
        let task = Task {
            id: "t2".into(),
            context_id: "c2".into(),
            status: TaskStatus {
                state: TaskState::Working,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: None,
            metadata: None,
        };
        handler.task_store.create(task).await.unwrap();
        let req = CancelTaskRequest {
            id: "t2".into(),
            metadata: None,
            tenant: None,
        };
        let result = handler.cancel_task(&params, req).await.unwrap();
        assert_eq!(result.status.state, TaskState::Canceled);
    }

    #[tokio::test]
    async fn test_cancel_task_concurrent_both_succeed_idempotently() {
        let handler = Arc::new(make_handler());
        let params = ServiceParams::new();
        let task = Task {
            id: "t-race".into(),
            context_id: "c-race".into(),
            status: TaskStatus {
                state: TaskState::Working,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: None,
            metadata: None,
        };
        handler.task_store.create(task).await.unwrap();

        let handlers = vec![Arc::clone(&handler), Arc::clone(&handler)];
        let mut results = Vec::new();
        for handler in handlers {
            let params = params.clone();
            let req = CancelTaskRequest {
                id: "t-race".into(),
                metadata: None,
                tenant: None,
            };
            results.push(tokio::spawn(async move {
                handler.cancel_task(&params, req).await
            }));
        }
        for result in results {
            let task = result.await.unwrap().unwrap();
            assert_eq!(task.status.state, TaskState::Canceled);
        }
    }

    #[tokio::test]
    async fn test_cancel_task_already_completed() {
        let handler = make_handler();
        let params = ServiceParams::new();
        let task = Task {
            id: "t3".into(),
            context_id: "c3".into(),
            status: TaskStatus {
                state: TaskState::Completed,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: None,
            metadata: None,
        };
        handler.task_store.create(task).await.unwrap();
        let req = CancelTaskRequest {
            id: "t3".into(),
            metadata: None,
            tenant: None,
        };
        let result = handler.cancel_task(&params, req).await;
        match result {
            Ok(_) => panic!("expected cancel of COMPLETED to fail"),
            Err(error) => assert_eq!(error.code, error_code::TASK_NOT_CANCELABLE),
        }
    }

    #[tokio::test]
    async fn test_cancel_task_already_canceled_is_idempotent() {
        let handler = make_handler();
        let params = ServiceParams::new();
        let task = Task {
            id: "t-canceled".into(),
            context_id: "c-canceled".into(),
            status: TaskStatus {
                state: TaskState::Canceled,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: None,
            metadata: None,
        };
        handler.task_store.create(task).await.unwrap();
        let req = CancelTaskRequest {
            id: "t-canceled".into(),
            metadata: None,
            tenant: None,
        };
        let result = handler.cancel_task(&params, req).await.unwrap();
        assert_eq!(result.status.state, TaskState::Canceled);
    }

    #[tokio::test]
    async fn test_cancel_task_failed_and_rejected_are_not_cancelable() {
        let handler = make_handler();
        let params = ServiceParams::new();
        for (id, state) in [
            ("t-failed", TaskState::Failed),
            ("t-rejected", TaskState::Rejected),
        ] {
            handler
                .task_store
                .create(Task {
                    id: id.into(),
                    context_id: format!("c-{id}"),
                    status: TaskStatus {
                        state,
                        message: None,
                        timestamp: None,
                    },
                    artifacts: None,
                    history: None,
                    metadata: None,
                })
                .await
                .unwrap();
            let result = handler
                .cancel_task(
                    &params,
                    CancelTaskRequest {
                        id: id.into(),
                        metadata: None,
                        tenant: None,
                    },
                )
                .await;
            match result {
                Ok(_) => panic!("expected cancel of {id} to fail"),
                Err(error) => assert_eq!(error.code, error_code::TASK_NOT_CANCELABLE),
            }
        }
    }

    fn task_with_history(id: &str, context_id: &str, n: usize) -> Task {
        Task {
            id: id.into(),
            context_id: context_id.into(),
            status: TaskStatus {
                state: TaskState::Completed,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: Some(
                (0..n)
                    .map(|i| Message::new(Role::User, vec![Part::text(format!("m{i}"))]))
                    .collect(),
            ),
            metadata: None,
        }
    }

    #[tokio::test]
    async fn test_get_task_applies_history_length() {
        let handler = make_handler();
        let params = ServiceParams::new();
        handler
            .task_store
            .create(task_with_history("hist", "c", 3))
            .await
            .unwrap();

        let full = handler
            .get_task(
                &params,
                GetTaskRequest {
                    id: "hist".into(),
                    history_length: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(full.history.as_ref().unwrap().len(), 3);

        let last = handler
            .get_task(
                &params,
                GetTaskRequest {
                    id: "hist".into(),
                    history_length: Some(1),
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(last.history.as_ref().unwrap().len(), 1);

        for hl in [0, -1] {
            let empty = handler
                .get_task(
                    &params,
                    GetTaskRequest {
                        id: "hist".into(),
                        history_length: Some(hl),
                        tenant: None,
                    },
                )
                .await
                .unwrap();
            assert!(
                empty.history.as_ref().unwrap().is_empty(),
                "history_length={hl} must clear history"
            );
        }
    }

    fn reject_unauthenticated(
        _params: &ServiceParams,
        _task_id: Option<&str>,
    ) -> Result<(), A2AError> {
        Err(A2AError::invalid_request("authentication required"))
    }

    #[tokio::test]
    async fn test_authorizer_rejects_handler_methods() {
        let handler = DefaultRequestHandler::new(EchoExecutor, InMemoryTaskStore::new())
            .with_authorizer(reject_unauthenticated)
            .with_push_config_store(InMemoryPushConfigStore::new());
        let params = ServiceParams::new();

        assert!(
            handler
                .send_message(
                    &params,
                    SendMessageRequest {
                        message: make_message(),
                        configuration: None,
                        metadata: None,
                        tenant: None,
                    },
                )
                .await
                .is_err()
        );
        assert!(
            handler
                .get_task(
                    &params,
                    GetTaskRequest {
                        id: "t".into(),
                        history_length: None,
                        tenant: None,
                    },
                )
                .await
                .is_err()
        );
        assert!(
            handler
                .list_tasks(
                    &params,
                    ListTasksRequest {
                        context_id: None,
                        status: None,
                        page_size: None,
                        page_token: None,
                        history_length: None,
                        status_timestamp_after: None,
                        include_artifacts: None,
                        tenant: None,
                    },
                )
                .await
                .is_err()
        );
        assert!(
            handler
                .cancel_task(
                    &params,
                    CancelTaskRequest {
                        id: "t".into(),
                        metadata: None,
                        tenant: None,
                    },
                )
                .await
                .is_err()
        );
        assert!(
            handler
                .subscribe_to_task(
                    &params,
                    SubscribeToTaskRequest {
                        id: "t".into(),
                        tenant: None,
                    },
                )
                .await
                .is_err()
        );
        assert!(
            handler
                .create_push_config(
                    &params,
                    TaskPushNotificationConfig {
                        url: "https://example.com/push".into(),
                        id: None,
                        task_id: "t".into(),
                        token: None,
                        authentication: None,
                        tenant: None,
                    },
                )
                .await
                .is_err()
        );
        assert!(
            handler
                .get_push_config(
                    &params,
                    GetTaskPushNotificationConfigRequest {
                        task_id: "t".into(),
                        id: "cfg".into(),
                        tenant: None,
                    },
                )
                .await
                .is_err()
        );
        assert!(
            handler
                .list_push_configs(
                    &params,
                    ListTaskPushNotificationConfigsRequest {
                        task_id: "t".into(),
                        page_size: None,
                        page_token: None,
                        tenant: None,
                    },
                )
                .await
                .is_err()
        );
        assert!(
            handler
                .delete_push_config(
                    &params,
                    DeleteTaskPushNotificationConfigRequest {
                        task_id: "t".into(),
                        id: "cfg".into(),
                        tenant: None,
                    },
                )
                .await
                .is_err()
        );
        assert!(
            handler
                .get_extended_agent_card(&params, GetExtendedAgentCardRequest { tenant: None })
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_subscribe_to_an_unknown_task_is_not_found() {
        let handler = make_handler();
        let params = ServiceParams::new();
        let req = SubscribeToTaskRequest {
            id: "t1".into(),
            tenant: None,
        };
        let result = handler.subscribe_to_task(&params, req).await;
        match result {
            Ok(_) => panic!("expected subscribe_to_task to fail"),
            Err(error) => assert_eq!(error.code, error_code::TASK_NOT_FOUND),
        }
        assert!(handler.execution_manager.waiting().is_empty());
    }

    #[tokio::test]
    async fn test_subscribe_to_terminal_task_is_unsupported_not_not_found() {
        let handler = make_handler();
        handler
            .task_store
            .create(Task {
                id: "t-done".into(),
                context_id: "c-done".into(),
                status: TaskStatus {
                    state: TaskState::Completed,
                    message: None,
                    timestamp: None,
                },
                artifacts: None,
                history: None,
                metadata: None,
            })
            .await
            .unwrap();
        let result = handler
            .subscribe_to_task(
                &ServiceParams::new(),
                SubscribeToTaskRequest {
                    id: "t-done".into(),
                    tenant: None,
                },
            )
            .await;
        match result {
            Ok(_) => panic!("expected subscribe_to_task to fail"),
            Err(error) => assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION),
        }
        assert!(handler.execution_manager.waiting().is_empty());
    }

    #[tokio::test]
    async fn test_subscribe_to_a_task_awaiting_input_opens_with_the_stored_task() {
        let handler = make_input_required_handler();
        let params = ServiceParams::new();
        let task = task_awaiting_input(&handler).await;
        let stored = handler
            .get_task(
                &params,
                GetTaskRequest {
                    id: task.id.clone(),
                    history_length: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(stored.status.state, TaskState::InputRequired);

        let mut subscription = handler
            .subscribe_to_task(
                &params,
                SubscribeToTaskRequest {
                    id: task.id.clone(),
                    tenant: None,
                },
            )
            .await
            .unwrap();
        match subscription.next().await.unwrap().unwrap() {
            StreamResponse::Task(first) => assert_eq!(first, stored),
            other => panic!("expected the stored task first, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_cancel_ends_a_subscription_to_a_task_awaiting_input() {
        let handler = make_input_required_handler();
        let params = ServiceParams::new();
        let task = task_awaiting_input(&handler).await;
        let subscription = handler
            .subscribe_to_task(
                &params,
                SubscribeToTaskRequest {
                    id: task.id.clone(),
                    tenant: None,
                },
            )
            .await
            .unwrap();

        let canceled = handler
            .cancel_task(
                &params,
                CancelTaskRequest {
                    id: task.id.clone(),
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(canceled.status.state, TaskState::Canceled);

        // The stored task, then the executor's CANCELED update, and the stream ends.
        // §3.5.2: "Events MUST be broadcast to all active streams for that task".
        let events: Vec<_> = timeout(Duration::from_secs(5), subscription.collect())
            .await
            .expect("the subscription outlived the canceled task");
        assert!(matches!(
            events.as_slice(),
            [Ok(StreamResponse::Task(stored)), Ok(StreamResponse::StatusUpdate(last))]
                if stored.status.state == TaskState::InputRequired
                    && last.status.state == TaskState::Canceled
        ));
        assert!(handler.execution_manager.waiting().is_empty());
    }

    #[tokio::test]
    async fn test_cancel_failing_part_way_still_ends_a_waiting_subscription() {
        for (cancel, code) in [
            (Cancel::Fails, error_code::INTERNAL_ERROR),
            (
                Cancel::SendsAnInapplicableEvent,
                error_code::INVALID_AGENT_RESPONSE,
            ),
        ] {
            let fails = matches!(cancel, Cancel::Fails);
            let handler = DefaultRequestHandler::new(
                InputRequiredExecutor { cancel },
                InMemoryTaskStore::new(),
            );
            let params = ServiceParams::new();
            let task = task_awaiting_input(&handler).await;
            let subscription = handler
                .subscribe_to_task(
                    &params,
                    SubscribeToTaskRequest {
                        id: task.id.clone(),
                        tenant: None,
                    },
                )
                .await
                .unwrap();

            let error = handler
                .cancel_task(
                    &params,
                    CancelTaskRequest {
                        id: task.id.clone(),
                        metadata: None,
                        tenant: None,
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(error.code, code);

            // The store holds the task canceled before the executor ran.
            let events: Vec<_> = timeout(Duration::from_secs(5), subscription.collect())
                .await
                .expect("the subscription outlived the canceled task");
            // §3.5.2: the waiting subscription gets what an attached one gets on
            // the same failure: the executor's error, or, for an inapplicable event, the committed CANCELED; then the stream ends.
            if fails {
                assert!(
                    matches!(
                        events.as_slice(),
                        [Ok(StreamResponse::Task(stored)), Err(error)]
                            if stored.status.state == TaskState::InputRequired
                                && error.code == error_code::INTERNAL_ERROR
                    ),
                    "{events:?}"
                );
            } else {
                assert!(
                    matches!(
                        events.as_slice(),
                        [Ok(StreamResponse::Task(stored)), Ok(StreamResponse::StatusUpdate(last))]
                            if stored.status.state == TaskState::InputRequired
                                && last.status.state == TaskState::Canceled
                    ),
                    "{events:?}"
                );
            }
            assert!(handler.execution_manager.waiting().is_empty());
        }
    }

    // §3.5.2 (S:668): "Events MUST be broadcast to all active streams for that
    // task". A cancel between turns gives each subscription waiting for the
    // task's next turn every event of the cancellation, in order.
    struct ArtifactThenCancelExecutor;

    impl crate::AgentExecutor for ArtifactThenCancelExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            InputRequiredExecutor {
                cancel: Cancel::Cancels,
            }
            .execute(ctx)
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let artifact = StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
                task_id: ctx.task_id.clone(),
                context_id: ctx.context_id.clone(),
                artifact: Artifact {
                    artifact_id: "cancel-note".into(),
                    name: None,
                    description: None,
                    parts: vec![Part::text("canceling")],
                    metadata: None,
                    extensions: None,
                },
                append: None,
                last_chunk: Some(true),
                metadata: None,
            });
            let canceled = StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                task_id: ctx.task_id,
                context_id: ctx.context_id,
                status: TaskStatus {
                    state: TaskState::Canceled,
                    message: None,
                    timestamp: None,
                },
                metadata: None,
            });
            Box::pin(stream::iter([Ok(artifact), Ok(canceled)]))
        }
    }

    #[tokio::test]
    async fn test_cancel_between_turns_gives_waiting_subscriptions_all_its_events() {
        let handler =
            DefaultRequestHandler::new(ArtifactThenCancelExecutor, InMemoryTaskStore::new());
        let params = ServiceParams::new();
        let task = task_awaiting_input(&handler).await;
        let mut subscriptions = Vec::new();
        for _ in 0..2 {
            subscriptions.push(
                handler
                    .subscribe_to_task(
                        &params,
                        SubscribeToTaskRequest {
                            id: task.id.clone(),
                            tenant: None,
                        },
                    )
                    .await
                    .unwrap(),
            );
        }

        let canceled = handler
            .cancel_task(
                &params,
                CancelTaskRequest {
                    id: task.id.clone(),
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(canceled.status.state, TaskState::Canceled);

        for subscription in subscriptions {
            let events: Vec<_> = timeout(Duration::from_secs(5), subscription.collect())
                .await
                .expect("the subscription outlived the canceled task");
            assert!(
                matches!(
                    events.as_slice(),
                    [
                        Ok(StreamResponse::Task(stored)),
                        Ok(StreamResponse::ArtifactUpdate(update)),
                        Ok(StreamResponse::StatusUpdate(last)),
                    ] if stored.status.state == TaskState::InputRequired
                        && update.artifact.artifact_id == "cancel-note"
                        && last.status.state == TaskState::Canceled
                ),
                "{events:?}"
            );
        }
        assert!(handler.execution_manager.waiting().is_empty());
    }

    /// Holds the next `get` once armed: it reads the store (before or after
    /// waiting, as set), signals `entered`, and returns only after `release`.
    #[derive(Default)]
    struct StoreGate {
        armed: std::sync::atomic::AtomicBool,
        read_after_release: std::sync::atomic::AtomicBool,
        entered: Notify,
        release: Notify,
    }

    struct GatedTaskStore {
        inner: InMemoryTaskStore,
        gate: Arc<StoreGate>,
    }

    #[async_trait]
    impl TaskStore for GatedTaskStore {
        async fn create(&self, task: Task) -> Result<TaskVersion, A2AError> {
            self.inner.create(task).await
        }

        async fn update(&self, task: Task) -> Result<TaskVersion, A2AError> {
            self.inner.update(task).await
        }

        async fn get(&self, task_id: &str) -> Result<Option<Task>, A2AError> {
            if !self.gate.armed.swap(false, Ordering::SeqCst) {
                return self.inner.get(task_id).await;
            }
            if self.gate.read_after_release.load(Ordering::SeqCst) {
                self.gate.entered.notify_one();
                self.gate.release.notified().await;
                self.inner.get(task_id).await
            } else {
                let read = self.inner.get(task_id).await;
                self.gate.entered.notify_one();
                self.gate.release.notified().await;
                read
            }
        }

        async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
            self.inner.begin_cancel(task_id).await
        }

        async fn list(&self, req: &ListTasksRequest) -> Result<ListTasksResponse, A2AError> {
            self.inner.list(req).await
        }
    }

    // The double's unarmed calls pass through: tasks created through it are
    // listed through it.
    #[tokio::test]
    async fn test_gated_task_store_lists_the_tasks_created_through_it() {
        let store = GatedTaskStore {
            inner: InMemoryTaskStore::new(),
            gate: Arc::new(StoreGate::default()),
        };
        store.create(task_with_history("a", "c", 0)).await.unwrap();
        store.create(task_with_history("b", "c", 0)).await.unwrap();
        let listed = store
            .list(&ListTasksRequest {
                context_id: None,
                status: None,
                page_size: None,
                page_token: None,
                history_length: None,
                status_timestamp_after: None,
                include_artifacts: None,
                tenant: None,
            })
            .await
            .unwrap();
        let mut ids: Vec<&str> = listed.tasks.iter().map(|t| t.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["a", "b"]);
    }

    // A subscription whose waiter a cancel between turns releases while
    // `subscribe_to_task` reads the store still begins with the Task (§3.1.6),
    // then gets the cancellation's events (§3.5.2).
    #[tokio::test]
    async fn test_subscription_released_by_a_cancel_while_subscribing_starts_with_the_task() {
        for read_after_release in [false, true] {
            let gate = Arc::new(StoreGate::default());
            let handler = Arc::new(DefaultRequestHandler::new(
                InputRequiredExecutor {
                    cancel: Cancel::Cancels,
                },
                GatedTaskStore {
                    inner: InMemoryTaskStore::new(),
                    gate: gate.clone(),
                },
            ));
            let task = task_awaiting_input(&handler).await;
            gate.read_after_release
                .store(read_after_release, Ordering::SeqCst);
            gate.armed.store(true, Ordering::SeqCst);
            let subscribing = tokio::spawn({
                let handler = handler.clone();
                let id = task.id.clone();
                async move {
                    handler
                        .subscribe_to_task(
                            &ServiceParams::new(),
                            SubscribeToTaskRequest { id, tenant: None },
                        )
                        .await
                }
            });
            // Its waiter is registered: `subscribe_to_task` is reading the store.
            timeout(Duration::from_secs(5), gate.entered.notified())
                .await
                .expect("subscribe_to_task did not read the store");

            let canceled = handler
                .cancel_task(
                    &ServiceParams::new(),
                    CancelTaskRequest {
                        id: task.id.clone(),
                        metadata: None,
                        tenant: None,
                    },
                )
                .await
                .unwrap();
            assert_eq!(canceled.status.state, TaskState::Canceled);
            gate.release.notify_one();

            let subscription = timeout(Duration::from_secs(5), subscribing)
                .await
                .expect("subscribe_to_task did not return")
                .unwrap()
                .expect("subscribe_to_task failed");
            let events: Vec<_> = timeout(Duration::from_secs(5), subscription.collect())
                .await
                .expect("the subscription outlived the canceled task");
            if read_after_release {
                // Read after the cancel committed CANCELED: a stream that opens
                // with a terminal Task ends there (§3.1.6).
                assert!(
                    matches!(
                        events.as_slice(),
                        [Ok(StreamResponse::Task(first))]
                            if first.status.state == TaskState::Canceled
                    ),
                    "{events:?}"
                );
            } else {
                // Read before the cancel: the Task, then the cancellation's events.
                assert!(
                    matches!(
                        events.as_slice(),
                        [Ok(StreamResponse::Task(first)), Ok(StreamResponse::StatusUpdate(last))]
                            if first.status.state == TaskState::InputRequired
                                && last.status.state == TaskState::Canceled
                    ),
                    "{events:?}"
                );
            }
            assert!(handler.execution_manager.waiting().is_empty());
        }
    }

    /// Cancels only once `release` is notified, signalling `started` first.
    struct HeldCancelExecutor {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    impl crate::AgentExecutor for HeldCancelExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            InputRequiredExecutor {
                cancel: Cancel::Cancels,
            }
            .execute(ctx)
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let (started, release) = (self.started.clone(), self.release.clone());
            Box::pin(stream::once(async move {
                started.notify_one();
                release.notified().await;
                Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                    task_id: ctx.task_id,
                    context_id: ctx.context_id,
                    status: TaskStatus {
                        state: TaskState::Canceled,
                        message: None,
                        timestamp: None,
                    },
                    metadata: None,
                }))
            }))
        }
    }

    // A continuation that read the task before the cancel and starts its turn
    // while the cancel runs between turns does not take the cancel's waiting
    // subscriptions: they get the cancellation's events (§3.5.2).
    #[tokio::test]
    async fn test_turn_started_during_a_cancel_between_turns_leaves_its_subscriptions() {
        let gate = Arc::new(StoreGate::default());
        let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let handler = Arc::new(DefaultRequestHandler::new(
            HeldCancelExecutor {
                started: started.clone(),
                release: release.clone(),
            },
            GatedTaskStore {
                inner: InMemoryTaskStore::new(),
                gate: gate.clone(),
            },
        ));
        let task = task_awaiting_input(&handler).await;
        let subscription = handler
            .subscribe_to_task(
                &ServiceParams::new(),
                SubscribeToTaskRequest {
                    id: task.id.clone(),
                    tenant: None,
                },
            )
            .await
            .unwrap();

        // The continuation reads the task awaiting input, then waits.
        gate.armed.store(true, Ordering::SeqCst);
        let continuing = tokio::spawn({
            let handler = handler.clone();
            let id = task.id.clone();
            async move {
                let mut message = make_message();
                message.task_id = Some(id);
                handler
                    .send_message(
                        &ServiceParams::new(),
                        SendMessageRequest {
                            message,
                            configuration: None,
                            metadata: None,
                            tenant: None,
                        },
                    )
                    .await
            }
        });
        timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("the continuation did not read the store");

        // The cancel commits CANCELED, finds no execution, and runs the executor.
        let canceling = tokio::spawn({
            let handler = handler.clone();
            let id = task.id.clone();
            async move {
                handler
                    .cancel_task(
                        &ServiceParams::new(),
                        CancelTaskRequest {
                            id,
                            metadata: None,
                            tenant: None,
                        },
                    )
                    .await
            }
        });
        timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("the executor's cancel did not start");

        // The continuation starts its turn while the cancel runs.
        gate.release.notify_one();
        // Its outcome is not this test's concern, only that it returns.
        let _continued = timeout(Duration::from_secs(5), continuing)
            .await
            .expect("the continuation did not return")
            .unwrap();

        release.notify_one();
        let canceled = timeout(Duration::from_secs(5), canceling)
            .await
            .expect("the cancel did not return")
            .unwrap()
            .unwrap();
        assert_eq!(canceled.status.state, TaskState::Canceled);

        let events: Vec<_> = timeout(Duration::from_secs(5), subscription.collect())
            .await
            .expect("the subscription outlived the canceled task");
        assert!(
            matches!(
                events.as_slice(),
                [Ok(StreamResponse::Task(stored)), Ok(StreamResponse::StatusUpdate(last))]
                    if stored.status.state == TaskState::InputRequired
                        && last.status.state == TaskState::Canceled
            ),
            "{events:?}"
        );
        let stored = handler
            .get_task(
                &ServiceParams::new(),
                GetTaskRequest {
                    id: task.id.clone(),
                    history_length: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(stored.status.state, TaskState::Canceled);
        assert!(handler.execution_manager.waiting().is_empty());
    }

    /// How the cancel of a `PrefixCancelExecutor` goes on after its artifact.
    enum CancelTail {
        /// Reports the task canceled.
        Cancels,
        /// Fails.
        Fails,
        /// Ends without a terminal event.
        Ends,
        /// Signals `started`, then never yields again.
        Pends(Arc<Notify>),
        /// Emits no artifact: signals `started`, then never yields.
        PendsAtOnce(Arc<Notify>),
    }

    /// Runs its turn as `InputRequiredExecutor`. Its cancel emits an artifact
    /// update, then goes on as `tail` says.
    struct PrefixCancelExecutor {
        tail: CancelTail,
    }

    fn prefix_status(ctx: &ExecutorContext, state: TaskState) -> StreamResponse {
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

    /// Signals `started` when first polled, then never yields.
    fn notify_then_pend(
        started: Arc<Notify>,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        stream::once(async move {
            started.notify_one();
            None
        })
        .filter_map(futures::future::ready)
        .chain(stream::pending())
        .boxed()
    }

    impl crate::AgentExecutor for PrefixCancelExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            InputRequiredExecutor {
                cancel: Cancel::Cancels,
            }
            .execute(ctx)
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let artifact = StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
                task_id: ctx.task_id.clone(),
                context_id: ctx.context_id.clone(),
                artifact: Artifact {
                    artifact_id: "cancel-note".into(),
                    name: None,
                    description: None,
                    parts: vec![Part::text("canceling")],
                    metadata: None,
                    extensions: None,
                },
                append: None,
                last_chunk: Some(true),
                metadata: None,
            });
            let tail = match &self.tail {
                CancelTail::PendsAtOnce(started) => return notify_then_pend(started.clone()),
                CancelTail::Cancels => {
                    let canceled = prefix_status(&ctx, TaskState::Canceled);
                    stream::once(async move { Ok(canceled) }).boxed()
                }
                CancelTail::Fails => {
                    stream::once(async { Err(A2AError::internal("cancel failed")) }).boxed()
                }
                CancelTail::Ends => stream::empty().boxed(),
                CancelTail::Pends(started) => notify_then_pend(started.clone()),
            };
            stream::once(async move { Ok(artifact) })
                .chain(tail)
                .boxed()
        }
    }

    /// Lists no push configuration until armed; from the second armed call
    /// on, one whose loopback URL the sender refuses.
    struct SecondPushFailsStore {
        inner: InMemoryPushConfigStore,
        armed: Arc<std::sync::atomic::AtomicBool>,
        calls: AtomicI32,
    }

    #[async_trait]
    impl PushConfigStore for SecondPushFailsStore {
        async fn save(
            &self,
            config: TaskPushNotificationConfig,
        ) -> Result<TaskPushNotificationConfig, A2AError> {
            self.inner.save(config).await
        }

        async fn get(
            &self,
            task_id: &str,
            config_id: &str,
        ) -> Result<TaskPushNotificationConfig, A2AError> {
            self.inner.get(task_id, config_id).await
        }

        async fn list(&self, task_id: &str) -> Result<Vec<TaskPushNotificationConfig>, A2AError> {
            if !self.armed.load(Ordering::SeqCst) || self.calls.fetch_add(1, Ordering::SeqCst) == 0
            {
                return Ok(Vec::new());
            }
            Ok(vec![TaskPushNotificationConfig {
                url: "http://127.0.0.1:9/callback".into(),
                ..push_config(task_id)
            }])
        }

        async fn delete(&self, task_id: &str, config_id: &str) -> Result<(), A2AError> {
            self.inner.delete(task_id, config_id).await
        }

        async fn delete_all(&self, task_id: &str) -> Result<(), A2AError> {
            self.inner.delete_all(task_id).await
        }
    }

    fn second_push_fails_store(armed: Arc<std::sync::atomic::AtomicBool>) -> SecondPushFailsStore {
        SecondPushFailsStore {
            inner: InMemoryPushConfigStore::new(),
            armed,
            calls: AtomicI32::new(0),
        }
    }

    // `save`, `get`, `delete` and `delete_all` pass through to the inner
    // store (its own `list` shows them; the double's `list` is overridden).
    #[tokio::test]
    async fn test_second_push_fails_store_passes_save_get_and_deletes_through() {
        let store = second_push_fails_store(Default::default());
        let one = push_config("t1");
        let two = TaskPushNotificationConfig {
            id: Some("cfg-2".into()),
            ..push_config("t1")
        };
        assert_eq!(store.save(one.clone()).await.unwrap(), one);
        assert_eq!(store.save(two.clone()).await.unwrap(), two);
        assert_eq!(store.inner.list("t1").await.unwrap().len(), 2);
        assert_eq!(store.get("t1", "cfg-1").await.unwrap(), one);
        assert_eq!(store.get("t1", "cfg-2").await.unwrap(), two);
        store.delete("t1", "cfg-1").await.unwrap();
        assert!(store.get("t1", "cfg-1").await.is_err());
        assert_eq!(store.inner.list("t1").await.unwrap(), vec![two.clone()]);
        store.delete_all("t1").await.unwrap();
        assert!(store.get("t1", "cfg-2").await.is_err());
        assert!(store.inner.list("t1").await.unwrap().is_empty());
    }

    // The double's own `list`: nothing while unarmed (whatever is saved),
    // nothing on the first armed call, then the loopback configuration.
    #[tokio::test]
    async fn test_second_push_fails_store_lists_the_loopback_config_from_the_second_armed_call() {
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let store = second_push_fails_store(armed.clone());
        store.save(push_config("t1")).await.unwrap();
        assert!(store.list("t1").await.unwrap().is_empty());
        assert!(store.list("t1").await.unwrap().is_empty());
        armed.store(true, Ordering::SeqCst);
        assert!(store.list("t1").await.unwrap().is_empty());
        let loopback = vec![TaskPushNotificationConfig {
            url: "http://127.0.0.1:9/callback".into(),
            ..push_config("t1")
        }];
        assert_eq!(store.list("t1").await.unwrap(), loopback);
        assert_eq!(store.list("t1").await.unwrap(), loopback);
    }

    async fn subscribe_to(
        handler: &DefaultRequestHandler,
        task_id: &str,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        handler
            .subscribe_to_task(
                &ServiceParams::new(),
                SubscribeToTaskRequest {
                    id: task_id.into(),
                    tenant: None,
                },
            )
            .await
            .unwrap()
    }

    fn cancel_request(task_id: &str) -> CancelTaskRequest {
        CancelTaskRequest {
            id: task_id.into(),
            metadata: None,
            tenant: None,
        }
    }

    async fn collect_ended(
        subscription: BoxStream<'static, Result<StreamResponse, A2AError>>,
    ) -> Vec<Result<StreamResponse, A2AError>> {
        timeout(Duration::from_secs(5), subscription.collect())
            .await
            .expect("the subscription outlived the canceled task")
    }

    fn is_cancel_note(event: &StreamResponse) -> bool {
        matches!(event, StreamResponse::ArtifactUpdate(update)
            if update.artifact.artifact_id == "cancel-note")
    }

    #[tokio::test]
    async fn test_parked_cancel_failing_after_an_artifact() {
        let handler = DefaultRequestHandler::new(
            PrefixCancelExecutor {
                tail: CancelTail::Fails,
            },
            InMemoryTaskStore::new(),
        );
        let task = task_awaiting_input(&handler).await;
        let subscription = subscribe_to(&handler, &task.id).await;
        let error = handler
            .cancel_task(&ServiceParams::new(), cancel_request(&task.id))
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::INTERNAL_ERROR);
        let events = collect_ended(subscription).await;
        assert!(
            matches!(
                events.as_slice(),
                [Ok(StreamResponse::Task(stored)), Ok(note), Err(error)]
                    if stored.status.state == TaskState::InputRequired
                        && is_cancel_note(note)
                        && error.code == error_code::INTERNAL_ERROR
            ),
            "{events:?}"
        );
        assert!(handler.execution_manager.waiting().is_empty());
    }

    #[tokio::test]
    async fn test_parked_cancel_ending_after_an_artifact() {
        let handler = DefaultRequestHandler::new(
            PrefixCancelExecutor {
                tail: CancelTail::Ends,
            },
            InMemoryTaskStore::new(),
        );
        let task = task_awaiting_input(&handler).await;
        let subscription = subscribe_to(&handler, &task.id).await;
        let canceled = handler
            .cancel_task(&ServiceParams::new(), cancel_request(&task.id))
            .await
            .unwrap();
        assert_eq!(canceled.status.state, TaskState::Canceled);
        let events = collect_ended(subscription).await;
        assert!(
            matches!(
                events.as_slice(),
                [Ok(StreamResponse::Task(stored)), Ok(note), Ok(StreamResponse::StatusUpdate(last))]
                    if stored.status.state == TaskState::InputRequired
                        && is_cancel_note(note)
                        && last.status.state == TaskState::Canceled
            ),
            "{events:?}"
        );
        assert!(handler.execution_manager.waiting().is_empty());
    }

    #[tokio::test]
    async fn test_parked_cancel_push_failing_after_an_artifact() {
        install_crypto_provider();
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let push_store = second_push_fails_store(armed.clone());
        let handler = DefaultRequestHandler::new(
            PrefixCancelExecutor {
                tail: CancelTail::Cancels,
            },
            InMemoryTaskStore::new(),
        )
        .with_push_notifications(push_store, crate::HttpPushSender::new(None));
        let task = task_awaiting_input(&handler).await;
        let subscription = subscribe_to(&handler, &task.id).await;
        // The artifact's push goes nowhere; CANCELED's push is refused.
        armed.store(true, Ordering::SeqCst);
        let error = handler
            .cancel_task(&ServiceParams::new(), cancel_request(&task.id))
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::INVALID_PARAMS, "{error:?}");
        let events = collect_ended(subscription).await;
        assert!(
            matches!(
                events.as_slice(),
                [Ok(StreamResponse::Task(stored)), Ok(note), Ok(StreamResponse::StatusUpdate(last))]
                    if stored.status.state == TaskState::InputRequired
                        && is_cancel_note(note)
                        && last.status.state == TaskState::Canceled
            ),
            "{events:?}"
        );
        assert!(handler.execution_manager.waiting().is_empty());
    }

    #[tokio::test]
    async fn test_parked_cancel_dropped_after_an_artifact() {
        let started = Arc::new(Notify::new());
        let handler = Arc::new(DefaultRequestHandler::new(
            PrefixCancelExecutor {
                tail: CancelTail::Pends(started.clone()),
            },
            InMemoryTaskStore::new(),
        ));
        let task = task_awaiting_input(&handler).await;
        let subscription = subscribe_to(&handler, &task.id).await;
        // The cancel runs until `stop`, which drops it unfinished (`None`).
        let stop = Arc::new(Notify::new());
        let canceling = tokio::spawn({
            let handler = handler.clone();
            let id = task.id.clone();
            let stop = stop.clone();
            async move {
                let params = ServiceParams::new();
                let cancel = handler.cancel_task(&params, cancel_request(&id));
                tokio::select! {
                    r = cancel => Some(r),
                    () = stop.notified() => None,
                }
            }
        });
        // The artifact is handled; the executor's cancel now never yields.
        timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("the executor's cancel did not go past its artifact");
        stop.notify_one();
        assert!(canceling.await.unwrap().is_none(), "the cancel finished");
        let events = collect_ended(subscription).await;
        assert!(
            matches!(
                events.as_slice(),
                [Ok(StreamResponse::Task(stored)), Ok(note), Ok(StreamResponse::StatusUpdate(last))]
                    if stored.status.state == TaskState::InputRequired
                        && is_cancel_note(note)
                        && last.status.state == TaskState::Canceled
            ),
            "{events:?}"
        );
        assert!(handler.execution_manager.waiting().is_empty());
    }

    // A cancel dropped before its executor yields anything still ends the
    // parked streams, as this version closes an attached execution's.
    #[tokio::test]
    async fn test_parked_cancel_dropped_before_any_event() {
        let started = Arc::new(Notify::new());
        let handler = Arc::new(DefaultRequestHandler::new(
            PrefixCancelExecutor {
                tail: CancelTail::PendsAtOnce(started.clone()),
            },
            InMemoryTaskStore::new(),
        ));
        let task = task_awaiting_input(&handler).await;
        let subscription = subscribe_to(&handler, &task.id).await;
        // The cancel runs until `stop`, which drops it unfinished (`None`).
        let stop = Arc::new(Notify::new());
        let canceling = tokio::spawn({
            let handler = handler.clone();
            let id = task.id.clone();
            let stop = stop.clone();
            async move {
                let params = ServiceParams::new();
                let cancel = handler.cancel_task(&params, cancel_request(&id));
                tokio::select! {
                    r = cancel => Some(r),
                    () = stop.notified() => None,
                }
            }
        });
        // The executor's cancel is pending and has yielded nothing.
        timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("the executor's cancel was not polled");
        stop.notify_one();
        assert!(canceling.await.unwrap().is_none(), "the cancel finished");
        let events = collect_ended(subscription).await;
        assert!(
            matches!(
                events.as_slice(),
                [Ok(StreamResponse::Task(stored)), Ok(StreamResponse::StatusUpdate(last))]
                    if stored.status.state == TaskState::InputRequired
                        && last.status.state == TaskState::Canceled
            ),
            "{events:?}"
        );
        assert!(handler.execution_manager.waiting().is_empty());
    }

    #[tokio::test]
    async fn test_subscriptions_to_a_task_awaiting_input_follow_its_next_turn() {
        let handler = make_input_required_handler();
        let params = ServiceParams::new();
        let task = task_awaiting_input(&handler).await;
        let subscribe = || SubscribeToTaskRequest {
            id: task.id.clone(),
            tenant: None,
        };
        let first = handler
            .subscribe_to_task(&params, subscribe())
            .await
            .unwrap();
        let second = handler
            .subscribe_to_task(&params, subscribe())
            .await
            .unwrap();

        // The whole next turn runs before either stream is polled: what it
        // publishes must still reach both.
        let mut follow_up = make_message();
        follow_up.task_id = Some(task.id.clone());
        let response = handler
            .send_message(
                &params,
                SendMessageRequest {
                    message: follow_up,
                    configuration: None,
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            response,
            SendMessageResponse::Task(task) if task.status.state == TaskState::Completed
        ));

        // The stored task, the task as the turn found it, then the turn.
        let follows_the_turn = |events: Vec<Result<StreamResponse, A2AError>>| {
            matches!(
                events.as_slice(),
                [
                    Ok(StreamResponse::Task(stored)),
                    Ok(StreamResponse::Task(found)),
                    Ok(StreamResponse::StatusUpdate(turn)),
                ] if stored.status.state == TaskState::InputRequired
                    && found.status.state == TaskState::InputRequired
                    && turn.status.state == TaskState::Completed
            )
        };
        assert!(follows_the_turn(first.collect().await));
        assert!(follows_the_turn(second.collect().await));

        // Over: a new subscription is refused as for any finished task.
        let result = handler.subscribe_to_task(&params, subscribe()).await;
        assert!(matches!(result, Err(error) if error.code == error_code::UNSUPPORTED_OPERATION));
    }

    #[tokio::test]
    async fn test_a_dropped_subscription_to_a_task_awaiting_input_unregisters() {
        let handler = make_input_required_handler();
        let params = ServiceParams::new();
        let task = task_awaiting_input(&handler).await;
        let subscription = handler
            .subscribe_to_task(
                &params,
                SubscribeToTaskRequest {
                    id: task.id.clone(),
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(handler.execution_manager.waiting().len(), 1);
        drop(subscription);
        assert!(handler.execution_manager.waiting().is_empty());
    }

    #[tokio::test]
    async fn test_send_message_return_immediately_allows_resubscribe() {
        use futures::StreamExt;

        let (handler, release) = make_resumable_handler();
        let params = ServiceParams::new();
        let mut message = make_message();
        message.task_id = Some("t-resume".into());
        message.context_id = Some("c-resume".into());
        seed_task(&handler, "t-resume", "c-resume").await;

        let response = handler
            .send_message(
                &params,
                SendMessageRequest {
                    message,
                    configuration: Some(SendMessageConfiguration {
                        accepted_output_modes: None,
                        task_push_notification_config: None,
                        history_length: None,
                        return_immediately: Some(true),
                    }),
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();

        match response {
            SendMessageResponse::Task(task) => {
                assert_eq!(task.status.state, TaskState::Working);
            }
            _ => panic!("expected Task response"),
        }

        let mut subscription = handler
            .subscribe_to_task(
                &params,
                SubscribeToTaskRequest {
                    id: "t-resume".into(),
                    tenant: None,
                },
            )
            .await
            .unwrap();

        let snapshot = subscription.next().await.unwrap().unwrap();
        match snapshot {
            StreamResponse::Task(task) => assert_eq!(task.status.state, TaskState::Working),
            _ => panic!("expected snapshot task"),
        }

        release.notify_waiters();

        let terminal = subscription.next().await.unwrap().unwrap();
        match terminal {
            StreamResponse::Task(task) => assert_eq!(task.status.state, TaskState::Completed),
            _ => panic!("expected terminal task"),
        }

        assert!(subscription.next().await.is_none());

        let result = handler
            .subscribe_to_task(
                &params,
                SubscribeToTaskRequest {
                    id: "t-resume".into(),
                    tenant: None,
                },
            )
            .await;
        match result {
            Ok(_) => panic!("expected subscribe_to_task to fail after completion"),
            Err(error) => assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION),
        }
    }

    #[tokio::test]
    async fn test_push_config_not_supported_without_store() {
        let handler = make_handler();
        let params = ServiceParams::new();
        let result = handler
            .create_push_config(
                &params,
                TaskPushNotificationConfig {
                    task_id: "t1".into(),
                    url: "http://example.com".into(),
                    id: None,
                    token: None,
                    authentication: None,
                    tenant: None,
                },
            )
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_list_push_configs_empty_page_token_is_the_first_page() {
        install_crypto_provider();
        let handler = make_handler_with_push_configs();
        let params = ServiceParams::new();
        for id in ["cfg-1", "cfg-2"] {
            handler
                .create_push_config(
                    &params,
                    TaskPushNotificationConfig {
                        task_id: "t1".into(),
                        url: "https://example.com/callback".into(),
                        id: Some(id.into()),
                        token: None,
                        authentication: None,
                        tenant: None,
                    },
                )
                .await
                .unwrap();
        }
        let list = |page_token: Option<String>| {
            handler.list_push_configs(
                &params,
                ListTaskPushNotificationConfigsRequest {
                    task_id: "t1".into(),
                    page_size: Some(1),
                    page_token,
                    tenant: None,
                },
            )
        };

        let first = list(None).await.unwrap();
        let empty = list(Some(String::new())).await.unwrap();

        let ids = |resp: &ListTaskPushNotificationConfigsResponse| {
            resp.configs
                .iter()
                .map(|c| c.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&empty), ids(&first));
        assert_eq!(ids(&first), vec![Some("cfg-1".to_string())]);
        assert_eq!(empty.next_page_token, first.next_page_token);
        assert!(first.next_page_token.is_some());
    }

    #[tokio::test]
    async fn test_list_push_configs_invalid_page_token_errors() {
        install_crypto_provider();
        let handler = make_handler_with_push_configs();
        let params = ServiceParams::new();
        handler
            .create_push_config(
                &params,
                TaskPushNotificationConfig {
                    task_id: "t1".into(),
                    url: "https://example.com/callback".into(),
                    id: Some("cfg-1".into()),
                    token: None,
                    authentication: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();

        let result = handler
            .list_push_configs(
                &params,
                ListTaskPushNotificationConfigsRequest {
                    task_id: "t1".into(),
                    page_size: None,
                    page_token: Some("not-a-number".into()),
                    tenant: None,
                },
            )
            .await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().code, error_code::INVALID_PARAMS);
    }

    #[tokio::test]
    async fn test_list_tasks_page_size_cap_bounds_a_store_that_ignores_it() {
        install_crypto_provider();
        // A store that pays no attention to page_size. Clamping the request
        // does nothing here; only truncating the response bounds it.
        let handler = DefaultRequestHandler::new(
            EchoExecutor,
            PagingTaskStore::new(MAX_PAGE_SIZE * 3, false),
        );

        let resp = handler
            .list_tasks(
                &ServiceParams::new(),
                ListTasksRequest {
                    context_id: None,
                    status: None,
                    page_size: Some(1_000_000),
                    page_token: None,
                    history_length: None,
                    include_artifacts: None,
                    status_timestamp_after: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.tasks.len(), MAX_PAGE_SIZE);
    }

    #[tokio::test]
    async fn test_paging_stores_delegate_everything_except_list() {
        install_crypto_provider();
        // The cap tests above are only measuring the handler if these two
        // doubles differ from the real stores in `list` and nowhere else.
        // Pin that, so a later edit cannot quietly make them lie.
        let tasks = PagingTaskStore::new(0, true);
        let task = Task {
            id: "t-delegated".into(),
            context_id: "c1".into(),
            status: TaskStatus {
                state: TaskState::Submitted,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: None,
            metadata: None,
        };
        tasks.create(task.clone()).await.unwrap();
        assert_eq!(
            tasks
                .get("t-delegated")
                .await
                .unwrap()
                .map(|t| t.status.state),
            Some(TaskState::Submitted)
        );
        let mut done = task.clone();
        done.status.state = TaskState::Completed;
        tasks.update(done).await.unwrap();
        assert_eq!(
            tasks
                .get("t-delegated")
                .await
                .unwrap()
                .map(|t| t.status.state),
            Some(TaskState::Completed)
        );

        // begin_cancel has no default (#250), so this must reach
        // InMemoryTaskStore's atomic implementation -- and refuse a task that
        // is already terminal, as the trait documents.
        let mut cancelable = task.clone();
        cancelable.id = "t-cancelable".into();
        cancelable.status.state = TaskState::Working;
        tasks.create(cancelable).await.unwrap();
        assert_eq!(
            tasks
                .begin_cancel("t-cancelable")
                .await
                .unwrap()
                .status
                .state,
            TaskState::Canceled
        );
        assert_eq!(
            tasks.begin_cancel("t-delegated").await.unwrap_err().code,
            error_code::TASK_NOT_CANCELABLE
        );

        let configs = PagingPushConfigStore::new(0);
        configs
            .save(TaskPushNotificationConfig {
                task_id: "t1".into(),
                url: "https://example.com/callback".into(),
                id: Some("cfg-1".into()),
                token: None,
                authentication: None,
                tenant: None,
            })
            .await
            .unwrap();
        assert_eq!(
            configs.get("t1", "cfg-1").await.unwrap().id.as_deref(),
            Some("cfg-1")
        );
        configs.delete("t1", "cfg-1").await.unwrap();
        assert!(configs.get("t1", "cfg-1").await.is_err());
        configs.delete_all("t1").await.unwrap();
    }

    #[tokio::test]
    async fn test_list_tasks_page_size_cap_bounds_a_store_that_honours_it() {
        install_crypto_provider();
        // The ordinary case: the store does what it is asked, so what it is
        // asked for has to be bounded. Without the clamp this store would
        // build a million tasks.
        let store = PagingTaskStore::new(MAX_PAGE_SIZE * 3, true);
        let seen = Arc::clone(&store.seen_page_size);
        let handler = DefaultRequestHandler::new(EchoExecutor, store);

        let resp = handler
            .list_tasks(
                &ServiceParams::new(),
                ListTasksRequest {
                    context_id: None,
                    status: None,
                    page_size: Some(1_000_000),
                    page_token: None,
                    history_length: None,
                    include_artifacts: None,
                    status_timestamp_after: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.tasks.len(), MAX_PAGE_SIZE);
        // The point of the clamp: the store is never asked for the million.
        // Asserting only on the response would pass with no clamp at all,
        // because the response bound would hide it.
        assert_eq!(seen.load(Ordering::SeqCst), MAX_PAGE_SIZE as i32);
    }

    #[tokio::test]
    async fn test_list_tasks_truncation_keeps_the_store_continuation_token() {
        install_crypto_provider();
        // Truncating must not strand the remainder. The handler cannot
        // synthesise a token for a paging scheme it does not own, so the
        // store's own token has to survive untouched -- otherwise a caller
        // that lost 200 tasks has no way to ask for them.
        let handler = DefaultRequestHandler::new(
            EchoExecutor,
            PagingTaskStore::new(MAX_PAGE_SIZE * 3, false)
                .with_next_page_token("cursor-from-store"),
        );

        let resp = handler
            .list_tasks(
                &ServiceParams::new(),
                ListTasksRequest {
                    context_id: None,
                    status: None,
                    page_size: None,
                    page_token: None,
                    history_length: None,
                    include_artifacts: None,
                    status_timestamp_after: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.tasks.len(), DEFAULT_PAGE_SIZE);
        assert_eq!(resp.next_page_token, "cursor-from-store");
    }

    #[tokio::test]
    async fn test_list_tasks_honours_a_page_size_under_the_cap() {
        install_crypto_provider();
        // The clamp is an upper bound, not a floor: a modest request must
        // reach the store unchanged.
        let store = PagingTaskStore::new(MAX_PAGE_SIZE * 3, true);
        let seen = Arc::clone(&store.seen_page_size);
        let handler = DefaultRequestHandler::new(EchoExecutor, store);

        let resp = handler
            .list_tasks(
                &ServiceParams::new(),
                ListTasksRequest {
                    context_id: None,
                    status: None,
                    page_size: Some(7),
                    page_token: None,
                    history_length: None,
                    include_artifacts: None,
                    status_timestamp_after: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(seen.load(Ordering::SeqCst), 7);
        assert_eq!(resp.tasks.len(), 7);
    }

    #[tokio::test]
    async fn test_list_push_configs_page_size_cap_bounds_a_custom_store() {
        install_crypto_provider();
        // InMemoryPushConfigStore caps a task at 50 configs, below the page
        // cap of 100, so it can never reach the clamp. A store without that
        // limit can, and is what the clamp exists for.
        let handler = DefaultRequestHandler::new(EchoExecutor, InMemoryTaskStore::new())
            .with_push_config_store(PagingPushConfigStore::new(MAX_PAGE_SIZE * 3));

        let resp = handler
            .list_push_configs(
                &ServiceParams::new(),
                ListTaskPushNotificationConfigsRequest {
                    task_id: "t1".into(),
                    page_size: Some(1_000_000),
                    page_token: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.configs.len(), MAX_PAGE_SIZE);
        // The remainder must stay reachable, or the cap silently truncates.
        assert_eq!(resp.next_page_token.as_deref(), Some("100"));
    }

    #[tokio::test]
    async fn test_list_push_configs_page_size_is_capped() {
        install_crypto_provider();
        let handler = make_handler_with_push_configs();
        let params = ServiceParams::new();
        // Keep the count below InMemoryPushConfigStore's per-task cap
        // (MAX_PUSH_CONFIGS_PER_TASK), which rejects the 51st config.
        for i in 0..40 {
            handler
                .create_push_config(
                    &params,
                    TaskPushNotificationConfig {
                        task_id: "t1".into(),
                        url: format!("https://example.com/callback/{i}"),
                        id: Some(format!("cfg-{i:03}")),
                        token: None,
                        authentication: None,
                        tenant: None,
                    },
                )
                .await
                .unwrap();
        }

        // Requesting a huge page size must not error and returns everything
        // available. This does NOT exercise the cap -- 40 < MAX_PAGE_SIZE, so
        // a capped and an uncapped implementation agree here. The cap itself
        // is pinned by test_list_push_configs_page_size_cap_bounds_a_custom_store,
        // which is the only route that can reach it.
        let resp = handler
            .list_push_configs(
                &params,
                ListTaskPushNotificationConfigsRequest {
                    task_id: "t1".into(),
                    page_size: Some(1000),
                    page_token: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.configs.len(), 40);
    }

    #[tokio::test]
    async fn test_push_config_crud_with_store() {
        install_crypto_provider();
        let handler = make_handler_with_push_configs();
        let params = ServiceParams::new();

        let created = handler
            .create_push_config(
                &params,
                TaskPushNotificationConfig {
                    task_id: "t1".into(),
                    url: "https://example.com/first".into(),
                    id: Some("cfg-1".into()),
                    token: None,
                    authentication: None,
                    tenant: Some("tenant-a".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(created.id.as_deref(), Some("cfg-1"));

        handler
            .create_push_config(
                &params,
                TaskPushNotificationConfig {
                    task_id: "t1".into(),
                    url: "https://example.com/second".into(),
                    id: Some("cfg-2".into()),
                    token: None,
                    authentication: None,
                    tenant: Some("tenant-a".into()),
                },
            )
            .await
            .unwrap();

        let fetched = handler
            .get_push_config(
                &params,
                GetTaskPushNotificationConfigRequest {
                    task_id: "t1".into(),
                    id: "cfg-1".into(),
                    tenant: Some("tenant-a".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(fetched.url, "https://example.com/first");

        let first_page = handler
            .list_push_configs(
                &params,
                ListTaskPushNotificationConfigsRequest {
                    task_id: "t1".into(),
                    page_size: Some(1),
                    page_token: Some("0".into()),
                    tenant: Some("tenant-a".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(first_page.configs.len(), 1);
        assert_eq!(first_page.configs[0].id.as_deref(), Some("cfg-1"));
        assert_eq!(first_page.next_page_token.as_deref(), Some("1"));

        let default_page = handler
            .list_push_configs(
                &params,
                ListTaskPushNotificationConfigsRequest {
                    task_id: "t1".into(),
                    page_size: Some(0),
                    page_token: None,
                    tenant: Some("tenant-a".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(default_page.configs.len(), 2);
        assert!(default_page.next_page_token.is_none());

        handler
            .delete_push_config(
                &params,
                DeleteTaskPushNotificationConfigRequest {
                    task_id: "t1".into(),
                    id: "cfg-1".into(),
                    tenant: Some("tenant-a".into()),
                },
            )
            .await
            .unwrap();

        let remaining = handler
            .list_push_configs(
                &params,
                ListTaskPushNotificationConfigsRequest {
                    task_id: "t1".into(),
                    page_size: None,
                    page_token: None,
                    tenant: Some("tenant-a".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(remaining.configs.len(), 1);
        assert_eq!(remaining.configs[0].id.as_deref(), Some("cfg-2"));
    }

    #[tokio::test]
    async fn test_send_message_request_push_config_delivers_webhooks() {
        install_crypto_provider();
        let (url, mut receiver, shutdown_tx, server) = start_push_webhook().await;
        let handler = make_push_delivery_handler();
        let params = ServiceParams::new();
        let mut message = make_message();
        message.task_id = Some("t-push-request".into());
        message.context_id = Some("c-push-request".into());
        seed_task(&handler, "t-push-request", "c-push-request").await;

        let response = handler
            .send_message(
                &params,
                SendMessageRequest {
                    message,
                    configuration: Some(SendMessageConfiguration {
                        accepted_output_modes: None,
                        task_push_notification_config: Some(TaskPushNotificationConfig {
                            task_id: String::new(),
                            url: url.clone(),
                            id: Some("cfg-request".into()),
                            token: Some("notify-token".into()),
                            authentication: Some(AuthenticationInfo {
                                scheme: "bearer".into(),
                                credentials: Some("secret-token".into()),
                            }),
                            tenant: None,
                        }),
                        history_length: None,
                        return_immediately: None,
                    }),
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();

        match response {
            SendMessageResponse::Task(task) => assert_eq!(task.status.state, TaskState::Completed),
            _ => panic!("expected Task response"),
        }

        let saved = handler
            .get_push_config(
                &params,
                GetTaskPushNotificationConfigRequest {
                    task_id: "t-push-request".into(),
                    id: "cfg-request".into(),
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(saved.url, url);

        let first = next_push(&mut receiver).await;
        assert_eq!(first.authorization.as_deref(), Some("Bearer secret-token"));
        assert_eq!(first.notification_token.as_deref(), Some("notify-token"));
        match first.event {
            StreamResponse::StatusUpdate(update) => {
                assert_eq!(update.task_id, "t-push-request");
                assert_eq!(update.status.state, TaskState::Working);
            }
            _ => panic!("expected status update push"),
        }

        let second = next_push(&mut receiver).await;
        assert_eq!(second.authorization.as_deref(), Some("Bearer secret-token"));
        assert_eq!(second.notification_token.as_deref(), Some("notify-token"));
        match second.event {
            StreamResponse::Task(task) => {
                assert_eq!(task.id, "t-push-request");
                assert_eq!(task.status.state, TaskState::Completed);
            }
            _ => panic!("expected final task push"),
        }

        shutdown_tx.send(()).unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn test_send_message_stored_push_config_delivers_webhooks() {
        install_crypto_provider();
        let (url, mut receiver, shutdown_tx, server) = start_push_webhook().await;
        let handler = make_push_delivery_handler();
        let params = ServiceParams::new();

        handler
            .create_push_config(
                &params,
                TaskPushNotificationConfig {
                    task_id: "t-push-stored".into(),
                    url: url.clone(),
                    id: Some("cfg-stored".into()),
                    token: Some("stored-token".into()),
                    authentication: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();

        let mut message = make_message();
        message.task_id = Some("t-push-stored".into());
        message.context_id = Some("c-push-stored".into());
        seed_task(&handler, "t-push-stored", "c-push-stored").await;
        let response = handler
            .send_message(
                &params,
                SendMessageRequest {
                    message,
                    configuration: None,
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();

        match response {
            SendMessageResponse::Task(task) => assert_eq!(task.status.state, TaskState::Completed),
            _ => panic!("expected Task response"),
        }

        let first = next_push(&mut receiver).await;
        assert_eq!(first.notification_token.as_deref(), Some("stored-token"));
        match first.event {
            StreamResponse::StatusUpdate(update) => {
                assert_eq!(update.task_id, "t-push-stored");
                assert_eq!(update.status.state, TaskState::Working);
            }
            _ => panic!("expected status update push"),
        }

        let second = next_push(&mut receiver).await;
        assert_eq!(second.notification_token.as_deref(), Some("stored-token"));
        match second.event {
            StreamResponse::Task(task) => {
                assert_eq!(task.id, "t-push-stored");
                assert_eq!(task.status.state, TaskState::Completed);
            }
            _ => panic!("expected final task push"),
        }

        shutdown_tx.send(()).unwrap();
        server.await.unwrap();
    }

    fn handler_with_extensions(extensions: Vec<(&str, Option<bool>)>) -> DefaultRequestHandler {
        make_handler().with_capabilities(AgentCapabilities {
            streaming: None,
            push_notifications: None,
            extensions: Some(
                extensions
                    .into_iter()
                    .map(|(uri, required)| AgentExtension {
                        uri: uri.into(),
                        description: None,
                        required,
                        params: None,
                    })
                    .collect(),
            ),
            extended_agent_card: None,
        })
    }

    /// §3.3.4: a request that does not activate an extension the card marks
    /// `required` is refused with ExtensionSupportRequiredError, on every
    /// operation.
    #[tokio::test]
    async fn test_required_extension_not_activated_is_refused() {
        let handler = handler_with_extensions(vec![
            ("urn:ext:optional", None),
            ("urn:ext:required", Some(true)),
        ]);
        let mut params = ServiceParams::new();
        params.insert("a2a-extensions".into(), vec!["urn:ext:optional".into()]);

        let error = handler
            .send_message(&params, send_request())
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::EXTENSION_SUPPORT_REQUIRED);
        assert!(
            error.message.contains("urn:ext:required"),
            "{}",
            error.message
        );

        let error = handler
            .get_task(
                &params,
                GetTaskRequest {
                    id: "t1".into(),
                    history_length: None,
                    tenant: None,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::EXTENSION_SUPPORT_REQUIRED);
    }

    /// The required extension may arrive comma-separated in one value or as
    /// a repeated service parameter; an optional one need not arrive at all.
    #[tokio::test]
    async fn test_required_extension_activated_is_accepted() {
        let handler = handler_with_extensions(vec![
            ("urn:ext:optional", Some(false)),
            ("urn:ext:required", Some(true)),
        ]);
        for activated in [
            vec!["urn:ext:other, urn:ext:required".to_string()],
            vec!["urn:ext:other".to_string(), "urn:ext:required".to_string()],
        ] {
            let mut params = ServiceParams::new();
            params.insert("a2a-extensions".into(), activated);
            handler.send_message(&params, send_request()).await.unwrap();
        }

        // Nothing required: no activation needed.
        let handler = handler_with_extensions(vec![("urn:ext:optional", None)]);
        handler
            .send_message(&ServiceParams::new(), send_request())
            .await
            .unwrap();
    }

    fn push_delivery_handler(executor: impl crate::AgentExecutor) -> DefaultRequestHandler {
        DefaultRequestHandler::new(executor, InMemoryTaskStore::new()).with_push_notifications(
            InMemoryPushConfigStore::new(),
            crate::HttpPushSender::new(Some(crate::HttpPushSenderConfig {
                validate_urls: false,
                ..Default::default()
            })),
        )
    }

    /// §4.3.3: the FAILED state an execution error leaves behind is a task
    /// update, so the webhook learns the task ended.
    #[tokio::test]
    async fn test_execution_error_pushes_the_failed_state() {
        install_crypto_provider();
        let (url, mut receiver, shutdown_tx, server) = start_push_webhook().await;
        let handler = push_delivery_handler(ScriptedExecutor(|ctx: &ExecutorContext| {
            vec![
                (None, Ok(status_event(ctx, TaskState::Working, None))),
                (None, Err(A2AError::internal("boom"))),
            ]
        }));
        let mut request = send_request();
        request.configuration = Some(SendMessageConfiguration {
            accepted_output_modes: None,
            task_push_notification_config: Some(TaskPushNotificationConfig {
                url: url.clone(),
                ..push_config("")
            }),
            history_length: None,
            return_immediately: None,
        });
        handler
            .send_message(&ServiceParams::new(), request)
            .await
            .unwrap_err();

        let working = next_push(&mut receiver).await.event;
        assert!(
            matches!(working, StreamResponse::StatusUpdate(ref update) if update.status.state == TaskState::Working),
            "{working:?}"
        );
        let failed = next_push(&mut receiver).await.event;
        assert!(
            matches!(
                failed,
                StreamResponse::StatusUpdate(ref update)
                    if update.status.state == TaskState::Failed && update.status.message.is_some()
            ),
            "{failed:?}"
        );

        shutdown_tx.send(()).unwrap();
        server.await.unwrap();
    }

    struct PausedPushStore {
        inner: InMemoryPushConfigStore,
        calls: AtomicI32,
        started: Arc<Notify>,
        resume: Arc<Notify>,
    }

    #[async_trait]
    impl PushConfigStore for PausedPushStore {
        async fn save(
            &self,
            config: TaskPushNotificationConfig,
        ) -> Result<TaskPushNotificationConfig, A2AError> {
            self.inner.save(config).await
        }

        async fn get(
            &self,
            task_id: &str,
            config_id: &str,
        ) -> Result<TaskPushNotificationConfig, A2AError> {
            self.inner.get(task_id, config_id).await
        }

        async fn list(&self, _task_id: &str) -> Result<Vec<TaskPushNotificationConfig>, A2AError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.started.notify_one();
                self.resume.notified().await;
                Ok(Vec::new())
            } else {
                Err(A2AError::internal("push store unavailable"))
            }
        }

        async fn delete(&self, task_id: &str, config_id: &str) -> Result<(), A2AError> {
            self.inner.delete(task_id, config_id).await
        }

        async fn delete_all(&self, task_id: &str) -> Result<(), A2AError> {
            self.inner.delete_all(task_id).await
        }
    }

    #[tokio::test]
    async fn test_cancel_push_failure_rejects_in_flight_older_event() {
        install_crypto_provider();
        let started = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(|ctx: &ExecutorContext| {
                if ctx.message.is_some() {
                    vec![(None, Ok(status_event(ctx, TaskState::Working, None)))]
                } else {
                    vec![(None, Ok(status_event(ctx, TaskState::Canceled, None)))]
                }
            }),
            InMemoryTaskStore::new(),
        )
        .with_push_notifications(
            PausedPushStore {
                inner: InMemoryPushConfigStore::new(),
                calls: AtomicI32::new(0),
                started: started.clone(),
                resume: resume.clone(),
            },
            crate::HttpPushSender::new(None),
        );
        let params = ServiceParams::new();
        seed_task(&handler, "t-push-race", "c-push-race").await;
        // A delivery failure must not prevent the owner from inspecting and
        // removing the task's push configurations.
        for id in ["cfg-1", "cfg-2"] {
            handler
                .create_push_config(
                    &params,
                    TaskPushNotificationConfig {
                        id: Some(id.into()),
                        ..push_config("t-push-race")
                    },
                )
                .await
                .unwrap();
        }
        let mut request = send_request();
        request.message.task_id = Some("t-push-race".into());
        let _stream = handler
            .send_streaming_message(&params, request)
            .await
            .unwrap();
        timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        let active = handler.execution_manager.get("t-push-race").await.unwrap();
        let mut subscriber = active.subscribe();

        assert!(
            handler
                .cancel_task(
                    &params,
                    CancelTaskRequest {
                        id: "t-push-race".into(),
                        metadata: None,
                        tenant: None,
                    }
                )
                .await
                .is_err()
        );
        assert!(matches!(
            subscriber.recv().await.unwrap().result,
            Ok(StreamResponse::StatusUpdate(ref update)) if update.status.state == TaskState::Canceled
        ));
        let get_config = |id: &str| GetTaskPushNotificationConfigRequest {
            task_id: "t-push-race".into(),
            id: id.into(),
            tenant: None,
        };
        assert_eq!(
            handler
                .get_push_config(&params, get_config("cfg-1"))
                .await
                .unwrap()
                .id
                .as_deref(),
            Some("cfg-1")
        );
        handler
            .delete_push_config(
                &params,
                DeleteTaskPushNotificationConfigRequest {
                    task_id: "t-push-race".into(),
                    id: "cfg-1".into(),
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert!(
            handler
                .get_push_config(&params, get_config("cfg-1"))
                .await
                .is_err()
        );
        handler
            .push_config_store_checked()
            .unwrap()
            .delete_all("t-push-race")
            .await
            .unwrap();
        assert!(
            handler
                .get_push_config(&params, get_config("cfg-2"))
                .await
                .is_err()
        );
        resume.notify_one();
        timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&active) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("execution did not finish");

        assert!(active.snapshot_is_terminal().await);
        assert!(matches!(
            subscriber.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert_eq!(
            handler.load_task("t-push-race").await.unwrap().status.state,
            TaskState::Canceled
        );
    }

    #[tokio::test]
    async fn test_cancel_push_failure_notifies_and_releases_active_execution() {
        install_crypto_provider();
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(|ctx: &ExecutorContext| {
                vec![(None, Ok(status_event(ctx, TaskState::Canceled, None)))]
            }),
            InMemoryTaskStore::new(),
        )
        .with_push_notifications(
            InMemoryPushConfigStore::new(),
            crate::HttpPushSender::new(None),
        );
        let params = ServiceParams::new();
        seed_task(&handler, "t-cancel-push-error", "c-cancel-push-error").await;
        let task = handler.load_task("t-cancel-push-error").await.unwrap();
        let active = handler.execution_manager.start(task).await.unwrap();
        let mut subscriber = active.subscribe();
        handler
            .create_push_config(
                &params,
                TaskPushNotificationConfig {
                    url: "http://127.0.0.1:9/callback".into(),
                    ..push_config("t-cancel-push-error")
                },
            )
            .await
            .unwrap();

        handler
            .cancel_task(
                &params,
                CancelTaskRequest {
                    id: "t-cancel-push-error".into(),
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap_err();

        let event = timeout(Duration::from_secs(1), subscriber.recv())
            .await
            .expect("the active subscriber must not remain blocked")
            .unwrap();
        assert!(matches!(
            event.result,
            Ok(StreamResponse::StatusUpdate(ref update)) if update.status.state == TaskState::Canceled
        ));
        assert!(active.snapshot_is_terminal().await);
        assert!(
            handler
                .execution_manager
                .get("t-cancel-push-error")
                .await
                .is_none()
        );
        assert_eq!(
            handler
                .load_task("t-cancel-push-error")
                .await
                .unwrap()
                .status
                .state,
            TaskState::Canceled
        );
    }

    #[tokio::test]
    async fn test_cancel_push_failure_ends_running_stream() {
        install_crypto_provider();
        let gate = Arc::new(Notify::new());
        let resume = gate.clone();
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(move |ctx: &ExecutorContext| {
                if ctx.message.is_some() {
                    vec![
                        (None, Ok(status_event(ctx, TaskState::Working, None))),
                        (
                            Some(gate.clone()),
                            Ok(status_event(ctx, TaskState::Completed, None)),
                        ),
                    ]
                } else {
                    vec![(None, Ok(status_event(ctx, TaskState::Canceled, None)))]
                }
            }),
            InMemoryTaskStore::new(),
        )
        .with_push_notifications(
            InMemoryPushConfigStore::new(),
            crate::HttpPushSender::new(None),
        );
        let params = ServiceParams::new();
        let mut stream = handler
            .send_streaming_message(&params, send_request())
            .await
            .unwrap();
        let first = timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(first, StreamResponse::Task(_)),
            "expected the task first, got {first:?}"
        );
        let task = item!(&first, Task);
        assert_eq!(task.status.state, TaskState::Submitted);
        let task_id = task.id.clone();
        let working = timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match working {
            StreamResponse::StatusUpdate(event) => {
                assert_eq!(event.status.state, TaskState::Working);
                assert_eq!(event.task_id, task_id);
            }
            event => panic!("expected working status, got {event:?}"),
        }
        handler
            .create_push_config(
                &params,
                TaskPushNotificationConfig {
                    url: "http://127.0.0.1:9/callback".into(),
                    ..push_config(&task_id)
                },
            )
            .await
            .unwrap();

        assert!(
            handler
                .cancel_task(
                    &params,
                    CancelTaskRequest {
                        id: task_id.clone(),
                        metadata: None,
                        tenant: None,
                    }
                )
                .await
                .is_err()
        );
        assert!(matches!(
            timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
                .unwrap(),
            Ok(StreamResponse::StatusUpdate(ref update)) if update.status.state == TaskState::Canceled
        ));
        assert!(stream.next().await.is_none());
        resume.notify_one();
        tokio::task::yield_now().await;
        assert_eq!(
            handler.load_task(&task_id).await.unwrap().status.state,
            TaskState::Canceled
        );
    }

    #[tokio::test]
    async fn test_empty_cancel_unblocks_running_stream() {
        let gate = Arc::new(Notify::new());
        let release = gate.clone();
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(move |ctx: &ExecutorContext| {
                if ctx.message.is_some() {
                    vec![
                        (None, Ok(status_event(ctx, TaskState::Working, None))),
                        (
                            Some(gate.clone()),
                            Ok(status_event(ctx, TaskState::Completed, None)),
                        ),
                    ]
                } else {
                    Vec::<Step>::new()
                }
            }),
            InMemoryTaskStore::new(),
        );
        let params = ServiceParams::new();
        let mut stream = handler
            .send_streaming_message(&params, send_request())
            .await
            .unwrap();
        // §3.1.2: the stream begins with the task, then the executor's update.
        let first = timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                &first,
                StreamResponse::Task(task) if task.status.state == TaskState::Submitted
            ),
            "expected the task first, got {first:?}"
        );
        let working = timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                &working,
                StreamResponse::StatusUpdate(update) if update.status.state == TaskState::Working
            ),
            "expected working status, got {working:?}"
        );
        let task_id = task_id_for_event(&working)
            .expect("working status has a task ID")
            .to_owned();
        let canceled = handler
            .cancel_task(
                &params,
                CancelTaskRequest {
                    id: task_id.clone(),
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(canceled.status.state, TaskState::Canceled);
        assert_eq!(
            handler.load_task(&task_id).await.unwrap().status.state,
            TaskState::Canceled
        );
        let next = timeout(Duration::from_millis(500), stream.next())
            .await
            .expect("stream remained blocked after successful cancellation");
        assert!(
            matches!(next, Some(Ok(StreamResponse::StatusUpdate(update))) if update.status.state == TaskState::Canceled)
        );
        assert!(stream.next().await.is_none());
        release.notify_one();
    }

    #[tokio::test]
    async fn cancel_event_application_error_finishes_attached_execution() {
        let handler = DefaultRequestHandler::new(
            InputRequiredExecutor {
                cancel: Cancel::SendsAnInapplicableEvent,
            },
            InMemoryTaskStore::new(),
        );
        seed_task(&handler, "t-apply-error", "c-apply-error").await;
        let task = handler.load_task("t-apply-error").await.unwrap();
        let active = handler.execution_manager.start(task).await.unwrap();
        let mut subscriber = active.subscribe();

        let error = handler
            .cancel_task(
                &ServiceParams::new(),
                CancelTaskRequest {
                    id: "t-apply-error".into(),
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::INVALID_AGENT_RESPONSE);
        let delivered = timeout(Duration::from_secs(5), subscriber.recv())
            .await
            .expect("subscriber did not receive cancellation")
            .unwrap();
        assert!(matches!(
            delivered.result,
            Ok(StreamResponse::StatusUpdate(ref update)) if update.status.state == TaskState::Canceled
        ));
        timeout(Duration::from_secs(5), async {
            while handler
                .execution_manager
                .get("t-apply-error")
                .await
                .is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("active execution was not removed");
    }

    struct CancelUpdateFailsStore(InMemoryTaskStore);

    #[async_trait]
    impl TaskStore for CancelUpdateFailsStore {
        async fn create(&self, task: Task) -> Result<TaskVersion, A2AError> {
            self.0.create(task).await
        }

        async fn update(&self, _task: Task) -> Result<TaskVersion, A2AError> {
            Err(A2AError::internal("cancel event persistence failed"))
        }

        async fn get(&self, id: &str) -> Result<Option<Task>, A2AError> {
            self.0.get(id).await
        }

        async fn list(&self, req: &ListTasksRequest) -> Result<ListTasksResponse, A2AError> {
            self.0.list(req).await
        }

        async fn begin_cancel(&self, id: &str) -> Result<Task, A2AError> {
            self.0.begin_cancel(id).await
        }
    }

    #[tokio::test]
    async fn cancel_event_store_failure_returns_error_and_ends_subscriber() {
        let handler = DefaultRequestHandler::new(
            InputRequiredExecutor {
                cancel: Cancel::Cancels,
            },
            CancelUpdateFailsStore(InMemoryTaskStore::new()),
        );
        seed_task(&handler, "t-store-error", "c-store-error").await;
        let task = handler.load_task("t-store-error").await.unwrap();
        let active = handler.execution_manager.start(task).await.unwrap();
        let mut subscriber = active.subscribe();

        let error = handler
            .cancel_task(
                &ServiceParams::new(),
                CancelTaskRequest {
                    id: "t-store-error".into(),
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.message, "cancel event persistence failed");
        let delivered = timeout(Duration::from_secs(5), subscriber.recv())
            .await
            .expect("subscriber did not receive cancellation")
            .unwrap();
        assert!(matches!(
            delivered.result,
            Ok(StreamResponse::StatusUpdate(ref update)) if update.status.state == TaskState::Canceled
        ));
        assert!(
            handler
                .execution_manager
                .get("t-store-error")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn dropped_cancel_request_finishes_attached_execution() {
        let started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let handler = Arc::new(DefaultRequestHandler::new(
            ScriptedExecutor({
                let started = started.clone();
                move |ctx: &ExecutorContext| {
                    started.notify_one();
                    vec![(
                        Some(gate.clone()),
                        Ok(status_event(ctx, TaskState::Canceled, None)),
                    )]
                }
            }),
            InMemoryTaskStore::new(),
        ));
        seed_task(&handler, "t-aborted-cancel", "c-aborted-cancel").await;
        let task = handler.load_task("t-aborted-cancel").await.unwrap();
        let active = handler.execution_manager.start(task).await.unwrap();
        let mut subscriber = active.subscribe();
        let call = tokio::spawn({
            let handler = handler.clone();
            async move {
                handler
                    .cancel_task(
                        &ServiceParams::new(),
                        CancelTaskRequest {
                            id: "t-aborted-cancel".into(),
                            metadata: None,
                            tenant: None,
                        },
                    )
                    .await
            }
        });
        timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("cancel did not start");
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());

        let delivered = timeout(Duration::from_secs(5), subscriber.recv())
            .await
            .expect("subscriber did not receive cancellation")
            .unwrap();
        assert!(matches!(
            delivered.result,
            Ok(StreamResponse::StatusUpdate(ref update)) if update.status.state == TaskState::Canceled
        ));
        timeout(Duration::from_secs(5), async {
            while handler
                .execution_manager
                .get("t-aborted-cancel")
                .await
                .is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("active execution was not removed");
    }

    #[tokio::test]
    async fn dropped_cancel_while_waiting_for_execution_registry_finishes_subscriber() {
        let handler = Arc::new(DefaultRequestHandler::new(
            InputRequiredExecutor {
                cancel: Cancel::Cancels,
            },
            InMemoryTaskStore::new(),
        ));
        seed_task(&handler, "t-blocked-registry", "c-blocked-registry").await;
        let task = handler.load_task("t-blocked-registry").await.unwrap();
        let active = handler.execution_manager.start(task).await.unwrap();
        let mut subscriber = active.subscribe();
        let registry_lock = handler.execution_manager.executions.write().await;
        let call = tokio::spawn({
            let handler = handler.clone();
            async move {
                handler
                    .cancel_task(
                        &ServiceParams::new(),
                        CancelTaskRequest {
                            id: "t-blocked-registry".into(),
                            metadata: None,
                            tenant: None,
                        },
                    )
                    .await
            }
        });
        timeout(Duration::from_secs(5), async {
            while handler
                .load_task("t-blocked-registry")
                .await
                .unwrap()
                .status
                .state
                != TaskState::Canceled
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancellation was not committed");
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        drop(registry_lock);

        let delivered = timeout(Duration::from_secs(5), subscriber.recv())
            .await
            .expect("subscriber did not receive cancellation")
            .unwrap();
        assert!(matches!(
            delivered.result,
            Ok(StreamResponse::StatusUpdate(ref update)) if update.status.state == TaskState::Canceled
        ));
        timeout(Duration::from_secs(5), async {
            while handler
                .execution_manager
                .get("t-blocked-registry")
                .await
                .is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("active execution was not removed");
    }

    #[tokio::test]
    async fn cancellation_guard_dropped_off_runtime_still_finishes_execution() {
        let handler = DefaultRequestHandler::new(
            InputRequiredExecutor {
                cancel: Cancel::Cancels,
            },
            InMemoryTaskStore::new(),
        );
        seed_task(&handler, "t-drop-thread", "c-drop-thread").await;
        let task = handler.load_task("t-drop-thread").await.unwrap();
        let active = handler.execution_manager.start(task).await.unwrap();
        let mut subscriber = active.subscribe();
        let task = handler
            .task_store
            .begin_cancel("t-drop-thread")
            .await
            .unwrap();
        let guard = FinishCancelOnDrop {
            manager: handler.execution_manager.clone(),
            active: Some(active),
            task,
            armed: true,
            runtime: Some(tokio::runtime::Handle::current()),
        };
        std::thread::spawn(move || drop(guard)).join().unwrap();

        let delivered = timeout(Duration::from_secs(5), subscriber.recv())
            .await
            .expect("subscriber did not receive cancellation")
            .unwrap();
        assert!(matches!(
            delivered.result,
            Ok(StreamResponse::StatusUpdate(ref update)) if update.status.state == TaskState::Canceled
        ));
        timeout(Duration::from_secs(5), async {
            while handler
                .execution_manager
                .get("t-drop-thread")
                .await
                .is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("active execution was not removed");
    }

    /// The CANCELED state `begin_cancel` commits is pushed even when the
    /// executor's cancel emits nothing, and only once when it does.
    #[tokio::test]
    async fn test_cancel_pushes_the_canceled_state_once() {
        install_crypto_provider();
        for executor_emits_canceled in [false, true] {
            let (url, mut receiver, shutdown_tx, server) = start_push_webhook().await;
            let handler = push_delivery_handler(ScriptedExecutor(move |ctx: &ExecutorContext| {
                if executor_emits_canceled {
                    vec![(None, Ok(status_event(ctx, TaskState::Canceled, None)))]
                } else {
                    Vec::<Step>::new()
                }
            }));
            let params = ServiceParams::new();
            seed_task(&handler, "t-cancel-push", "c-cancel-push").await;
            handler
                .create_push_config(
                    &params,
                    TaskPushNotificationConfig {
                        url: url.clone(),
                        ..push_config("t-cancel-push")
                    },
                )
                .await
                .unwrap();

            let task = handler
                .cancel_task(
                    &params,
                    CancelTaskRequest {
                        id: "t-cancel-push".into(),
                        metadata: None,
                        tenant: None,
                    },
                )
                .await
                .unwrap();
            assert_eq!(task.status.state, TaskState::Canceled);

            let pushed = next_push(&mut receiver).await.event;
            assert!(
                matches!(
                    pushed,
                    StreamResponse::StatusUpdate(ref update)
                        if update.task_id == "t-cancel-push" && update.status.state == TaskState::Canceled
                ),
                "{pushed:?}"
            );
            assert!(
                timeout(Duration::from_millis(200), receiver.recv())
                    .await
                    .is_err(),
                "the CANCELED state was pushed twice"
            );

            shutdown_tx.send(()).unwrap();
            server.await.unwrap();
        }
    }

    /// A cancel stream that fails still leaves the task CANCELED, so the
    /// webhook gets that state and the caller still gets the error.
    #[tokio::test]
    async fn test_failed_cancel_still_pushes_the_canceled_state() {
        install_crypto_provider();
        let (url, mut receiver, shutdown_tx, server) = start_push_webhook().await;
        let handler = push_delivery_handler(ScriptedExecutor(|_ctx: &ExecutorContext| {
            vec![(None, Err(A2AError::internal("boom")))]
        }));
        let params = ServiceParams::new();
        seed_task(&handler, "t-cancel-error", "c-cancel-error").await;
        handler
            .create_push_config(
                &params,
                TaskPushNotificationConfig {
                    url: url.clone(),
                    ..push_config("t-cancel-error")
                },
            )
            .await
            .unwrap();

        handler
            .cancel_task(
                &params,
                CancelTaskRequest {
                    id: "t-cancel-error".into(),
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap_err();

        let pushed = next_push(&mut receiver).await.event;
        assert!(
            matches!(
                pushed,
                StreamResponse::StatusUpdate(ref update)
                    if update.task_id == "t-cancel-error" && update.status.state == TaskState::Canceled
            ),
            "{pushed:?}"
        );

        shutdown_tx.send(()).unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn test_extended_agent_card_not_configured() {
        let handler = make_handler();
        let params = ServiceParams::new();
        let result = handler
            .get_extended_agent_card(&params, GetExtendedAgentCardRequest { tenant: None })
            .await;
        assert!(result.is_err());
    }

    #[test]
    fn test_with_capabilities() {
        let handler = make_handler().with_capabilities(AgentCapabilities {
            streaming: Some(true),
            push_notifications: None,
            extensions: None,
            extended_agent_card: None,
        });
        assert_eq!(handler.capabilities.streaming, Some(true));
    }

    #[test]
    fn test_with_push_config_store_enables_push_capability() {
        install_crypto_provider();
        let handler = make_handler_with_push_configs();
        assert_eq!(handler.capabilities.push_notifications, Some(true));
    }

    // §13.3 (#203): a capability the card does not declare is not served.

    fn caps(streaming: Option<bool>, push: Option<bool>) -> AgentCapabilities {
        AgentCapabilities {
            streaming,
            push_notifications: push,
            extensions: None,
            extended_agent_card: None,
        }
    }

    fn send_request() -> SendMessageRequest {
        SendMessageRequest {
            message: Message::new(Role::User, vec![Part::text("hi")]),
            configuration: None,
            metadata: None,
            tenant: None,
        }
    }

    fn push_config(task_id: &str) -> TaskPushNotificationConfig {
        TaskPushNotificationConfig {
            task_id: task_id.into(),
            url: "https://example.com/callback".into(),
            id: Some("cfg-1".into()),
            token: None,
            authentication: None,
            tenant: None,
        }
    }

    #[tokio::test]
    async fn test_streaming_refused_when_the_card_declares_it_absent() {
        let handler = make_handler().with_capabilities(caps(Some(false), None));
        let params = ServiceParams::new();

        // The Ok arm is a BoxStream, which is not Debug, so match rather
        // than unwrap_err().
        match handler
            .send_streaming_message(&params, send_request())
            .await
        {
            Err(error) => assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION),
            Ok(_) => panic!("streaming must be refused when the card declares it absent"),
        }

        match handler
            .subscribe_to_task(
                &params,
                SubscribeToTaskRequest {
                    id: "t1".into(),
                    tenant: None,
                },
            )
            .await
        {
            Err(error) => assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION),
            Ok(_) => panic!("subscribe must be refused when the card declares it absent"),
        }
    }

    #[tokio::test]
    async fn test_push_refused_when_the_card_declares_it_absent() {
        // A store *is* configured; the card declaring `false` is what refuses.
        // Before #203 this combination served push regardless.
        let handler = make_handler_with_push_configs().with_capabilities(caps(None, Some(false)));
        let params = ServiceParams::new();

        let error = handler
            .create_push_config(&params, push_config("t1"))
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::PUSH_NOTIFICATION_NOT_SUPPORTED);

        let error = handler
            .list_push_configs(
                &params,
                ListTaskPushNotificationConfigsRequest {
                    task_id: "t1".into(),
                    page_size: None,
                    page_token: None,
                    tenant: None,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::PUSH_NOTIFICATION_NOT_SUPPORTED);
    }

    /// The regression guard. `AgentCapabilities::default()` leaves every field
    /// `None`, and most embedders never call `with_capabilities`; if `None`
    /// started meaning "refuse", all of them would break at once.
    #[tokio::test]
    async fn test_undeclared_capabilities_stay_permissive() {
        let handler = make_handler_with_push_configs();
        let params = ServiceParams::new();

        assert!(
            handler
                .send_streaming_message(&params, send_request())
                .await
                .is_ok(),
            "an undeclared capability must not be treated as refused"
        );
        assert!(
            handler
                .create_push_config(&params, push_config("t1"))
                .await
                .is_ok()
        );
    }

    /// Supplying a store defaults the capability to `true` but must not
    /// override an explicit `false`, so the outcome does not depend on which
    /// builder method was called last.
    #[tokio::test]
    async fn test_builder_order_does_not_change_the_declared_capability() {
        let params = ServiceParams::new();

        for handler in [
            make_handler()
                .with_capabilities(caps(None, Some(false)))
                .with_push_config_store(InMemoryPushConfigStore::new()),
            make_handler()
                .with_push_config_store(InMemoryPushConfigStore::new())
                .with_capabilities(caps(None, Some(false))),
        ] {
            let error = handler
                .create_push_config(&params, push_config("t1"))
                .await
                .unwrap_err();
            assert_eq!(error.code, error_code::PUSH_NOTIFICATION_NOT_SUPPORTED);
        }
    }

    /// `with_push_notifications` defaults the capability the same way as
    /// `with_push_config_store`, and likewise must not override an explicit
    /// `false`. It had no unit test before #203 — only an example — so the
    /// two builders could have drifted apart unnoticed.
    #[tokio::test]
    async fn test_with_push_notifications_defaults_the_capability() {
        let params = ServiceParams::new();

        let handler = make_handler().with_push_notifications(
            InMemoryPushConfigStore::new(),
            crate::HttpPushSender::new(None),
        );
        assert_eq!(handler.capabilities.push_notifications, Some(true));
        assert!(
            handler
                .create_push_config(&params, push_config("t1"))
                .await
                .is_ok()
        );

        let handler = make_handler()
            .with_capabilities(caps(None, Some(false)))
            .with_push_notifications(
                InMemoryPushConfigStore::new(),
                crate::HttpPushSender::new(None),
            );
        assert_eq!(handler.capabilities.push_notifications, Some(false));
        let error = handler
            .create_push_config(&params, push_config("t1"))
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::PUSH_NOTIFICATION_NOT_SUPPORTED);
    }

    /// A store that was never supplied still reports the same code — that is
    /// the deployment state, distinct from the card's declaration.
    #[tokio::test]
    async fn test_missing_store_still_reports_push_unsupported() {
        let handler = make_handler();
        let error = handler
            .create_push_config(&ServiceParams::new(), push_config("t1"))
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::PUSH_NOTIFICATION_NOT_SUPPORTED);
    }

    /// Reported in #161 against a different crate (`a2a-protocol-server`),
    /// but worth pinning here: two tasks sharing a `contextId` must each
    /// carry only their own artifacts. The task store is keyed by task id,
    /// so there is no path by which a context could aggregate them — this
    /// test exists so that stays true.
    #[tokio::test]
    async fn test_artifacts_do_not_aggregate_across_tasks_in_one_context() {
        let handler = make_handler();
        let params = ServiceParams::new();
        let context_id = "ctx-shared";

        for (task_id, artifact_id) in [("t-first", "a-1"), ("t-second", "a-2")] {
            handler
                .task_store
                .create(Task {
                    id: task_id.into(),
                    context_id: context_id.into(),
                    status: TaskStatus {
                        state: TaskState::Working,
                        message: None,
                        timestamp: None,
                    },
                    artifacts: None,
                    history: None,
                    metadata: None,
                })
                .await
                .unwrap();

            apply_event_to_task(
                handler.task_store.as_ref(),
                None,
                &StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
                    task_id: task_id.into(),
                    context_id: context_id.into(),
                    artifact: Artifact {
                        artifact_id: artifact_id.into(),
                        name: None,
                        description: None,
                        parts: vec![Part::text("payload")],
                        metadata: None,
                        extensions: None,
                    },
                    append: None,
                    last_chunk: None,
                    metadata: None,
                }),
            )
            .await
            .unwrap();
        }

        for (task_id, expected) in [("t-first", "a-1"), ("t-second", "a-2")] {
            let task = handler
                .get_task(
                    &params,
                    GetTaskRequest {
                        id: task_id.into(),
                        history_length: None,
                        tenant: None,
                    },
                )
                .await
                .unwrap();
            let ids: Vec<&str> = task
                .artifacts
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(|a| a.artifact_id.as_str())
                .collect();
            assert_eq!(
                ids,
                vec![expected],
                "{task_id} must carry only its own artifact"
            );
        }
    }
    // §12.4 / §10.1 (#204): the extended Agent Card.

    fn extended_card(name: &str) -> AgentCard {
        AgentCard {
            name: name.into(),
            description: "extended".into(),
            version: "1.0".into(),
            supported_interfaces: vec![],
            capabilities: AgentCapabilities::default(),
            default_input_modes: vec![],
            default_output_modes: vec![],
            skills: vec![],
            provider: None,
            documentation_url: None,
            icon_url: None,
            security_schemes: None,
            security_requirements: None,
            signatures: None,
        }
    }

    fn extended_request() -> GetExtendedAgentCardRequest {
        GetExtendedAgentCardRequest { tenant: None }
    }

    #[tokio::test]
    async fn test_extended_agent_card_is_served_when_configured() {
        let handler = make_handler().with_extended_agent_card(extended_card("secret skills"));
        let card = handler
            .get_extended_agent_card(&ServiceParams::new(), extended_request())
            .await
            .unwrap();
        assert_eq!(card.name, "secret skills");
    }

    /// Configuring a card also declares the capability, so serving one and
    /// advertising it are not two things to remember.
    #[tokio::test]
    async fn test_configuring_an_extended_card_declares_the_capability() {
        let handler = make_handler().with_extended_agent_card(extended_card("x"));
        assert_eq!(handler.capabilities.extended_agent_card, Some(true));
    }

    /// A2A gives this condition its own code. Before #204 it reported
    /// `UNSUPPORTED_OPERATION`, which says the agent does not do extended
    /// cards at all rather than that this deployment has not configured one.
    #[tokio::test]
    async fn test_unconfigured_extended_card_reports_its_own_code() {
        let handler = make_handler().with_capabilities(AgentCapabilities {
            streaming: None,
            push_notifications: None,
            extensions: None,
            extended_agent_card: Some(true),
        });
        let error = handler
            .get_extended_agent_card(&ServiceParams::new(), extended_request())
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::EXTENDED_CARD_NOT_CONFIGURED);
        assert_ne!(error.code, error_code::UNSUPPORTED_OPERATION);
    }

    /// §3.3.4: `extendedAgentCard` "false or not present" MUST answer
    /// UNSUPPORTED_OPERATION. An embedder that never mentions extended cards
    /// (the default handler) does not support them, so it must not claim the
    /// card is merely unconfigured.
    #[tokio::test]
    async fn test_undeclared_and_unconfigured_extended_card_is_unsupported() {
        let error = make_handler()
            .get_extended_agent_card(&ServiceParams::new(), extended_request())
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);

        // The same when other capabilities are declared but this one is not.
        let error = make_handler()
            .with_capabilities(AgentCapabilities {
                streaming: Some(true),
                push_notifications: Some(false),
                extensions: None,
                extended_agent_card: None,
            })
            .get_extended_agent_card(&ServiceParams::new(), extended_request())
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
    }

    /// Undeclared stays permissive when a card is configured: replacing the
    /// capabilities after configuring a card (leaving the field `None`) must
    /// not stop the card from being served.
    #[tokio::test]
    async fn test_undeclared_but_configured_extended_card_is_still_served() {
        let card = make_handler()
            .with_extended_agent_card(extended_card("secret skills"))
            .with_capabilities(AgentCapabilities::default())
            .get_extended_agent_card(&ServiceParams::new(), extended_request())
            .await
            .unwrap();
        assert_eq!(card.name, "secret skills");
    }

    /// The capability gate from #203 runs first: a card declaring
    /// `extendedAgentCard: false` refuses before the configured/unconfigured
    /// distinction is even reached.
    #[tokio::test]
    async fn test_capability_gate_precedes_the_not_configured_check() {
        let handler = make_handler()
            .with_extended_agent_card(extended_card("x"))
            .with_capabilities(AgentCapabilities {
                streaming: None,
                push_notifications: None,
                extensions: None,
                extended_agent_card: Some(false),
            });
        let error = handler
            .get_extended_agent_card(&ServiceParams::new(), extended_request())
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
    }

    /// §12.4 fetches the extended card under a security scheme, so a
    /// resolver can vary what it reveals by caller.
    #[tokio::test]
    async fn test_resolver_sees_the_caller_params() {
        let handler = make_handler().with_extended_agent_card_resolver(|params: &ServiceParams| {
            let privileged = params.contains_key("x-privileged");
            Ok(extended_card(if privileged { "full" } else { "limited" }))
        });

        let card = handler
            .get_extended_agent_card(&ServiceParams::new(), extended_request())
            .await
            .unwrap();
        assert_eq!(card.name, "limited");

        let mut params = ServiceParams::new();
        params.insert("x-privileged".into(), vec!["yes".into()]);
        let card = handler
            .get_extended_agent_card(&params, extended_request())
            .await
            .unwrap();
        assert_eq!(card.name, "full");
    }
    // ---- A push after an acknowledged cancel (A2A cancel form), reproduced at 7b6de5d.
    // drive_execution applies an event and then pushes it (`send_execution_push`); a cancel_task that
    // runs completely in between is acknowledged before that push is POSTed. The window
    // is held open by a push configuration store whose `list` for the execution's artifact waits
    // until the cancel has returned (or 1 s has passed): a slow configuration store or webhook lookup.

    struct At10Executor {
        release: Arc<Notify>,
    }

    impl crate::AgentExecutor for At10Executor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let release = self.release.clone();
            let working = status_event(&ctx, TaskState::Working, None);
            let artifact = artifact_event(&ctx, "late", None);
            Box::pin(stream::unfold(0u8, move |step| {
                let (release, working, artifact) =
                    (release.clone(), working.clone(), artifact.clone());
                async move {
                    match step {
                        0 => Some((Ok(working), 1)),
                        1 => {
                            release.notified().await;
                            Some((Ok(artifact), 2))
                        }
                        _ => futures::future::pending().await,
                    }
                }
            }))
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            Box::pin(stream::once(async move {
                Ok(status_event(&ctx, TaskState::Canceled, None))
            }))
        }
    }

    /// Holds the first `list` after `armed` is set until `gate` is notified.
    struct At10GatedStore {
        inner: InMemoryPushConfigStore,
        armed: Arc<std::sync::atomic::AtomicBool>,
        entered: Arc<Notify>,
        gate: Arc<Notify>,
    }

    #[async_trait]
    impl crate::PushConfigStore for At10GatedStore {
        async fn save(
            &self,
            config: TaskPushNotificationConfig,
        ) -> Result<TaskPushNotificationConfig, A2AError> {
            self.inner.save(config).await
        }
        async fn get(
            &self,
            task_id: &str,
            config_id: &str,
        ) -> Result<TaskPushNotificationConfig, A2AError> {
            self.inner.get(task_id, config_id).await
        }
        async fn list(&self, task_id: &str) -> Result<Vec<TaskPushNotificationConfig>, A2AError> {
            if self.armed.swap(false, Ordering::SeqCst) {
                let wait = self.gate.notified();
                self.entered.notify_one();
                wait.await;
            }
            self.inner.list(task_id).await
        }
        async fn delete(&self, task_id: &str, config_id: &str) -> Result<(), A2AError> {
            self.inner.delete(task_id, config_id).await
        }
        async fn delete_all(&self, task_id: &str) -> Result<(), A2AError> {
            self.inner.delete_all(task_id).await
        }
    }

    /// The webhook: records each POST with the instant it arrived (before it answers).
    /// The typed extractor answers a body that is not a `StreamResponse` with a rejection.
    async fn at10_capture(
        State(sender): State<mpsc::UnboundedSender<(std::time::Instant, StreamResponse)>>,
        axum::Json(event): axum::Json<StreamResponse>,
    ) -> StatusCode {
        let at = std::time::Instant::now();
        sender.send((at, event)).unwrap();
        StatusCode::ACCEPTED
    }

    /// A push's wire key ("statusUpdate", "artifactUpdate", ...) with, for a status or task,
    /// its state; and whether that state is CANCELED.
    fn at10_kind(event: &StreamResponse) -> (String, bool) {
        let wire = serde_json::to_value(event).unwrap();
        let (key, body) = wire.as_object().unwrap().iter().next().unwrap();
        let state = body.pointer("/status/state");
        let kind = format!(
            "{key}{}",
            state.map(|s| format!("({s})")).unwrap_or_default()
        );
        let canceled = state == Some(&serde_json::to_value(TaskState::Canceled).unwrap());
        (kind, canceled)
    }

    /// A task store whose `begin_cancel` commits and then answers late: it signals
    /// `committed` and waits for `resume` before it returns.
    struct At10LateCancelStore {
        inner: InMemoryTaskStore,
        committed: Arc<Notify>,
        resume: Arc<Notify>,
    }

    #[async_trait]
    impl TaskStore for At10LateCancelStore {
        async fn create(&self, task: Task) -> Result<TaskVersion, A2AError> {
            self.inner.create(task).await
        }

        async fn update(&self, task: Task) -> Result<TaskVersion, A2AError> {
            self.inner.update(task).await
        }

        async fn get(&self, id: &str) -> Result<Option<Task>, A2AError> {
            self.inner.get(id).await
        }

        async fn list(&self, req: &ListTasksRequest) -> Result<ListTasksResponse, A2AError> {
            self.inner.list(req).await
        }

        async fn begin_cancel(&self, id: &str) -> Result<Task, A2AError> {
            let task = self.inner.begin_cancel(id).await?;
            let resume = self.resume.notified();
            self.committed.notify_one();
            resume.await;
            Ok(task)
        }
    }

    async fn at10_trial() -> (usize, usize, Vec<String>) {
        at10_trial_with(InMemoryTaskStore::new(), None).await
    }

    /// One trial. With `first_cancel`, a first cancel is started and left inside
    /// `begin_cancel` after its commit (`committed`), and the cancel that is measured is a
    /// second one of the same task; the first is let go (`resume`) once that has returned.
    async fn at10_trial_with(
        task_store: impl crate::TaskStore,
        first_cancel: Option<(Arc<Notify>, Arc<Notify>)>,
    ) -> (usize, usize, Vec<String>) {
        install_crypto_provider();
        let (sender, mut pushes) = mpsc::unbounded_channel();
        let app = Router::new()
            .route("/", post(at10_capture))
            .with_state(sender);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (shutdown, shutdown_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });
        let release = Arc::new(Notify::new());
        let (entered, gate) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let store = At10GatedStore {
            inner: InMemoryPushConfigStore::new(),
            armed: armed.clone(),
            entered: entered.clone(),
            gate: gate.clone(),
        };
        let handler = Arc::new(
            DefaultRequestHandler::new(
                At10Executor {
                    release: release.clone(),
                },
                task_store,
            )
            .with_push_notifications(
                store,
                crate::HttpPushSender::new(Some(crate::HttpPushSenderConfig {
                    validate_urls: false,
                    ..Default::default()
                })),
            ),
        );
        let mut request = SendMessageRequest {
            message: make_message(),
            configuration: None,
            metadata: None,
            tenant: None,
        };
        request.configuration = Some(SendMessageConfiguration {
            accepted_output_modes: None,
            task_push_notification_config: Some(TaskPushNotificationConfig {
                url: url.clone(),
                ..push_config("")
            }),
            history_length: None,
            return_immediately: None,
        });
        let mut stream = handler
            .send_streaming_message(&ServiceParams::new(), request)
            .await
            .unwrap();
        // the stream: the Task, then WORKING
        let task_id = loop {
            match timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
            {
                StreamResponse::StatusUpdate(u) if u.status.state == TaskState::Working => {
                    break u.task_id.clone();
                }
                _ => {}
            }
        };
        let _working_push = timeout(Duration::from_secs(5), pushes.recv())
            .await
            .unwrap()
            .unwrap();
        // the execution's next event: applied, then its push waits in `list`
        armed.store(true, Ordering::SeqCst);
        let in_list = entered.notified();
        release.notify_one();
        timeout(Duration::from_secs(5), in_list).await.unwrap();
        // with `first_cancel`: a cancel that has committed and not yet closed the gate
        let first = match &first_cancel {
            Some((committed, _)) => {
                let (h1, tid) = (handler.clone(), task_id.clone());
                let committed = committed.notified();
                let first = tokio::spawn(async move {
                    h1.cancel_task(
                        &ServiceParams::new(),
                        CancelTaskRequest {
                            id: tid,
                            metadata: None,
                            tenant: None,
                        },
                    )
                    .await
                });
                timeout(Duration::from_secs(5), committed).await.unwrap();
                Some(first)
            }
            None => None,
        };
        // the cancel, while that push is pending
        let h2 = handler.clone();
        let tid = task_id.clone();
        let returned = Arc::new(Notify::new());
        let returned_tx = returned.clone();
        let cancel = tokio::spawn(async move {
            let r = h2
                .cancel_task(
                    &ServiceParams::new(),
                    CancelTaskRequest {
                        id: tid,
                        metadata: None,
                        tenant: None,
                    },
                )
                .await;
            let ack = std::time::Instant::now();
            returned_tx.notify_one();
            (r, ack)
        });
        let _ = timeout(Duration::from_secs(1), returned.notified()).await;
        gate.notify_one();
        let (result, ack) = cancel.await.unwrap();
        assert_eq!(result.unwrap().status.state, TaskState::Canceled);
        if let (Some(first), Some((_, resume))) = (first, &first_cancel) {
            // the pending push decides before the first cancel goes on
            tokio::time::sleep(Duration::from_millis(100)).await;
            resume.notify_one();
            let first = timeout(Duration::from_secs(5), first).await.unwrap();
            assert_eq!(first.unwrap().unwrap().status.state, TaskState::Canceled);
        }
        // collect the pushes that follow, with their arrival instants
        let mut kinds = Vec::new();
        let (mut late_other, mut late_canceled) = (0, 0);
        while let Ok(Some((at, event))) = timeout(Duration::from_millis(500), pushes.recv()).await {
            let (kind, canceled) = at10_kind(&event);
            let late = at > ack;
            late_canceled += usize::from(late && canceled);
            late_other += usize::from(late && !canceled);
            kinds.push(format!("{kind}{}", if late { "@late" } else { "" }));
        }
        let _ = shutdown.send(());
        let _ = server.await;
        (late_other, late_canceled, kinds)
    }

    /// AT-10 (A2A cancel form): after cancel_task has returned the CANCELED task, no event of the task other than
    /// CANCELED is POSTed to the client's webhook. 4 trials: the store holds the window open, so each trial decides.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn at10_no_push_after_the_cancel_returned() {
        let mut failed = 0;
        for i in 0..4 {
            let (late_other, late_canceled, kinds) = at10_trial().await;
            println!(
                "AT10 trial {i}: late_non_canceled={late_other} late_canceled={late_canceled} pushes={kinds:?}"
            );
            failed += usize::from(late_other > 0);
        }
        println!("AT10 trials with a non-CANCELED push after the cancel returned: {failed} of 4");
        assert_eq!(
            failed, 0,
            "a push of the task was POSTed after its cancel was acknowledged"
        );
    }

    /// The same for a second cancel of a task whose first cancel has committed CANCELED and
    /// not yet closed the push gate: the second one is acknowledged at once, and no event of
    /// the task other than CANCELED is POSTed after it returned.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn at10_no_push_after_a_second_cancel_returned() {
        let mut failed = 0;
        for i in 0..4 {
            let (committed, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
            let store = At10LateCancelStore {
                inner: InMemoryTaskStore::new(),
                committed: committed.clone(),
                resume: resume.clone(),
            };
            let (late_other, late_canceled, kinds) =
                at10_trial_with(store, Some((committed, resume))).await;
            println!(
                "AT10 second cancel, trial {i}: late_non_canceled={late_other} late_canceled={late_canceled} pushes={kinds:?}"
            );
            failed += usize::from(late_other > 0);
        }
        println!(
            "AT10 trials with a non-CANCELED push after the second cancel returned: {failed} of 4"
        );
        assert_eq!(
            failed, 0,
            "a push of the task was POSTed after a second cancel was acknowledged"
        );
    }

    fn at10_store(armed: bool) -> At10GatedStore {
        At10GatedStore {
            inner: InMemoryPushConfigStore::new(),
            armed: Arc::new(std::sync::atomic::AtomicBool::new(armed)),
            entered: Arc::new(Notify::new()),
            gate: Arc::new(Notify::new()),
        }
    }

    /// The test double: unarmed, every method is its inner store's; armed, the first `list`
    /// waits for `gate`, then answers and disarms.
    #[tokio::test]
    async fn at10_gated_store_forwards_and_holds_one_list() {
        let store = at10_store(false);
        let saved = store.save(push_config("t-store")).await.unwrap();
        assert_eq!(store.get("t-store", "cfg-1").await.unwrap(), saved);
        assert_eq!(store.list("t-store").await.unwrap(), vec![saved.clone()]);
        store.delete("t-store", "cfg-1").await.unwrap();
        assert!(store.list("t-store").await.unwrap().is_empty());
        store.save(push_config("t-store")).await.unwrap();
        store.delete_all("t-store").await.unwrap();
        assert!(store.list("t-store").await.unwrap().is_empty());

        store.armed.store(true, Ordering::SeqCst);
        let mut list = std::pin::pin!(store.list("t-store"));
        assert!(futures::poll!(&mut list).is_pending());
        timeout(Duration::from_secs(1), store.entered.notified())
            .await
            .unwrap();
        store.gate.notify_one();
        assert!(list.await.unwrap().is_empty());
        assert!(!store.armed.load(Ordering::SeqCst));
    }

    /// An execution's push with a configuration store but no sender: nothing is
    /// sent and the configurations are not looked up.
    #[tokio::test]
    async fn at10_execution_push_without_a_sender_looks_up_nothing() {
        let active = ActiveExecution::new(task_with_history("t-gate", "c-gate", 0));
        let store = at10_store(true);
        let event = StreamResponse::Task(task_with_history("t-gate", "c-gate", 0));
        send_execution_push(&active, "t-gate", Some(&store), None, &event)
            .await
            .unwrap();
        assert!(
            store.armed.load(Ordering::SeqCst),
            "the configurations were looked up"
        );
    }

    /// The push gate: open, the configured push is handed to the sender (whose URL check
    /// refuses the loopback target, so the error shows the attempt); closed, as after a
    /// cancel, the push is skipped after the lookup.
    #[tokio::test]
    async fn at10_execution_push_is_skipped_once_the_gate_is_closed() {
        install_crypto_provider();
        let sender = crate::HttpPushSender::new(None);
        let event = StreamResponse::Task(task_with_history("t-gate", "c-gate", 0));
        let config = TaskPushNotificationConfig {
            url: "http://127.0.0.1:1/".into(),
            ..push_config("t-gate")
        };
        for closed in [false, true] {
            let active = ActiveExecution::new(task_with_history("t-gate", "c-gate", 0));
            active.push_gate.store(closed, Ordering::SeqCst);
            let store = at10_store(false);
            store.save(config.clone()).await.unwrap();
            let result =
                send_execution_push(&active, "t-gate", Some(&store), Some(&sender), &event).await;
            assert_eq!(
                result.is_ok(),
                closed,
                "gate closed: {closed}, result: {result:?}"
            );
        }
    }

    /// A cancel closes the push gate of the task's execution.
    #[tokio::test]
    async fn at10_cancel_closes_the_push_gate() {
        let release = Arc::new(Notify::new());
        let handler = DefaultRequestHandler::new(
            At10Executor {
                release: release.clone(),
            },
            InMemoryTaskStore::new(),
        );
        let mut stream = handler
            .send_streaming_message(
                &ServiceParams::new(),
                SendMessageRequest {
                    message: make_message(),
                    configuration: None,
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        let task_id = loop {
            match timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
            {
                StreamResponse::StatusUpdate(u) if u.status.state == TaskState::Working => {
                    break u.task_id.clone();
                }
                _ => {}
            }
        };
        let active = handler.execution_manager.get(&task_id).await.unwrap();
        assert!(!active.push_gate.load(Ordering::SeqCst));
        let canceled = handler
            .cancel_task(
                &ServiceParams::new(),
                CancelTaskRequest {
                    id: task_id,
                    metadata: None,
                    tenant: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(canceled.status.state, TaskState::Canceled);
        assert!(active.push_gate.load(Ordering::SeqCst));
    }
}

#[cfg(test)]
mod lag_coverage_tests {
    use super::*;
    use futures::StreamExt;

    #[tokio::test]
    async fn test_subscription_lag_is_reported_as_a_sanitized_internal_error() {
        // A subscriber that falls behind the active execution gets a generic
        // INTERNAL_ERROR rather than the broadcast internals, and the stream
        // terminates instead of spinning on a lost buffer.
        let (sender, receiver) = broadcast::channel(1);

        for sequence in 0..4 {
            let _ = sender.send(ExecutionEvent {
                sequence,
                result: Ok(StreamResponse::Message(a2a::Message {
                    message_id: "lag-probe".to_string(),
                    role: a2a::Role::Agent,
                    parts: Vec::new(),
                    context_id: None,
                    task_id: None,
                    metadata: None,
                    extensions: None,
                    reference_task_ids: None,
                })),
            });
        }

        let mut stream = subscription_stream(receiver, None, 0);
        let item = stream.next().await.expect("lagged item");

        let error = item.expect_err("lag must surface as an error");
        assert_eq!(error.code, a2a::error_code::INTERNAL_ERROR);
        assert_eq!(error.message, "Internal error");

        // `done` is set on lag, so the stream ends rather than repeating.
        assert!(stream.next().await.is_none());
    }
}
