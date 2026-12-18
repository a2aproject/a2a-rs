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
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{RwLock, broadcast, mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::compat;
use crate::executor::{Admission, Delivery, Input, InputSender, InputView, input_channel};
use crate::middleware::{CallContext, ServiceParams};
use crate::pagination::{resolve_page_offset, resolve_page_size};
use crate::task_store::{StoredTask, apply_history_length};
use crate::user_artifacts;
use crate::writer::{
    Committed, Mutation, Precondition, TaskLock, TaskLocks, TaskWriter, check_generation,
};

mod live;

const EXECUTION_BUFFER_CAPACITY: usize = 32;

/// How many of its latest task events a task's channel keeps for the streams
/// that resume (§2.7).
const REPLAY_CAPACITY: usize = 64;

/// The most a task's channel keeps for them, as JSON: an event that does not
/// fit is not kept, and a stream that resumes past it opens with the task.
const REPLAY_BYTES: usize = 1 << 20;

/// How long a long-poll `GetTask` waits by default; see
/// [`DefaultRequestHandler::with_long_poll_timeout`].
const DEFAULT_LONG_POLL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long before the caller's deadline a long-poll returns.
const LONG_POLL_DEADLINE_MARGIN: Duration = Duration::from_secs(1);

/// How long a reply waits, by default, for the turn that asked for input to
/// end its stream; see [`DefaultRequestHandler::with_input_required_grace`].
const DEFAULT_INPUT_REQUIRED_GRACE: Duration = Duration::from_secs(5);

/// A started execution: the task's id, the task as the execution starts
/// from it, and the execution's events.
type StartedExecution = (
    TaskId,
    Task,
    BoxStream<'static, Result<StreamResponse, A2AError>>,
);

/// What a task's channel carries to the task's streams.
#[derive(Clone)]
enum ChannelEvent {
    /// An event of the task, as stored, or an error.
    Item(Result<StreamResponse, A2AError>),
    /// A turn starts from this task: a 1.0 stream takes it as the task the
    /// turn found, as it took a snapshot of each turn before.
    TurnStarted(Task),
    /// A run of the turn is over: the requests whose input it ran end their
    /// 1.0 and blocking streams, as does a stream with no request of its own.
    /// `None`: the turn is over and its execution deregistered, which ends
    /// them all.
    TurnEnded(Option<Vec<RequestId>>),
    /// A run's `Message` answer (§3.1.2): it ends the stream of each request
    /// whose input the run ran. The task's other 1.1 streams skip it.
    Answer(Vec<RequestId>, Message),
}

/// A request that starts a turn or sends an input to one. Its stream follows
/// the runs that take its input.
type RequestId = u64;

fn new_request_id() -> RequestId {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Whether a stream follows the run that served `served`: its own request is
/// one of them, or it has none and follows whatever turn it joined. Only a 1.0
/// or blocking stream joins a run that way.
fn follows(own: Option<RequestId>, policy: ClosePolicy, served: &[RequestId]) -> bool {
    match own {
        Some(own) => served.contains(&own),
        None => policy != ClosePolicy::Terminal,
    }
}

/// A task's channel (§2.4): one for all the task's turns and streams. It
/// stays open while an execution runs or a stream follows the task.
struct TaskChannel {
    sender: broadcast::Sender<ChannelEvent>,
    /// The latest task events sent, for the streams that resume. Events are
    /// kept and sent, and streams resume, under its lock.
    kept: Mutex<Kept>,
}

/// The task events a channel keeps: the latest, within `REPLAY_CAPACITY`
/// events and `REPLAY_BYTES`, with no gap between them.
#[derive(Default)]
struct Kept {
    events: VecDeque<StreamResponse>,
    /// The size of each of `events`, and their sum.
    sizes: VecDeque<usize>,
    bytes: usize,
}

impl Kept {
    fn clear(&mut self) {
        self.events.clear();
        self.sizes.clear();
        self.bytes = 0;
    }

    fn pop_front(&mut self) {
        self.events.pop_front();
        self.bytes -= self.sizes.pop_front().unwrap_or(0);
    }

    /// Keeps `event`, of `size` bytes, dropping the oldest events to make
    /// room. A whole task covers the events before it.
    fn push(&mut self, event: StreamResponse, size: usize) {
        if matches!(event, StreamResponse::Task(_)) || size > REPLAY_BYTES {
            self.clear();
        }
        if size > REPLAY_BYTES {
            return;
        }
        while self.events.len() == REPLAY_CAPACITY || self.bytes + size > REPLAY_BYTES {
            self.pop_front();
        }
        self.events.push_back(event);
        self.sizes.push_back(size);
        self.bytes += size;
    }
}

/// An event's size as JSON, counted as it is written.
fn json_size(event: &StreamResponse) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    // An event that will not serialize counts as far as it got.
    let _ = serde_json::to_writer(&mut count, event);
    count.0
}

/// The open task channels.
#[derive(Default)]
struct TaskChannels {
    channels: Mutex<HashMap<TaskId, HeldChannel>>,
}

/// A task's channel and the number of holds that keep it open.
struct HeldChannel {
    channel: Arc<TaskChannel>,
    holds: usize,
}

impl TaskChannels {
    fn lock(&self) -> MutexGuard<'_, HashMap<TaskId, HeldChannel>> {
        self.channels.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds the task's channel open, opening it if needed.
    fn hold(self: &Arc<Self>, task_id: &str) -> ChannelHold {
        let mut channels = self.lock();
        let held = channels.entry(task_id.to_owned()).or_insert_with(|| {
            let (sender, _) = broadcast::channel(EXECUTION_BUFFER_CAPACITY);
            let kept = Mutex::new(Kept::default());
            HeldChannel {
                channel: Arc::new(TaskChannel { sender, kept }),
                holds: 0,
            }
        });
        held.holds += 1;
        ChannelHold {
            channel: Arc::clone(&held.channel),
            channels: Arc::clone(self),
            task_id: task_id.to_owned(),
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
}

/// Keeps a task's channel open; the last hold dropped closes it.
struct ChannelHold {
    channels: Arc<TaskChannels>,
    task_id: TaskId,
    channel: Arc<TaskChannel>,
}

impl ChannelHold {
    fn subscribe(&self) -> broadcast::Receiver<ChannelEvent> {
        self.channel.sender.subscribe()
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.channel
            .kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends the event to the task's streams, and keeps a task event for the
    /// streams that resume, whether or not any stream listens now.
    fn send(&self, event: ChannelEvent) {
        let size = match &event {
            ChannelEvent::Item(Ok(item)) if generation_of(item).is_some() => Some(json_size(item)),
            _ => None,
        };
        let mut kept = self.kept();
        if let (ChannelEvent::Item(Ok(item)), Some(size)) = (&event, size) {
            kept.push(item.clone(), size);
        }
        if self.channel.sender.receiver_count() > 0 {
            let _ = self.channel.sender.send(event);
        }
    }

    /// A receiver for a stream that resumes after `seen`, and the kept
    /// events that follow `seen`, if the channel kept every one since.
    /// Taken together, so the stream neither misses nor repeats an event.
    fn resume(
        &self,
        seen: i64,
    ) -> (
        broadcast::Receiver<ChannelEvent>,
        Option<Vec<StreamResponse>>,
    ) {
        let kept = self.kept();
        (self.subscribe(), missed(&kept.events, seen))
    }
}

impl Drop for ChannelHold {
    fn drop(&mut self) {
        let mut channels = self.channels.lock();
        // Holds are counted under the map's lock, so two dropped at once
        // cannot both see the other: the last one removes the channel.
        if let Some(held) = channels.get_mut(&self.task_id) {
            held.holds -= 1;
            if held.holds == 0 {
                channels.remove(&self.task_id);
            }
        }
    }
}

/// The events of `kept` after generation `seen`, if they run on from it with
/// no gap; `None` if `kept` does not reach back to it or has none after it.
fn missed(kept: &VecDeque<StreamResponse>, seen: i64) -> Option<Vec<StreamResponse>> {
    let first = kept
        .iter()
        .position(|event| generation_of(event) == seen.checked_add(1))?;
    let missed: Vec<_> = kept.iter().skip(first).cloned().collect();
    let gapless = missed
        .iter()
        .zip(seen + 1..)
        .all(|(event, generation)| generation_of(event) == Some(generation));
    gapless.then_some(missed)
}

/// Where a stream starts on its task's channel.
enum Start {
    /// With the task as read once the stream subscribed: the stream opens
    /// with it and drops the events it covers.
    Snapshot(Box<Task>),
    /// After this generation, which the caller has already.
    After(i64),
    /// With the events the caller missed, kept by the channel, then after
    /// the last of them.
    Replay(Vec<StreamResponse>),
}

/// When a stream ends besides at a terminal state, a `Message` answer, an
/// error or a lag.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ClosePolicy {
    /// At the end of its run too: a blocking `SendMessage`.
    Turn,
    /// At an interrupted state or the end of its run too: a 1.0 stream.
    Interrupted,
    /// Nowhere else: a 1.1 stream carries the task's next turns (STR-2).
    Terminal,
}

impl ClosePolicy {
    fn for_version(version: A2AVersion) -> Self {
        if compat::closes_stream_when_interrupted(version) {
            ClosePolicy::Interrupted
        } else {
            ClosePolicy::Terminal
        }
    }

    /// Whether the stream ends at `event`.
    fn closes_at(self, event: &StreamResponse) -> bool {
        is_terminal_event(event)
            || (self == ClosePolicy::Interrupted && is_interrupted_event(event))
    }
}

/// A stream's place on its task's channel. Taken before the task is read,
/// so the stream misses no event published after the read.
struct Subscription {
    /// Keeps the channel open while the stream lives.
    _hold: ChannelHold,
    receiver: broadcast::Receiver<ChannelEvent>,
}

impl Subscription {
    /// Whether anything reached the task's channel since the subscription.
    fn has_news(&self) -> bool {
        !self.receiver.is_empty()
    }

    /// `own` is the request the stream answers, if any.
    fn into_stream(
        self,
        start: Start,
        policy: ClosePolicy,
        own: Option<RequestId>,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        subscription_stream(self, start, policy, own)
    }
}

#[derive(Default)]
struct ActiveExecutionState {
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
    /// The request that started the turn.
    id: RequestId,
    /// The task's channel, which the turn publishes to.
    channel: ChannelHold,
    state: RwLock<ActiveExecutionState>,
    /// The running turn's `ExecutorContext::cancel`.
    cancel: CancellationToken,
    turn: watch::Sender<Turn>,
    /// Where an input for the running turn goes: to its driver, which saves
    /// it in order with the executor's events.
    requests: mpsc::UnboundedSender<InputRequest>,
    /// The driver's end of `requests`, until it takes it.
    intake: Mutex<Option<mpsc::UnboundedReceiver<InputRequest>>>,
}

/// An input for a running turn, which its driver saves and delivers.
struct Submission {
    input: Input,
    mutations: Vec<Mutation>,
    precondition: Precondition,
    delivery: Delivery,
    /// The request's push config, saved before the input so the webhook gets
    /// the input's own events.
    push_config: Option<TaskPushNotificationConfig>,
}

/// A [`Submission`] on its way to the driver.
struct InputRequest {
    submission: Submission,
    reply: oneshot::Sender<InputReply>,
    claim: Claim,
}

/// Who has an input request: nobody yet, its driver, or its caller, who gave
/// up. The first to take it has it, so an input is saved if and only if its
/// caller waits for the answer.
#[derive(Clone, Default)]
struct Claim(Arc<AtomicU8>);

impl Claim {
    const OPEN: u8 = 0;
    const DRIVER: u8 = 1;
    const GAVE_UP: u8 = 2;

    /// The driver takes the request: false if its caller gave up first.
    fn take(&self) -> bool {
        self.set_if_open(Self::DRIVER)
    }

    /// The caller gives up: false if the driver has the request, which it
    /// answers.
    fn give_up(&self) -> bool {
        self.set_if_open(Self::GAVE_UP)
    }

    fn set_if_open(&self, to: u8) -> bool {
        let open = Self::OPEN;
        let taken = self
            .0
            .compare_exchange(open, to, Ordering::AcqRel, Ordering::Acquire);
        taken.is_ok()
    }
}

/// A caller's side of an input request that ends however its call does.
struct GiveUpOnDrop(Claim);

impl Drop for GiveUpOnDrop {
    fn drop(&mut self) {
        self.0.give_up();
    }
}

enum InputReply {
    /// The task as saved, or why the input was not.
    Saved(Box<Result<Task, A2AError>>),
    /// The turn ended before it could take the input.
    Over,
}

/// What a turn's driver takes in besides the executor's events.
struct Intake {
    requests: mpsc::UnboundedReceiver<InputRequest>,
    /// Feeds the running executor's `ExecutorContext::inputs`.
    inputs: InputSender,
    /// The request whose input started the running executor.
    starter: RequestId,
    /// The requests whose input went to the running executor live.
    delivered: Vec<RequestId>,
    /// Saved for the executor after this one, in the order saved.
    next: Vec<Input>,
    /// What the request saved, which the driver publishes before the first
    /// run's events. The message's `MessageUpdate` reaches the task's streams
    /// ahead of the turn's events (§2.6); `compat` keeps it from 1.0 callers.
    opening: Vec<StreamResponse>,
}

impl Intake {
    /// The requests the running executor serves: the one that started it, and
    /// those whose live input it has read, which is all but `unread`.
    fn served(&self, unread: &[RequestId]) -> Vec<RequestId> {
        let taken = self.delivered.iter().filter(|id| !unread.contains(id));
        std::iter::once(self.starter)
            .chain(taken.copied())
            .collect()
    }

    /// As [`served`](Self::served), for the executor as it runs.
    fn served_now(&self) -> Vec<RequestId> {
        self.served(&self.inputs.unread_origins())
    }
}

impl ActiveExecution {
    /// `snapshot` is `None` for a task its first event has yet to create.
    fn new(channel: ChannelHold, snapshot: Option<Task>) -> Arc<Self> {
        let (requests, intake) = mpsc::unbounded_channel();
        Arc::new(Self {
            id: new_request_id(),
            channel,
            state: RwLock::new(ActiveExecutionState {
                snapshot_task: snapshot,
            }),
            cancel: CancellationToken::new(),
            turn: watch::Sender::new(Turn::Working),
            requests,
            intake: Mutex::new(Some(intake)),
        })
    }

    /// The driver's end of the input requests. Once only.
    fn take_intake(&self) -> mpsc::UnboundedReceiver<InputRequest> {
        let mut intake = self.intake.lock().unwrap_or_else(PoisonError::into_inner);
        intake.take().expect("an execution has one driver")
    }

    /// The turn goes back to work when its driver runs the executor again,
    /// for input that arrived while the last run ended. A reply that waited
    /// for the turn to give way is then input to a turn that works.
    fn resume_work(&self) {
        self.turn.send_if_modified(|turn| {
            let resumed = matches!(*turn, Turn::Asked | Turn::Published { .. });
            if resumed {
                *turn = Turn::Working;
            }
            resumed
        });
    }

    /// Has the turn's driver save the input and deliver it, and waits for
    /// that, until `deadline` at most: a caller that gave up has its input
    /// left unsaved. Once the driver has the input, it is saved and the
    /// caller is told so, however long that takes. The task as saved, or
    /// `None` if the turn ended first: it takes no input, and nothing is
    /// saved.
    async fn submit(
        &self,
        submission: Submission,
        deadline: Option<Instant>,
    ) -> Result<Option<Task>, A2AError> {
        let too_late = || {
            crate::sanitized_internal_error("the turn took no input before the caller's deadline")
        };
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(too_late());
        }
        let (reply, mut answer) = oneshot::channel();
        let claim = Claim::default();
        let _gives_up = GiveUpOnDrop(claim.clone());
        let request = InputRequest {
            submission,
            reply,
            claim: claim.clone(),
        };
        let in_progress = || {
            A2AError::invalid_request(format!(
                "task execution is already in progress: {}",
                self.channel.task_id
            ))
        };
        if self.requests.send(request).is_err() {
            // The driver closed its end, after it deregistered the execution,
            // or its executor panicked.
            return match *self.turn.borrow() {
                Turn::Over => Ok(None),
                _ => Err(in_progress()),
            };
        }
        let answer = match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, &mut answer).await {
                Ok(answer) => answer,
                Err(_) => {
                    if claim.give_up() {
                        return Err(too_late());
                    }
                    // The driver has it: the answer is on its way.
                    answer.await
                }
            },
            None => answer.await,
        };
        match answer {
            Ok(InputReply::Saved(saved)) => (*saved).map(Some),
            Ok(InputReply::Over) => Ok(None),
            // The driver is gone with the request: its executor panicked.
            Err(_) => Err(in_progress()),
        }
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

    #[cfg(test)]
    fn subscribe(&self) -> broadcast::Receiver<ChannelEvent> {
        self.channel.subscribe()
    }

    async fn publish(
        &self,
        result: Result<&StreamResponse, &A2AError>,
        snapshot_task: Option<Task>,
    ) {
        self.publish_for(result, snapshot_task, &[self.id]).await;
    }

    /// As [`publish`](Self::publish), for a run that serves `served`: a
    /// `Message` it yields answers them.
    async fn publish_for(
        &self,
        result: Result<&StreamResponse, &A2AError>,
        snapshot_task: Option<Task>,
        served: &[RequestId],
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
        // Under the lock, so events reach the channel in publishing order.
        self.channel.send(match result {
            Ok(StreamResponse::Message(message)) => {
                ChannelEvent::Answer(served.to_vec(), message.clone())
            }
            _ => ChannelEvent::Item(result.cloned().map_err(Clone::clone)),
        });
    }

    /// Tells the task's streams that the turn is over, unless the task has
    /// ended: nothing follows its terminal event.
    async fn end_turn(&self) {
        if !self.snapshot_is_terminal().await {
            self.channel.send(ChannelEvent::TurnEnded(None));
        }
    }

    /// Tells the streams of `served` that their run is over, and the turn
    /// goes on with another.
    async fn end_run(&self, served: Vec<RequestId>) {
        if !self.snapshot_is_terminal().await {
            self.channel.send(ChannelEvent::TurnEnded(Some(served)));
        }
    }

    /// Whether the task exists yet: a new task's first event creates it.
    async fn has_task(&self) -> bool {
        self.state.read().await.snapshot_task.is_some()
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
    /// One channel per task with a registered execution or a stream.
    channels: Arc<TaskChannels>,
    /// One admission lock per task with a message in admission: a message
    /// that continues a task reads the task and registers its execution under
    /// it, so no other turn of that task can run between the read and the
    /// registration.
    admissions: Arc<TaskLocks>,
}

impl ExecutionManager {
    async fn admit(&self, task_id: &str) -> TaskLock {
        self.admissions.lock(task_id).await
    }

    async fn start(
        &self,
        task_id: TaskId,
        snapshot: Option<Task>,
    ) -> Result<Arc<ActiveExecution>, A2AError> {
        let mut executions = self.executions.write().await;
        if executions.contains_key(&task_id) {
            return Err(A2AError::invalid_request(format!(
                "task execution is already in progress: {task_id}"
            )));
        }

        let active = ActiveExecution::new(self.channels.hold(&task_id), snapshot.clone());
        executions.insert(task_id.clone(), active.clone());
        // Before the executor runs, so ahead of all its events.
        if let Some(task) = snapshot {
            active.channel.send(ChannelEvent::TurnStarted(task));
        }
        Ok(active)
    }

    async fn get(&self, task_id: &str) -> Option<Arc<ActiveExecution>> {
        let executions = self.executions.read().await;
        executions.get(task_id).cloned()
    }

    /// A place on the task's channel, for a stream of any kind (§2.4). Take
    /// it before reading the task the stream starts from.
    fn subscribe(&self, task_id: &str) -> Subscription {
        let hold = self.channels.hold(task_id);
        let receiver = hold.subscribe();
        Subscription {
            _hold: hold,
            receiver,
        }
    }

    /// A place on the task's channel for a stream that resumes after
    /// `seen`, and the events it missed, if the channel kept them all.
    fn resume(&self, task_id: &str, seen: i64) -> (Subscription, Option<Vec<StreamResponse>>) {
        let hold = self.channels.hold(task_id);
        let (receiver, missed) = hold.resume(seen);
        let subscription = Subscription {
            _hold: hold,
            receiver,
        };
        (subscription, missed)
    }

    async fn finish(&self, task_id: &str, active: &Arc<ActiveExecution>) {
        let mut executions = self.executions.write().await;
        let should_remove = executions
            .get(task_id)
            .is_some_and(|current| Arc::ptr_eq(current, active));
        if should_remove {
            executions.remove(task_id);
        }
        // Before `Over`: the next turn's streams subscribe after it, so they
        // never see this turn end.
        let over = *active.turn.borrow() == Turn::Over;
        if !over {
            active.end_turn().await;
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

/// A cancel of a task between turns, which publishes its items to the task's
/// channel itself (§3.5.2: events are broadcast to all active streams for a
/// task). Unless they end with a terminal event or an error, the committed
/// CANCELED follows when it is dropped, however the cancel ends, as
/// `FinishCancelOnDrop` publishes it to an attached execution on every exit.
struct ParkedCancel {
    channel: ChannelHold,
    /// A terminal event or an error was published.
    closed: bool,
    /// The committed CANCELED.
    canceled: StreamResponse,
}

impl ParkedCancel {
    fn publish(&mut self, item: Result<StreamResponse, A2AError>) {
        self.closed |= match &item {
            Ok(event) => is_terminal_event(event),
            Err(_) => true,
        };
        self.channel.send(ChannelEvent::Item(item));
    }
}

impl Drop for ParkedCancel {
    fn drop(&mut self) {
        if !self.closed {
            let canceled = self.canceled.clone();
            self.channel.send(ChannelEvent::Item(Ok(canceled)));
        }
    }
}

/// Complete an attached execution when cancellation exits after `begin_cancel`
/// returned the committed final state, including when its future is dropped.
struct FinishCancelOnDrop {
    manager: Arc<ExecutionManager>,
    active: Option<Arc<ActiveExecution>>,
    task: Task,
    /// The committed CANCELED.
    canceled: StreamResponse,
    armed: bool,
    runtime: Option<tokio::runtime::Handle>,
}

impl FinishCancelOnDrop {
    async fn finish(&mut self, publish_canceled: bool) {
        if self.armed {
            if let Some(active) = &self.active {
                if publish_canceled {
                    active
                        .publish(Ok(&self.canceled), Some(self.task.clone()))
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
    canceled: StreamResponse,
) {
    let active = match active {
        Some(active) => Some(active),
        None => manager.get(&task.id).await,
    };
    if let Some(active) = active {
        active.cancel.cancel();
        active.publish(Ok(&canceled), Some(task.clone())).await;
        manager.finish(&task.id, &active).await;
    }
}

impl Drop for FinishCancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            let manager = self.manager.clone();
            let active = self.active.take();
            let task = self.task.clone();
            let canceled = self.canceled.clone();
            if let Some(runtime) = &self.runtime {
                runtime.spawn(finish_cancel(manager, active, task, canceled));
            }
        }
    }
}

struct ExecutionRuntime {
    executor: Arc<dyn crate::AgentExecutor>,
    task_store: Arc<dyn crate::TaskStore>,
    writer: Arc<TaskWriter>,
    push_config_store: Option<Arc<dyn crate::PushConfigStore>>,
    push_worker: Option<Arc<crate::push::PushWorker>>,
    execution_manager: Arc<ExecutionManager>,
    input_required_grace: Duration,
}

struct SubscriptionState {
    subscription: Subscription,
    snapshot_task: Option<Task>,
    /// The kept events a resumed stream opens with.
    replay: VecDeque<StreamResponse>,
    /// The generation the stream covers: a live event at or below it is
    /// already in what the stream has.
    from: i64,
    policy: ClosePolicy,
    /// The request the stream answers, if it has one.
    own: Option<RequestId>,
    done: bool,
}

fn is_terminal_event(event: &StreamResponse) -> bool {
    match event {
        StreamResponse::Task(task) => task.status.state.is_terminal(),
        StreamResponse::StatusUpdate(update) => update.status.state.is_terminal(),
        _ => false,
    }
}

fn is_interrupted_event(event: &StreamResponse) -> bool {
    let state = match event {
        StreamResponse::Task(task) => &task.status.state,
        StreamResponse::StatusUpdate(update) => &update.status.state,
        _ => return false,
    };
    matches!(state, TaskState::InputRequired | TaskState::AuthRequired)
}

/// The task's generation after the change an event reports, if it has one.
fn generation_of(event: &StreamResponse) -> Option<i64> {
    match event {
        StreamResponse::Task(task) => task.generation,
        StreamResponse::StatusUpdate(update) => update.generation,
        StreamResponse::ArtifactUpdate(update) => update.generation,
        StreamResponse::MessageUpdate(update) => update.generation,
        _ => None,
    }
}

/// An executor yields only agent payloads: a `MessageUpdate` or `Error` is
/// the server's to send, so one from the executor is an invalid response.
fn agent_payload(event: StreamResponse) -> Result<StreamResponse, A2AError> {
    match event {
        StreamResponse::Task(_)
        | StreamResponse::Message(_)
        | StreamResponse::StatusUpdate(_)
        | StreamResponse::ArtifactUpdate(_) => Ok(event),
        _ => Err(A2AError::invalid_agent_response()),
    }
}

fn task_id_for_event(event: &StreamResponse) -> Option<&str> {
    match event {
        StreamResponse::Task(task) => Some(&task.id),
        StreamResponse::StatusUpdate(update) => Some(&update.task_id),
        StreamResponse::ArtifactUpdate(update) => Some(&update.task_id),
        _ => None,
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

/// Hands `event` to the push worker for each of the task's webhooks, after
/// it is persisted and published. A push problem never fails the caller.
async fn queue_push(
    task_id: &str,
    push_config_store: Option<&dyn crate::PushConfigStore>,
    push_worker: Option<&crate::push::PushWorker>,
    event: &StreamResponse,
) {
    let (Some(push_config_store), Some(push_worker)) = (push_config_store, push_worker) else {
        return;
    };
    match push_config_store.list(task_id).await {
        Ok(configs) => push_worker.enqueue(task_id, configs, event).await,
        Err(error) => {
            tracing::error!(%task_id, %error, "push configs unavailable; event not pushed")
        }
    }
}

/// A new task, not saved yet. The executor's first task, status or artifact
/// event saves it; a Message answer leaves nothing behind.
struct PendingTask {
    /// SUBMITTED, with the client's message as its history.
    task: Task,
    /// The push config the request carried, saved with the task.
    push_config: Option<TaskPushNotificationConfig>,
    /// The client's artifacts, applied after the message (A2A 1.1).
    artifact_updates: Vec<TaskArtifactUpdateEvent>,
}

/// Saves a new task as its first event leaves it, and returns it as created
/// too. The request's push config is saved first, so that event's own push
/// reaches it.
async fn create_task(
    runtime: &ExecutionRuntime,
    pending: PendingTask,
    first: Mutation,
) -> Result<(Task, Committed), A2AError> {
    let store = runtime.task_store.as_ref();
    // The message is the task's history; the client's artifacts follow it.
    let client_artifacts = pending.artifact_updates.into_iter();
    let mutations = client_artifacts
        .map(Mutation::ClientArtifact)
        .chain([first])
        .collect();
    let Some(config) = pending.push_config else {
        return runtime.writer.create(store, pending.task, mutations).await;
    };
    let push_config_store = runtime
        .push_config_store
        .as_deref()
        .ok_or_else(A2AError::push_notification_not_supported)?;
    let config_task_id = config.task_id.clone();
    push_config_store.save(config).await?;
    match runtime.writer.create(store, pending.task, mutations).await {
        Ok(created) => Ok(created),
        Err(error) => {
            let _ = push_config_store.delete_all(&config_task_id).await;
            Err(error)
        }
    }
}

/// Publishes and pushes the events a write has before its own: the client's
/// artifacts a new task is created with.
async fn publish_client_artifacts(
    runtime: &ExecutionRuntime,
    task_id: &str,
    active: &ActiveExecution,
    committed: &Committed,
) {
    let leading = committed
        .events
        .split_last()
        .map_or(&[][..], |(_, rest)| rest);
    for event in leading {
        active.publish(Ok(event), None).await;
        queue_push(
            task_id,
            runtime.push_config_store.as_deref(),
            runtime.push_worker.as_deref(),
            event,
        )
        .await;
    }
}

/// The task an execution that failed midway leaves behind: FAILED, so a
/// caller polling `GetTask` or listing tasks sees it end. The status message
/// is the sanitized error; the error itself still reaches the live
/// subscribers. A task already terminal (canceled meanwhile) is left alone.
async fn fail_task(
    runtime: &ExecutionRuntime,
    task_id: &str,
    context_id: &str,
    error: &A2AError,
) -> Option<Committed> {
    let text = crate::sanitized_internal_error(&error.message).message;
    let message = Message::new(Role::Agent, vec![Part::text(text)])
        .with_task_id(task_id)
        .with_context_id(context_id);
    let status = TaskStatus::new(TaskState::Failed).with_message(message);
    let failed = Mutation::Status(TaskStatusUpdateEvent::new(task_id, context_id, status));
    runtime
        .writer
        .commit(
            runtime.task_store.as_ref(),
            task_id,
            None,
            Precondition::Open,
            vec![failed],
        )
        .await
        .ok()
}

/// The events of a task from `start` on, ended as `policy` says. Whether it
/// ends is decided from the events received, never from the snapshot it
/// opens with: only a terminal snapshot ends it, as nothing can follow.
fn subscription_stream(
    subscription: Subscription,
    start: Start,
    policy: ClosePolicy,
    own: Option<RequestId>,
) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
    let (snapshot_task, from, replay) = match start {
        Start::Snapshot(task) => {
            let from = task.generation.unwrap_or(0);
            (Some(*task), from, Vec::new())
        }
        Start::After(generation) => (None, generation, Vec::new()),
        Start::Replay(events) => {
            let from = events.last().and_then(generation_of).unwrap_or(0);
            (None, from, events)
        }
    };
    Box::pin(futures::stream::unfold(
        SubscriptionState {
            subscription,
            snapshot_task,
            replay: replay.into(),
            from,
            policy,
            own,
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

            // Kept events end the stream as live ones do.
            if let Some(event) = state.replay.pop_front() {
                state.done = state.policy.closes_at(&event);
                return Some((Ok(event), state));
            }

            loop {
                match state.subscription.receiver.recv().await {
                    Ok(ChannelEvent::Item(result)) => {
                        let item = result.as_ref().ok();
                        if item
                            .and_then(generation_of)
                            .is_some_and(|generation| generation <= state.from)
                        {
                            continue;
                        }
                        state.done = item.is_none_or(|item| state.policy.closes_at(item));
                        return Some((result, state));
                    }
                    // §3.1.2: a Message answer is "exactly one Message object
                    // and then close immediately", for the requests it
                    // answers. A stream of another request skips it: the task
                    // goes on.
                    Ok(ChannelEvent::Answer(served, message)) => {
                        if !follows(state.own, state.policy, &served) {
                            continue;
                        }
                        state.done = true;
                        return Some((Ok(StreamResponse::Message(message)), state));
                    }
                    Ok(ChannelEvent::TurnStarted(task))
                        if state.policy == ClosePolicy::Interrupted
                            && task.generation.unwrap_or(0) > state.from =>
                    {
                        // A snapshot too: it covers the turn's message.
                        state.from = task.generation.unwrap_or(0);
                        return Some((Ok(StreamResponse::Task(task)), state));
                    }
                    Ok(ChannelEvent::TurnEnded(served))
                        if state.policy != ClosePolicy::Terminal
                            && served
                                .as_ref()
                                .is_none_or(|served| follows(state.own, state.policy, served)) =>
                    {
                        return None;
                    }
                    Ok(_) => continue,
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
/// delivered twice. A first Task or Message, or an error, passes untouched:
/// a new task's stream opens with the task as created (`drive_execution`).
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

/// A caller's stream, each event shaped for its version (`compat::event`).
fn for_version(
    events: BoxStream<'static, Result<StreamResponse, A2AError>>,
    version: A2AVersion,
) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
    events
        .filter_map(move |item| {
            future::ready(match item {
                Ok(event) => compat::event(event, version).map(Ok),
                Err(error) => Some(Err(error)),
            })
        })
        .boxed()
}

/// A push config saved for a request that may still be refused.
struct SavedConfig {
    task_id: String,
    /// The id the store gave a config that named none: no other call can have
    /// set it. A config the request named stays, as a call may have set it
    /// meanwhile, and an undo would overwrite or revive that.
    made: Option<String>,
}

impl SavedConfig {
    /// Deletes the config the request made: the request was refused.
    async fn undo(self, store: &dyn crate::PushConfigStore) {
        if let Some(id) = self.made {
            let _ = store.delete(&self.task_id, &id).await;
        }
    }
}

async fn save_push_config(
    store: &dyn crate::PushConfigStore,
    worker: Option<&crate::push::PushWorker>,
    config: TaskPushNotificationConfig,
) -> Result<SavedConfig, A2AError> {
    let named = config.id.is_some();
    let saved = store.save(config).await?;
    // A config set again starts with no failures counted.
    if let (Some(worker), Some(id)) = (worker, &saved.id) {
        worker.reset(&saved.task_id, id);
    }
    let made = saved.id.filter(|_| !named);
    Ok(SavedConfig {
        task_id: saved.task_id,
        made,
    })
}

/// Saves an input for the running turn as the driver reads it, between the
/// executor's events, so the task's record follows the order things arrived
/// in, and delivers it as the agent chose (§2.8). The caller waits for the
/// answer, unless it has gone: its input is then left alone.
async fn serve_input(
    runtime: &ExecutionRuntime,
    task_id: &str,
    active: &ActiveExecution,
    current: &mut Option<StoredTask>,
    intake: &mut Intake,
    request: InputRequest,
) {
    let InputRequest {
        submission,
        reply,
        claim,
    } = request;
    if reply.is_closed() || !claim.take() {
        return;
    }
    let Submission {
        mut input,
        mutations,
        precondition,
        delivery,
        push_config,
    } = submission;
    // First, so the input's own events reach its webhook, and a config the
    // store refuses leaves the input unsaved.
    let config = match push_config {
        Some(config) => {
            let saved = match runtime.push_config_store.as_deref() {
                Some(store) => {
                    save_push_config(store, runtime.push_worker.as_deref(), config).await
                }
                None => Err(A2AError::push_notification_not_supported()),
            };
            match saved {
                Ok(config) => Some(config),
                Err(error) => {
                    let _ = reply.send(InputReply::Saved(Box::new(Err(error))));
                    return;
                }
            }
        }
        None => None,
    };
    let store = runtime.task_store.as_ref();
    let committed = runtime
        .writer
        .commit(store, task_id, current.clone(), precondition, mutations)
        .await;
    let committed = match committed {
        Ok(committed) => committed,
        Err(error) => {
            // A refused input leaves no webhook it made.
            if let (Some(config), Some(configs)) = (config, runtime.push_config_store.as_deref()) {
                config.undo(configs).await;
            }
            let _ = reply.send(InputReply::Saved(Box::new(Err(error))));
            return;
        }
    };
    let task = committed.stored.task.clone();
    // The message's `MessageUpdate` and the client's artifacts reach the
    // task's streams in order with the turn's events; webhooks get the
    // artifacts, as a new task's do.
    for (index, event) in committed.events.iter().enumerate() {
        let last = index + 1 == committed.events.len();
        active.publish(Ok(event), last.then(|| task.clone())).await;
        if matches!(event, StreamResponse::ArtifactUpdate(_)) {
            let (configs, worker) = (&runtime.push_config_store, &runtime.push_worker);
            queue_push(task_id, configs.as_deref(), worker.as_deref(), event).await;
        }
    }
    *current = Some(committed.stored);
    input.generation = task.generation;
    // Before the answer: the executor finds it when the caller does.
    match delivery {
        Delivery::Live => {
            intake.delivered.push(input.origin);
            intake.inputs.send(input);
        }
        Delivery::NextTurn => intake.next.push(input),
    }
    let _ = reply.send(InputReply::Saved(Box::new(Ok(task))));
}

/// What a run of the executor leaves for the driver of its turn.
struct Run {
    /// The task as the run last wrote it.
    current: Option<StoredTask>,
    /// The run ended in a failure.
    failed: bool,
}

/// One run of the turn's executor, with the input that arrives meanwhile.
async fn drive_execution(
    runtime: &ExecutionRuntime,
    task_id: &TaskId,
    active: &Arc<ActiveExecution>,
    exec_ctx: crate::ExecutorContext,
    mut pending: Option<PendingTask>,
    known: Option<StoredTask>,
    intake: &mut Intake,
) -> Run {
    let context_id = exec_ctx.context_id.clone();
    // The task as this execution last wrote it: the next write goes over it.
    let mut current = known;
    let mut stream = runtime.executor.execute(exec_ctx);
    let mut failure = None;
    // §3.1.2: a response is one Message, or a Task and its updates, not both.
    let (mut answered, mut tracked) = (false, false);

    loop {
        let result = tokio::select! {
            next = stream.next() => match next {
                Some(result) => result,
                None => break,
            },
            Some(request) = intake.requests.recv() => {
                serve_input(runtime, task_id, active, &mut current, intake, request).await;
                continue;
            }
        };
        if active.snapshot_is_terminal().await {
            break;
        }

        match result.and_then(agent_payload) {
            Ok(event) => {
                let message = matches!(event, StreamResponse::Message(_));
                if answered || (message && tracked) {
                    failure = Some(A2AError::invalid_agent_response());
                    break;
                }
                answered = message;
                tracked |= !message;
                // Before the status is stored, so a reply to it finds the turn
                // at `Asked`.
                active.follow(&event);
                let committed = match (Mutation::from_event(&event), pending.take_if(|_| !message))
                {
                    (None, _) => Ok(None),
                    (Some(first), Some(pending)) => {
                        // A Task event opens the response stream itself; a
                        // status or artifact update, or the client's artifacts,
                        // follow the task as created, at generation 1. Never pushed.
                        let opens = !matches!(first, Mutation::Snapshot(_))
                            || !pending.artifact_updates.is_empty();
                        match create_task(runtime, pending, first).await {
                            Ok((created, committed)) => {
                                if opens {
                                    // With its snapshot: the caller this wakes may reply
                                    // at once, and must find the task there.
                                    let snapshot = created.clone();
                                    let created = StreamResponse::Task(created);
                                    active.publish(Ok(&created), Some(snapshot)).await;
                                }
                                Ok(Some(committed))
                            }
                            Err(error) => Err(error),
                        }
                    }
                    (Some(mutation), None) => runtime
                        .writer
                        .commit(
                            runtime.task_store.as_ref(),
                            task_id,
                            current.clone(),
                            Precondition::Open,
                            vec![mutation],
                        )
                        .await
                        .map(Some),
                };
                match committed {
                    Ok(committed) => {
                        if let Some(committed) = &committed {
                            publish_client_artifacts(runtime, task_id, active, committed).await;
                        }
                        // The event as stored, stamped with its generation.
                        let event = match committed {
                            Some(committed) => {
                                let event = committed.event().clone();
                                current = Some(committed.stored);
                                event
                            }
                            None => event,
                        };
                        let snapshot = current.as_ref().map(|current| current.task.clone());
                        // A `Message` answers the requests this run serves.
                        let served = if message {
                            intake.served_now()
                        } else {
                            Vec::new()
                        };
                        active.publish_for(Ok(&event), snapshot, &served).await;
                        queue_push(
                            task_id,
                            runtime.push_config_store.as_deref(),
                            runtime.push_worker.as_deref(),
                            &event,
                        )
                        .await;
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

    // A new task's executor must answer with a Message or a task event.
    if failure.is_none() && pending.is_some() && !answered {
        failure = Some(A2AError::invalid_agent_response());
    }
    let failed = failure.is_some();
    if let Some(error) = failure {
        // A new task its first event never created has nothing to fail.
        let failed = match pending {
            Some(_) => None,
            None => fail_task(runtime, task_id, &context_id, &error).await,
        };
        let snapshot = failed.as_ref().map(|failed| failed.stored.task.clone());
        active.publish(Err(&error), snapshot).await;
        // §4.3.3: the webhook learns the task ended.
        if let Some(failed) = failed {
            queue_push(
                task_id,
                runtime.push_config_store.as_deref(),
                runtime.push_worker.as_deref(),
                failed.event(),
            )
            .await;
        }
    }

    Run { current, failed }
}

/// Drives a turn: its executor, and the executor again with the input that was
/// saved while it ran and went unread, or was left for the next turn, for as
/// long as there is some and the task is open. An input that arrives as the
/// turn ends is not lost: the caller finds the execution gone and starts the
/// next turn itself.
async fn drive_turn(
    runtime: ExecutionRuntime,
    task_id: TaskId,
    active: Arc<ActiveExecution>,
    mut exec_ctx: crate::ExecutorContext,
    mut pending: Option<PendingTask>,
    mut known: Option<StoredTask>,
    mut intake: Intake,
) {
    let _abandon = AbandonOnDrop(Arc::clone(&active));
    for event in std::mem::take(&mut intake.opening) {
        active.publish(Ok(&event), None).await;
        // The client's artifacts reach webhooks too, as a new task's do.
        if matches!(event, StreamResponse::ArtifactUpdate(_)) {
            let (configs, worker) = (&runtime.push_config_store, &runtime.push_worker);
            queue_push(&task_id, configs.as_deref(), worker.as_deref(), &event).await;
        }
    }
    loop {
        let context_id = exec_ctx.context_id.clone();
        let run = drive_execution(
            &runtime,
            &task_id,
            &active,
            exec_ctx,
            pending.take(),
            known.take(),
            &mut intake,
        )
        .await;
        // Unread live input rolls into the next run: it is already saved.
        let unread = intake.inputs.close();
        let unread_origins: Vec<_> = unread.iter().map(|input| input.origin).collect();
        let served = intake.served(&unread_origins);
        let mut carried = std::mem::take(&mut intake.next);
        carried.extend(unread);
        carried.sort_by_key(|input| input.generation);
        // A task that ended, or that a cancel is ending or has deregistered,
        // takes no more turns.
        let open = !run.failed
            && !active.cancel.is_cancelled()
            && !active.snapshot_is_terminal().await
            && *active.turn.borrow() != Turn::Over;
        if !open || carried.is_empty() || run.current.is_none() {
            break;
        }
        // The task as stored, read once a cancel that is committing has
        // finished: a canceled task takes no more runs, though the turn has
        // not been told yet.
        let stored = match runtime
            .writer
            .read(runtime.task_store.as_ref(), &task_id)
            .await
        {
            Ok(Some(stored)) if !stored.task.status.state.is_terminal() => stored,
            Ok(_) => break,
            // The input is saved: the run goes on from the task as last written.
            Err(error) => match run.current.clone() {
                Some(current) => {
                    tracing::warn!(%task_id, %error, "task unreadable at the next run");
                    current
                }
                None => break,
            },
        };
        let first = carried.remove(0);
        let (sender, inputs) = input_channel();
        intake.starter = first.origin;
        intake.delivered = carried.iter().map(|input| input.origin).collect();
        for input in carried {
            sender.send(input);
        }
        intake.inputs = sender;
        // The requests this run served are answered; the next run is another's.
        active.end_run(served).await;
        let mut next = crate::ExecutorContext::new(task_id.clone(), context_id);
        next.message = first.message;
        next.artifact_updates = first.artifact_updates;
        next.stored_task = Some(stored.task.clone());
        next.metadata = first.metadata;
        next.service_params = first.service_params;
        next.tenant = first.tenant;
        next.cancel = active.cancel.clone();
        next.version = first.version;
        next.inputs = inputs;
        exec_ctx = next;
        known = Some(stored);
        active.resume_work();
    }

    runtime.execution_manager.finish(&task_id, &active).await;
    turn_over(&mut intake.requests).await;
}

/// Answers the requests that arrived after the turn's last run read them:
/// the turn took none, and a caller that waits starts the next one itself.
/// The execution is deregistered first, so it finds the task free.
async fn turn_over(requests: &mut mpsc::UnboundedReceiver<InputRequest>) {
    requests.close();
    // Not `try_recv`: a send that began before the close may still be
    // pushing, and `recv` waits for it. Its request would be dropped
    // unanswered, and its caller refused as if the executor had panicked.
    while let Some(request) = requests.recv().await {
        let _ = request.reply.send(InputReply::Over);
    }
}

/// Transport-agnostic request handler interface.
///
/// This is the core interface consumed by all protocol bindings
/// (JSON-RPC, REST, gRPC, SLIMRPC), each of which builds a [`CallContext`]
/// per request. The [`DefaultRequestHandler`] provides a
/// standard implementation that orchestrates task lifecycle, storage,
/// and executor dispatch.
#[async_trait]
pub trait RequestHandler: Send + Sync + 'static {
    /// The protocol versions this handler serves. Transports refuse any
    /// other version with `VersionNotSupportedError` before calling it
    /// (§3.6.2).
    fn supported_versions(&self) -> &[A2AVersion] {
        &[A2AVersion::V1_0]
    }

    async fn send_message(
        &self,
        ctx: &CallContext,
        req: SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError>;

    async fn send_streaming_message(
        &self,
        ctx: &CallContext,
        req: SendMessageRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError>;

    /// `SendLiveMessage` (A2A 1.1, §3.1.12): an exchange the caller writes to
    /// and reads from at once, for transports with a duplex stream.
    ///
    /// `uplink` is what the caller sends. The first request that can bind
    /// the exchange (a message or a subscribe) binds it to one task, and the
    /// stream returned is the downlink: a subscription to that task, with
    /// the `StreamError` of each later request the agent declines, which only
    /// this caller sees. The downlink ends at a terminal state. An uplink
    /// that ends is a half-close: it stops the caller's input and leaves the
    /// downlink open. An `Err` item is a request that could not be read: it
    /// is rejected, and the exchange goes on, as it does for a request of a
    /// kind it does not know.
    ///
    /// The call fails for a caller below 1.1 (`VersionNotSupportedError`),
    /// for an agent that declares no streaming, and when the first request
    /// that binds is refused, such as a subscribe to a task that does not
    /// exist. The first two are told once the first request, or the end of
    /// the uplink, has been read. Requests after the first are read once the
    /// downlink has yielded its first event, so the caller must read it.
    ///
    /// The default is `MethodNotFound`: a handler opts in by implementing it.
    async fn send_live(
        &self,
        ctx: &CallContext,
        uplink: BoxStream<'static, Result<StreamRequest, A2AError>>,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        let _ = (ctx, uplink);
        Err(A2AError::method_not_found(a2a::methods::SEND_LIVE_MESSAGE))
    }

    /// `SendLiveMessage` on a binding with no duplex stream (§5.9): every call
    /// opens a downlink. `first` is a `subscribe`, or a `request`, which
    /// creates a task or, naming one, continues it as on a duplex stream. The
    /// stream returned is the downlink, which ends at a terminal state or
    /// after a `Message` that created no task. Input to the task goes in a
    /// `SendMessage` of its own, with `returnImmediately`.
    ///
    /// A `first` the agent declines opens no stream: it fails the call like
    /// any other, and so does a call that fails for the reasons
    /// [`send_live`](Self::send_live) does, or for an authorization the caller
    /// fails.
    ///
    /// The default is `MethodNotFound`: a handler opts in by implementing it,
    /// as a handler that wraps another forwards it.
    async fn open_live(
        &self,
        ctx: &CallContext,
        first: StreamRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        let _ = (ctx, first);
        Err(A2AError::method_not_found(a2a::methods::SEND_LIVE_MESSAGE))
    }

    async fn get_task(&self, ctx: &CallContext, req: GetTaskRequest) -> Result<Task, A2AError>;

    async fn list_tasks(
        &self,
        ctx: &CallContext,
        req: ListTasksRequest,
    ) -> Result<ListTasksResponse, A2AError>;

    async fn cancel_task(
        &self,
        ctx: &CallContext,
        req: CancelTaskRequest,
    ) -> Result<Task, A2AError>;

    async fn subscribe_to_task(
        &self,
        ctx: &CallContext,
        req: SubscribeToTaskRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError>;

    async fn create_push_config(
        &self,
        ctx: &CallContext,
        req: TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError>;

    async fn get_push_config(
        &self,
        ctx: &CallContext,
        req: GetTaskPushNotificationConfigRequest,
    ) -> Result<TaskPushNotificationConfig, A2AError>;

    async fn list_push_configs(
        &self,
        ctx: &CallContext,
        req: ListTaskPushNotificationConfigsRequest,
    ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError>;

    async fn delete_push_config(
        &self,
        ctx: &CallContext,
        req: DeleteTaskPushNotificationConfigRequest,
    ) -> Result<(), A2AError>;

    async fn get_extended_agent_card(
        &self,
        ctx: &CallContext,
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
///
/// Streams follow a task across its turns. A 1.1 caller's stream closes at a
/// terminal state only; a 1.0 caller's also at an interrupted state or when
/// its turn ends. A stream that falls too far behind ends with an error; a
/// 1.1 caller resumes it with `lastSeenGeneration`. A 1.1 `GetTask` with
/// `currentGeneration` waits for the task to change: see
/// [`DefaultRequestHandler::with_long_poll_timeout`].
///
/// A clone shares the executor, the stores and the running executions.
#[derive(Clone)]
pub struct DefaultRequestHandler {
    executor: Arc<dyn crate::AgentExecutor>,
    task_store: Arc<dyn crate::TaskStore>,
    writer: Arc<TaskWriter>,
    execution_manager: Arc<ExecutionManager>,
    push_config_store: Option<Arc<dyn crate::PushConfigStore>>,
    push_worker: Option<Arc<crate::push::PushWorker>>,
    capabilities: AgentCapabilities,
    default_input_modes: Vec<String>,
    authorizer: Option<Arc<dyn RequestAuthorizer>>,
    extended_agent_card: Option<Arc<dyn ExtendedAgentCardResolver>>,
    versions: Vec<A2AVersion>,
    input_required_grace: Duration,
    long_poll_timeout: Duration,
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
            writer: Arc::new(TaskWriter::new(crate::writer::system_clock())),
            execution_manager: Arc::new(ExecutionManager::default()),
            push_config_store: None,
            push_worker: None,
            capabilities: AgentCapabilities::default(),
            default_input_modes: Vec::new(),
            authorizer: None,
            extended_agent_card: None,
            versions: vec![A2AVersion::V1_0],
            input_required_grace: DEFAULT_INPUT_REQUIRED_GRACE,
            long_poll_timeout: DEFAULT_LONG_POLL_TIMEOUT,
        }
    }

    /// The protocol versions to serve, 1.0 alone by default. A request for
    /// any other version gets `VersionNotSupportedError`. Serving 1.1 is
    /// unstable until 1.1 is declared.
    #[cfg(feature = "unstable-1-1")]
    pub fn with_protocol_versions(
        mut self,
        versions: impl IntoIterator<Item = A2AVersion>,
    ) -> Self {
        self.versions = versions.into_iter().collect();
        self
    }

    /// The clock the task writer stamps changes with.
    #[cfg(test)]
    fn with_clock(mut self, clock: crate::writer::Clock) -> Self {
        self.writer = Arc::new(TaskWriter::new(clock));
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

    /// How long a 1.1 `GetTask` with `currentGeneration` waits for the task
    /// to move past that generation or end, before it returns the task as
    /// it is (§3.2.7). A caller's deadline, which gRPC sends as
    /// `grpc-timeout`, cuts the wait to one second before it. Zero returns
    /// at once. A timeout too long to add to the clock leaves the wait
    /// bounded by the deadline only. Only this server's writes end a wait
    /// early: with several sharing a store, another's write is seen at the
    /// timeout. Defaults to 30 seconds.
    pub fn with_long_poll_timeout(mut self, timeout: Duration) -> Self {
        self.long_poll_timeout = timeout;
        self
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
        self.push_worker = Some(Arc::new(crate::push::PushWorker::new(
            crate::HttpPushSender::new(None),
        )));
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
        self.push_worker = Some(Arc::new(crate::push::PushWorker::new(push_sender)));
        self.capabilities.push_notifications.get_or_insert(true);
        self
    }

    /// Waits until every queued push notification has been attempted, or
    /// `deadline` passes; returns whether the queues emptied in time. Call it
    /// on graceful shutdown. Without it, queued deliveries go on in the
    /// background for as long as the runtime runs.
    pub async fn drain_push_notifications(&self, deadline: std::time::Duration) -> bool {
        match &self.push_worker {
            Some(worker) => worker.drain(deadline).await,
            None => true,
        }
    }

    /// The capabilities the card declares, which the handler enforces
    /// (§13.3): one set to `false` is refused. Client-written artifacts are
    /// taken only when `user_artifacts` is `true`.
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

    /// A part with a declared, non-empty media type that isn't among the
    /// advertised `defaultInputModes` is rejected; a part that declares none
    /// is unrestricted, and so is every part when no modes were declared.
    fn validate_content_types(&self, message: &Message) -> Result<(), A2AError> {
        self.validate_part_types(&message.parts)
    }

    fn validate_part_types(&self, parts: &[Part]) -> Result<(), A2AError> {
        if self.default_input_modes.is_empty() {
            return Ok(());
        }
        let supported = parts.iter().all(|part| {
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

    /// A new push config's version: the one it names, which must be served,
    /// else the creating request's (PUSH-1).
    fn push_config_version(
        &self,
        config: &mut TaskPushNotificationConfig,
        version: A2AVersion,
    ) -> Result<(), A2AError> {
        match config.protocol_version.as_deref() {
            None | Some("") => config.protocol_version = Some(version.as_str().to_owned()),
            Some(named) => {
                if !A2AVersion::parse(named).is_some_and(|v| self.versions.contains(&v)) {
                    return Err(A2AError::version_not_supported(named));
                }
            }
        }
        Ok(())
    }

    async fn queue_push(&self, task_id: &str, event: &StreamResponse) {
        queue_push(
            task_id,
            self.push_config_store.as_deref(),
            self.push_worker.as_deref(),
            event,
        )
        .await;
    }

    /// A config set again, or deleted, starts with no failures counted.
    fn reset_push_failures(&self, task_id: &str, config_id: Option<&str>) {
        if let (Some(worker), Some(config_id)) = (&self.push_worker, config_id) {
            worker.reset(task_id, config_id);
        }
    }

    async fn load_task(&self, task_id: &str) -> Result<Task, A2AError> {
        self.task_store
            .get(task_id)
            .await?
            .map(|stored| stored.task)
            .ok_or_else(|| A2AError::task_not_found(task_id))
    }

    /// §3.2.7: `task` once its generation passes `awaited` or it ends, or
    /// as it is when the long-poll times out or `deadline` nears.
    async fn long_poll(
        &self,
        task: Task,
        awaited: i64,
        deadline: Option<Instant>,
    ) -> Result<Task, A2AError> {
        let moved =
            |task: &Task| task.generation.unwrap_or(0) > awaited || task.status.state.is_terminal();
        let now = Instant::now();
        // A margin before the caller's deadline, if that comes first: a
        // second, or half the time left if that is less, so a short deadline
        // still waits.
        let deadline = deadline.map(|deadline| {
            let left = deadline.saturating_duration_since(now);
            deadline - LONG_POLL_DEADLINE_MARGIN.min(left / 2)
        });
        let until = match (now.checked_add(self.long_poll_timeout), deadline) {
            (Some(timeout), Some(deadline)) => Some(timeout.min(deadline)),
            (timeout, deadline) => timeout.or(deadline),
        };
        if moved(&task) || until.is_some_and(|until| until <= now) {
            return Ok(task);
        }
        // Taken before the task is read again, so no save after that read
        // goes unseen.
        let mut watch = self.writer.watch(&task.id);
        loop {
            let current = self.load_task(&task.id).await?;
            if moved(&current) {
                return Ok(current);
            }
            let saved = match until {
                Some(until) => tokio::time::timeout_at(until, watch.changed())
                    .await
                    .unwrap_or(false),
                None => watch.changed().await,
            };
            if !saved {
                return self.load_task(&task.id).await;
            }
        }
    }

    async fn prepare_task_for_execution(
        &self,
        req: &SendMessageRequest,
        if_generation_match: Option<i64>,
    ) -> Result<(Task, Option<StoredTask>, String), A2AError> {
        // A2A §3.4.2: a client-provided taskId MUST reference an existing task,
        // and client-provided ids for *creating* tasks are not supported. Only
        // an absent taskId may mint a new one.
        let requested = user_artifacts::task_id(req);
        let task_id = match requested {
            Some(id) => id.to_owned(),
            None => new_task_id(),
        };
        let stored = self.task_store.get(&task_id).await?;
        if stored.is_none() && requested.is_some() {
            return Err(A2AError::task_not_found(&task_id));
        }
        // §3.2.2: a stale generation is refused as such, a terminal task's too.
        if let (Some(stored), Some(expected)) = (&stored, if_generation_match) {
            check_generation(&stored.task, expected)?;
        }
        if stored
            .as_ref()
            .is_some_and(|stored| stored.task.status.state.is_terminal())
        {
            return Err(A2AError::unsupported_operation(format!(
                "task {task_id} has already reached a terminal state"
            )));
        }

        // A2A §3.4.3: reject a mismatching contextId/taskId pair, and infer
        // contextId from the task when only taskId is given.
        let message_context = req.message.as_ref().and_then(|m| m.context_id.as_deref());
        let context_id = match stored.as_ref().map(|stored| &stored.task) {
            Some(task) => {
                if let Some(requested) = message_context {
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
            None => message_context.map_or_else(new_context_id, str::to_owned),
        };

        // A continuation's message is saved on arrival, by `start_execution`.
        let task = if let Some(existing) = stored.clone().map(|stored| stored.task) {
            existing
        } else {
            // Not saved here: the executor's first event decides whether the
            // task exists (§3.1.1), see `create_task`.
            Task::new(
                task_id,
                context_id.clone(),
                TaskStatus::new(TaskState::Submitted).with_timestamp(chrono::Utc::now()),
            )
            .with_history(req.message.iter().cloned().collect())
        };

        Ok((task, stored, context_id))
    }

    /// The push config the request carries, bound to the task, once the
    /// agent is known to support push notifications.
    fn request_push_config(
        &self,
        task_id: &str,
        req: &SendMessageRequest,
        version: A2AVersion,
    ) -> Result<Option<TaskPushNotificationConfig>, A2AError> {
        let Some(mut config) = req
            .configuration
            .as_ref()
            .and_then(|configuration| configuration.task_push_notification_config.clone())
        else {
            return Ok(None);
        };
        self.push_config_store_checked()?;
        config.task_id = task_id.to_string();
        if config.tenant.is_none() {
            config.tenant = req.tenant.clone();
        }
        self.push_config_version(&mut config, version)?;
        Ok(Some(config))
    }

    /// Asks the agent about each input of a request to `task`, in order: the
    /// message, then the artifact updates. How the request is delivered, live
    /// only if each input was accepted live, and for each update whether the
    /// agent allowed it to an artifact of its own. The first decline is the
    /// error, with nothing saved.
    fn admit_inputs(
        &self,
        message: Option<&Message>,
        updates: &[TaskArtifactUpdateEvent],
        task: &Task,
        turn_running: bool,
    ) -> Result<(Delivery, Vec<bool>), A2AError> {
        let mut delivery = Delivery::Live;
        let mut shared = Vec::with_capacity(updates.len());
        let messages = message.map(|message| InputView::of_message(task, turn_running, message));
        let updates = updates
            .iter()
            .map(|update| InputView::of_artifact_update(task, turn_running, update));
        for view in messages.into_iter().chain(updates) {
            match self.executor.admit(&view) {
                Admission::Accept(Delivery::Live) => {}
                Admission::Accept(Delivery::NextTurn) => delivery = Delivery::NextTurn,
                Admission::Decline(error) => return Err(error),
            }
            if view.artifact_update().is_some() {
                shared.push(view.crosses_roles());
            }
        }
        Ok((delivery, shared))
    }

    /// A 1.1 caller's input to a task whose turn runs. The agent decides; the
    /// turn's driver saves it in order with the executor's events and
    /// delivers it as the agent chose. The response opens with the task as
    /// saved and follows the task. `None` if the turn ended before it took
    /// the input, which then starts the next turn.
    async fn input_to_running_turn(
        &self,
        ctx: &CallContext,
        req: &SendMessageRequest,
        active: &ActiveExecution,
        if_generation_match: Option<i64>,
        policy: ClosePolicy,
    ) -> Result<Option<StartedExecution>, A2AError> {
        let (task, _, _) = self
            .prepare_task_for_execution(req, if_generation_match)
            .await?;
        let task_id = task.id.clone();
        let artifact_updates = user_artifacts::bind(req, &task, false)?;
        let push_config = self.request_push_config(&task_id, req, ctx.version)?;
        let (delivery, shared) =
            self.admit_inputs(req.message.as_ref(), &artifact_updates, &task, true)?;
        // Before the input is saved: the response misses nothing after it.
        let events = self.execution_manager.subscribe(&task_id);
        let own = new_request_id();
        let input = Input {
            message: req.message.clone(),
            artifact_updates: artifact_updates.clone(),
            generation: None,
            metadata: req.metadata.clone(),
            service_params: ctx.service_params.clone(),
            tenant: req.tenant.clone(),
            version: ctx.version,
            origin: own,
        };
        let mutations = user_artifacts::mutations(req.message.clone(), &artifact_updates, &shared);
        // The turn writes meanwhile: the task is checked, not its version.
        let precondition = match if_generation_match {
            Some(generation) => Precondition::OpenAt(generation),
            None => Precondition::Open,
        };
        // The driver saves the push config with the input, and drops both if
        // the input is refused.
        let submission = Submission {
            input,
            mutations,
            precondition,
            delivery,
            push_config,
        };
        let saved = active.submit(submission, ctx.deadline).await?;
        let Some(task) = saved else {
            return Ok(None);
        };
        // The response opens with `task`, which covers the input.
        let from = task.generation.unwrap_or(0);
        let opening = stream::iter([Ok(StreamResponse::Task(task.clone()))]);
        let events = opening
            .chain(events.into_stream(Start::After(from), policy, Some(own)))
            .boxed();
        Ok(Some((task_id, task, events)))
    }

    /// `opens_with_task`: the stream of a task that exists leads with it,
    /// as saved with the request, instead of with the executor's first event.
    async fn start_execution(
        &self,
        ctx: &CallContext,
        req: SendMessageRequest,
        include_task_snapshot_in_context: bool,
        policy: ClosePolicy,
        opens_with_task: bool,
    ) -> Result<StartedExecution, A2AError> {
        // Client-written artifacts: refused unless the card declares them.
        user_artifacts::check(&req, ctx.version, self.capabilities.user_artifacts)?;
        if let Some(message) = &req.message {
            if message.role != Role::User {
                let received = message.role.as_str();
                return Err(A2AError::invalid_params(format!(
                    "client messages must have role ROLE_USER, got decoded role {received}"
                )));
            }
            self.validate_content_types(message)?;
        }
        for update in req.artifact_updates.iter().flatten() {
            self.validate_part_types(&update.artifact.parts)?;
        }
        // §3.2.2: a 1.1 caller's precondition on the task the request
        // continues. A new task ignores it.
        let if_generation_match = req
            .configuration
            .as_ref()
            .and_then(|configuration| configuration.if_generation_match)
            .filter(|_| compat::checks_if_generation_match(ctx.version));
        // A continuation reads the task and registers its execution under the
        // task's admission lock: another turn of the task cannot run between
        // the read and the registration.
        // The registry is checked first: while an earlier turn runs, its
        // events could be persisted between this read and the registration.
        // A turn that asked for input stays registered until its executor
        // ends its stream; a reply waits for that, within the grace, instead
        // of being refused. Refused, it drops the admission with it.
        let admission = match user_artifacts::task_id(&req) {
            Some(task_id) => {
                let admission = self.execution_manager.admit(task_id).await;
                if let Some(active) = self.execution_manager.get(task_id).await {
                    // A task its first event has yet to create is not found,
                    // which the read below reports.
                    if active.has_task().await && !active.gave_way().await {
                        // The agent decides on a 1.1 caller's input to a turn
                        // that runs. A turn that ended meanwhile is gone: the
                        // input starts the next, below.
                        let abandoned = *active.turn.borrow() == Turn::Abandoned;
                        if compat::admits_input_while_running(ctx.version) && !abandoned {
                            let started = self
                                .input_to_running_turn(
                                    ctx,
                                    &req,
                                    &active,
                                    if_generation_match,
                                    policy,
                                )
                                .await?;
                            if let Some(started) = started {
                                return Ok(started);
                            }
                        } else {
                            // A stale generation is refused as such, not as busy.
                            if let Some(expected) = if_generation_match {
                                let task = self.load_task(task_id).await?;
                                check_generation(&task, expected)?;
                            }
                            return Err(A2AError::invalid_request(format!(
                                "task execution is already in progress: {task_id}"
                            )));
                        }
                    }
                }
                Some(admission)
            }
            None => None,
        };
        let (task, stored, context_id) = self
            .prepare_task_for_execution(&req, if_generation_match)
            .await?;
        let task_id = task.id.clone();
        let artifact_updates = user_artifacts::bind(&req, &task, stored.is_none())?;
        let push_config = self.request_push_config(&task_id, &req, ctx.version)?;
        // The agent decides on each input to a task that exists, before any
        // is saved. A new task has none: its executor decides.
        let shared = match &stored {
            Some(stored) => {
                let message = req.message.as_ref();
                self.admit_inputs(message, &artifact_updates, &stored.task, false)?
                    .1
            }
            None => vec![false; artifact_updates.len()],
        };
        // Before the message is saved: the response misses nothing after it.
        let events = self.execution_manager.subscribe(&task_id);
        let mut accepted = Vec::new();
        // A continuation's task exists; a new one waits for its first event.
        let (task, stored_task, pending, known) = match stored {
            Some(stored) => {
                // Before the message: a config the store refuses leaves the
                // task as it was, for a 1.0 caller too.
                let saved_config = match push_config {
                    Some(config) => {
                        let store = self.push_config_store()?;
                        Some(save_push_config(store, self.push_worker.as_deref(), config).await?)
                    }
                    None => None,
                };
                // Saved on arrival, over the task as admitted: a message that
                // another process saved first moved it on, and this one fails.
                // A client's generation is checked in the same write.
                let precondition = match if_generation_match {
                    Some(generation) => Precondition::Generation {
                        generation,
                        version: stored.version,
                    },
                    None => Precondition::Version(stored.version),
                };
                let committed = self
                    .writer
                    .commit(
                        self.task_store.as_ref(),
                        &task_id,
                        Some(stored.clone()),
                        precondition,
                        user_artifacts::mutations(req.message.clone(), &artifact_updates, &shared),
                    )
                    .await;
                let committed = match committed {
                    Ok(committed) => committed,
                    Err(error) => {
                        // A refused message leaves no webhook it made.
                        if let (Some(config), Some(store)) =
                            (saved_config, self.push_config_store.as_deref())
                        {
                            config.undo(store).await;
                        }
                        return Err(error);
                    }
                };
                let task = committed.stored.task.clone();
                accepted = committed.events;
                (task, Some(stored.task), None, Some(committed.stored))
            }
            None => {
                let pending = PendingTask {
                    task: task.clone(),
                    push_config,
                    artifact_updates: artifact_updates.clone(),
                };
                (task, None, Some(pending), None)
            }
        };
        let snapshot = stored_task.is_some().then(|| task.clone());
        let continues = snapshot.is_some();
        let active = self
            .execution_manager
            .start(task_id.clone(), snapshot)
            .await?;
        drop(admission);
        // No await from here to the spawn: a call dropped in between would
        // leave an execution no driver ever ends, and the task refused for good.

        let (sender, inputs) = input_channel();
        let exec_ctx = crate::ExecutorContext {
            message: req.message,
            artifact_updates,
            task_id: task_id.clone(),
            stored_task: if include_task_snapshot_in_context {
                Some(task.clone())
            } else {
                stored_task
            },
            context_id,
            metadata: req.metadata,
            user: None,
            service_params: ctx.service_params.clone(),
            tenant: req.tenant,
            cancel: active.cancel.clone(),
            version: ctx.version,
            inputs,
        };
        let intake = Intake {
            requests: active.take_intake(),
            inputs: sender,
            starter: active.id,
            delivered: Vec::new(),
            next: Vec::new(),
            opening: accepted,
        };

        let runtime = ExecutionRuntime {
            executor: Arc::clone(&self.executor),
            task_store: Arc::clone(&self.task_store),
            writer: Arc::clone(&self.writer),
            push_config_store: self.push_config_store.clone(),
            push_worker: self.push_worker.clone(),
            execution_manager: Arc::clone(&self.execution_manager),
            input_required_grace: self.input_required_grace,
        };
        let active_execution = active.clone();
        let execution_task_id = task_id.clone();

        tokio::spawn(async move {
            drive_turn(
                runtime,
                execution_task_id,
                active_execution,
                exec_ctx,
                pending,
                known,
                intake,
            )
            .await;
        });

        // The response opens with `task`, which covers the message.
        let from = task.generation.unwrap_or(0);
        let start = if opens_with_task && continues {
            Start::Snapshot(Box::new(task.clone()))
        } else {
            Start::After(from)
        };
        Ok((
            task_id,
            task,
            events.into_stream(start, policy, Some(active.id)),
        ))
    }

    /// A streaming request's stream, and the task it runs. See
    /// [`start_execution`](Self::start_execution) for `opens_with_task`.
    async fn stream_message(
        &self,
        ctx: &CallContext,
        req: SendMessageRequest,
        opens_with_task: bool,
    ) -> Result<(TaskId, BoxStream<'static, Result<StreamResponse, A2AError>>), A2AError> {
        self.authorize(&ctx.service_params, user_artifacts::task_id(&req))?;
        self.require_streaming()?;
        // The history cap binds every Task in the response, streamed ones too.
        let history_length = req
            .configuration
            .as_ref()
            .and_then(|configuration| configuration.history_length);
        let view = req.configuration.as_ref().and_then(|c| c.task_view);
        let view = compat::task_view(view, ctx.version);
        let policy = ClosePolicy::for_version(ctx.version);
        let started = self
            .start_execution(ctx, req, false, policy, opens_with_task)
            .await?;
        let (task_id, initial_task, stream) = started;
        let stream = open_with_task(stream, initial_task);
        let stream = stream.map(move |item| {
            item.map(|mut event| {
                if let StreamResponse::Task(task) = &mut event {
                    apply_history_length(task, history_length);
                    compat::apply_view(task, view);
                }
                event
            })
        });
        Ok((task_id, for_version(stream.boxed(), ctx.version)))
    }

    /// The events of `task_id` from now on, opening with the task as stored
    /// (§3.1.6), between turns as during one. A stream that resumes after
    /// `seen` opens instead with the events since, when it has all of them.
    /// The flag tells whether it opens with the task.
    async fn subscription(
        &self,
        task_id: &str,
        policy: ClosePolicy,
        seen: Option<i64>,
    ) -> Result<(BoxStream<'static, Result<StreamResponse, A2AError>>, bool), A2AError> {
        // Before the store is read: the stream gets every event published
        // after the read, and drops those the read covers.
        let (subscription, missed) = match seen {
            Some(seen) => self.execution_manager.resume(task_id, seen),
            None => (self.execution_manager.subscribe(task_id), None),
        };
        // A task its first event has yet to create is not found either.
        let task = self.load_task(task_id).await?;
        // A task that ended while this subscribed opens the stream and ends
        // it; one that had ended before is refused.
        if task.status.state.is_terminal() && !subscription.has_news() {
            return Err(A2AError::unsupported_operation(format!(
                "task {task_id} has already reached a terminal state"
            )));
        }
        // §3.1.6: a hint. A caller at the task's generation missed nothing;
        // one behind gets what it missed if the channel kept it all; any
        // other, or one whose task ended, gets the task.
        let current = task.generation.unwrap_or(0);
        let start = match (seen, missed) {
            _ if task.status.state.is_terminal() => Start::Snapshot(Box::new(task)),
            (Some(seen), _) if seen == current => Start::After(seen),
            (Some(seen), Some(missed)) if seen < current => Start::Replay(missed),
            _ => Start::Snapshot(Box::new(task)),
        };
        let opens_with_task = matches!(start, Start::Snapshot(_));
        Ok((
            subscription.into_stream(start, policy, None),
            opens_with_task,
        ))
    }

    /// A subscription as its caller's version has it, and whether it opens
    /// with the task.
    async fn subscribe_events(
        &self,
        ctx: &CallContext,
        req: SubscribeToTaskRequest,
    ) -> Result<(BoxStream<'static, Result<StreamResponse, A2AError>>, bool), A2AError> {
        self.authorize(&ctx.service_params, Some(&req.id))?;
        self.require_streaming()?;
        let policy = ClosePolicy::for_version(ctx.version);
        // A 1.0 request has no `lastSeenGeneration`.
        let seen = req
            .last_seen_generation
            .filter(|_| compat::resumes_after_generation(ctx.version));
        let (events, opens_with_task) = self.subscription(&req.id, policy, seen).await?;
        Ok((for_version(events, ctx.version), opens_with_task))
    }
}

#[async_trait]
impl RequestHandler for DefaultRequestHandler {
    fn supported_versions(&self) -> &[A2AVersion] {
        &self.versions
    }

    async fn send_message(
        &self,
        ctx: &CallContext,
        req: SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError> {
        self.authorize(&ctx.service_params, user_artifacts::task_id(&req))?;
        // ACTS CORE-HIST-003: configuration.historyLength governs this
        // response's own inline task the same way it governs a later
        // GetTask, so it has to be applied here too, not just there.
        let history_length = req
            .configuration
            .as_ref()
            .and_then(|configuration| configuration.history_length);
        let view = req.configuration.as_ref().and_then(|c| c.task_view);
        let view = compat::task_view(view, ctx.version);
        let answer = |mut task: Task| {
            apply_history_length(&mut task, history_length);
            compat::apply_view(&mut task, view);
            SendMessageResponse::Task(compat::task(task, ctx.version))
        };
        let returns_immediately = req
            .configuration
            .as_ref()
            .and_then(|configuration| configuration.return_immediately)
            .unwrap_or(false)
            && compat::answers_at_once_for_a_task_that_exists(ctx.version);
        let (task_id, _, mut stream) = self
            .start_execution(
                ctx,
                req.clone(),
                true,
                ClosePolicy::Turn,
                returns_immediately,
            )
            .await?;
        let mut last_event = None;

        while let Some(item) = stream.next().await {
            let event = item?;

            if let Some(interrupt_task_id) = should_interrupt_non_streaming(&req, &event) {
                return Ok(answer(self.load_task(&interrupt_task_id).await?));
            }

            match event {
                StreamResponse::Message(message) => {
                    return Ok(SendMessageResponse::Message(message));
                }
                other => last_event = Some(other),
            }
        }

        match last_event {
            Some(StreamResponse::Task(task)) => Ok(answer(task)),
            Some(StreamResponse::StatusUpdate(update)) => {
                Ok(answer(self.load_task(&update.task_id).await?))
            }
            Some(StreamResponse::ArtifactUpdate(update)) => {
                Ok(answer(self.load_task(&update.task_id).await?))
            }
            Some(StreamResponse::Message(message)) => Ok(SendMessageResponse::Message(message)),
            // No event, or one the handler does not know: answer with the stored task.
            _ => Ok(answer(self.load_task(&task_id).await?)),
        }
    }

    async fn send_streaming_message(
        &self,
        ctx: &CallContext,
        req: SendMessageRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        Ok(self.stream_message(ctx, req, false).await?.1)
    }

    async fn send_live(
        &self,
        ctx: &CallContext,
        uplink: BoxStream<'static, Result<StreamRequest, A2AError>>,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.live(ctx, uplink).await
    }

    async fn open_live(
        &self,
        ctx: &CallContext,
        first: StreamRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.live_downlink(ctx, first).await
    }

    async fn get_task(&self, ctx: &CallContext, req: GetTaskRequest) -> Result<Task, A2AError> {
        self.authorize(&ctx.service_params, Some(&req.id))?;
        let mut task = self.load_task(&req.id).await?;
        // A 1.0 request has no `currentGeneration`.
        let awaited = req
            .current_generation
            .filter(|_| compat::holds_get_task_on_generation(ctx.version));
        if let Some(awaited) = awaited {
            task = self.long_poll(task, awaited, ctx.deadline).await?;
        }
        // `historyLength` still caps the history a full view returns.
        apply_history_length(&mut task, req.history_length);
        compat::apply_view(&mut task, compat::task_view(req.view, ctx.version));
        Ok(compat::task(task, ctx.version))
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
        ctx: &CallContext,
        req: ListTasksRequest,
    ) -> Result<ListTasksResponse, A2AError> {
        self.authorize(&ctx.service_params, None)?;
        let page_size = resolve_page_size(req.page_size);
        let req = {
            let mut request = req;
            request.page_size = Some(page_size as i32);
            request
        };
        let order = compat::list_tasks_order(ctx.version);
        let mut response = self.task_store.list(&req, order).await?;
        response.tasks.truncate(page_size);
        let view = compat::task_view(req.view, ctx.version);
        for task in &mut response.tasks {
            apply_history_length(task, req.history_length);
            // §3.1.4: without a view, artifacts only when the caller asks.
            compat::apply_list_view(task, view, req.include_artifacts);
        }
        Ok(compat::list_tasks_response(response, ctx.version))
    }

    async fn cancel_task(
        &self,
        ctx: &CallContext,
        req: CancelTaskRequest,
    ) -> Result<Task, A2AError> {
        self.authorize(&ctx.service_params, Some(&req.id))?;
        let task = self.load_task(&req.id).await?;

        // Idempotent: re-cancelling an already-canceled task is a no-op that
        // returns the current task (matching a2a-go). Other terminal states
        // are still not cancelable, per A2A and a2a-cli SPEC.md §10.4.
        if task.status.state == TaskState::Canceled {
            return Ok(compat::task(task, ctx.version));
        }
        if task.status.state.is_terminal() {
            return Err(A2AError::task_not_cancelable(&req.id));
        }

        // CANCELED goes through the writer, under the task's lock and over a
        // fresh read, so two concurrent cancels cannot both pass the check.
        let canceled = self
            .writer
            .commit(
                self.task_store.as_ref(),
                &req.id,
                None,
                Precondition::Cancelable,
                vec![Mutation::Cancel],
            )
            .await;
        let (mut current, canceled) = match canceled {
            Ok(committed) => {
                let event = committed.event().clone();
                (committed.stored, event)
            }
            Err(error) if error.code == error_code::TASK_NOT_CANCELABLE => {
                // Raced with another cancel or with task completion. Keep the
                // same semantics as the upfront check: a task another cancel
                // already moved to CANCELED is returned (idempotent); any
                // other terminal state is still not cancelable.
                let raced = self.load_task(&req.id).await?;
                if raced.status.state == TaskState::Canceled {
                    return Ok(compat::task(raced, ctx.version));
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let task = current.task.clone();

        let mut finish_cancel_guard = FinishCancelOnDrop {
            manager: Arc::clone(&self.execution_manager),
            active: None,
            task: task.clone(),
            canceled: canceled.clone(),
            armed: true,
            runtime: tokio::runtime::Handle::try_current().ok(),
        };
        let (active_execution, mut parked) = match self.execution_manager.get(&req.id).await {
            Some(active) => (Some(active), None),
            None => (
                None,
                Some(ParkedCancel {
                    channel: self.execution_manager.channels.hold(&req.id),
                    closed: false,
                    canceled: canceled.clone(),
                }),
            ),
        };
        finish_cancel_guard.active = active_execution.clone();
        // CANCELED is committed: tell the running turn to stop.
        if let Some(active) = &active_execution {
            active.cancel.cancel();
        }

        let exec_ctx = crate::ExecutorContext {
            message: None,
            artifact_updates: Vec::new(),
            task_id: req.id.clone(),
            stored_task: Some(task.clone()),
            context_id: task.context_id.clone(),
            metadata: req.metadata,
            user: None,
            service_params: ctx.service_params.clone(),
            tenant: req.tenant,
            cancel: CancellationToken::new(),
            version: ctx.version,
            inputs: Default::default(),
        };

        let mut stream = self.executor.cancel(exec_ctx);
        let mut terminal_pushed = false;

        while let Some(event) = stream.next().await {
            match event.and_then(agent_payload) {
                Ok(event) => {
                    // The store's terminal guard decides: CANCELED again is
                    // kept, another state is refused.
                    let event = match Mutation::from_event(&event) {
                        None => event,
                        Some(mutation) => {
                            let committed = self
                                .writer
                                .commit(
                                    self.task_store.as_ref(),
                                    &req.id,
                                    Some(current.clone()),
                                    Precondition::Any,
                                    vec![mutation],
                                )
                                .await;
                            match committed {
                                Ok(committed) => {
                                    let event = committed.event().clone();
                                    current = committed.stored;
                                    event
                                }
                                Err(error) => {
                                    finish_cancel_guard.finish(true).await;
                                    return Err(error);
                                }
                            }
                        }
                    };
                    let updated_task = Some(current.task.clone());

                    if let Some(active) = &active_execution {
                        active.publish(Ok(&event), updated_task).await;
                    } else if let Some(parked) = &mut parked {
                        parked.publish(Ok(event.clone()));
                    }
                    self.queue_push(&req.id, &event).await;

                    if is_terminal_event(&event) {
                        terminal_pushed = true;
                        break;
                    }
                }
                Err(error) => {
                    if let Some(active) = &active_execution {
                        active.publish(Err(&error), None).await;
                    } else if let Some(parked) = &mut parked {
                        parked.publish(Err(error.clone()));
                    }
                    // CANCELED is committed: push it before the error returns.
                    self.queue_push(&req.id, &canceled).await;
                    return Err(error);
                }
            }
        }

        finish_cancel_guard.finish(!terminal_pushed).await;
        // Between turns, the task's streams get CANCELED when `parked` is
        // dropped. One that subscribes later reads the task terminal.
        let task = self.load_task(&req.id).await?;
        // `begin_cancel` committed CANCELED on its own; an executor whose
        // cancel emits no terminal event leaves that update to push here.
        if !terminal_pushed {
            self.queue_push(&req.id, &canceled).await;
        }
        drop(parked);
        Ok(compat::task(task, ctx.version))
    }

    async fn subscribe_to_task(
        &self,
        ctx: &CallContext,
        req: SubscribeToTaskRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        Ok(self.subscribe_events(ctx, req).await?.0)
    }

    async fn create_push_config(
        &self,
        ctx: &CallContext,
        mut req: TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        self.authorize(&ctx.service_params, Some(&req.task_id))?;
        let store = self.push_config_store_checked()?;
        self.push_config_version(&mut req, ctx.version)?;
        let saved = store.save(req).await?;
        self.reset_push_failures(&saved.task_id, saved.id.as_deref());
        Ok(compat::push_config(saved, ctx.version))
    }

    async fn get_push_config(
        &self,
        ctx: &CallContext,
        req: GetTaskPushNotificationConfigRequest,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        self.authorize(&ctx.service_params, Some(&req.task_id))?;
        let config = self
            .push_config_store_checked()?
            .get(&req.task_id, &req.id)
            .await?;
        Ok(compat::push_config(config, ctx.version))
    }

    async fn list_push_configs(
        &self,
        ctx: &CallContext,
        req: ListTaskPushNotificationConfigsRequest,
    ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError> {
        self.authorize(&ctx.service_params, Some(&req.task_id))?;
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

        let mut response =
            ListTaskPushNotificationConfigsResponse::new(configs[start..end].to_vec());
        response.next_page_token = next_page_token;
        Ok(compat::push_configs_response(response, ctx.version))
    }

    async fn delete_push_config(
        &self,
        ctx: &CallContext,
        req: DeleteTaskPushNotificationConfigRequest,
    ) -> Result<(), A2AError> {
        self.authorize(&ctx.service_params, Some(&req.task_id))?;
        self.push_config_store_checked()?
            .delete(&req.task_id, &req.id)
            .await?;
        self.reset_push_failures(&req.task_id, Some(&req.id));
        Ok(())
    }

    async fn get_extended_agent_card(
        &self,
        ctx: &CallContext,
        _req: GetExtendedAgentCardRequest,
    ) -> Result<AgentCard, A2AError> {
        self.authorize(&ctx.service_params, None)?;
        Self::require_capability(self.capabilities.extended_agent_card, || {
            A2AError::unsupported_operation(
                "the agent card does not declare an extended agent card",
            )
        })?;
        match (
            &self.extended_agent_card,
            self.capabilities.extended_agent_card,
        ) {
            (Some(resolver), _) => resolver.resolve(&ctx.service_params),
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
    use crate::task_store::{InMemoryTaskStore, TaskStore, TaskVersion, is_conflict};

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
            let task = Task::new(ctx.task_id.clone(), ctx.context_id.clone(), {
                let mut status = TaskStatus::new(TaskState::Completed);
                status.message = ctx.message;
                status
            });
            Box::pin(stream::once(async move { Ok(StreamResponse::Task(task)) }))
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let task = Task::new(
                ctx.task_id.clone(),
                ctx.context_id.clone(),
                TaskStatus::new(TaskState::Canceled),
            );
            Box::pin(stream::once(async move { Ok(StreamResponse::Task(task)) }))
        }
    }

    impl crate::AgentExecutor for PushEventExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let working = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
                ctx.task_id.clone(),
                ctx.context_id.clone(),
                TaskStatus::new(TaskState::Working),
            ));
            let completed = StreamResponse::Task({
                let mut task = Task::new(ctx.task_id.clone(), ctx.context_id.clone(), {
                    let mut status = TaskStatus::new(TaskState::Completed);
                    status.message = ctx.message;
                    status
                });
                task.history = ctx.stored_task.and_then(|task| task.history);
                task
            });

            Box::pin(stream::iter(vec![Ok(working), Ok(completed)]))
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let task = Task::new(
                ctx.task_id.clone(),
                ctx.context_id.clone(),
                TaskStatus::new(TaskState::Canceled),
            );
            Box::pin(stream::once(async move { Ok(StreamResponse::Task(task)) }))
        }
    }

    impl crate::AgentExecutor for ResumableExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let release = self.release.clone();
            let working_task = {
                let mut task = Task::new(
                    ctx.task_id.clone(),
                    ctx.context_id.clone(),
                    TaskStatus::new(TaskState::Working),
                );
                task.history = ctx.stored_task.and_then(|task| task.history);
                task
            };
            let completed_task = {
                let mut task = Task::new(
                    working_task.id.clone(),
                    working_task.context_id.clone(),
                    TaskStatus::new(TaskState::Completed),
                );
                task.history = working_task.history.clone();
                task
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
            let task = Task::new(
                ctx.task_id.clone(),
                ctx.context_id.clone(),
                TaskStatus::new(TaskState::Canceled),
            );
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
        StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
            ctx.task_id.clone(),
            ctx.context_id.clone(),
            {
                let mut status = TaskStatus::new(state);
                status.message = message;
                status
            },
        ))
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
            let update = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
                ctx.task_id.clone(),
                ctx.context_id.clone(),
                TaskStatus::new(state),
            ));
            Box::pin(stream::once(async move { Ok(update) }))
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let task = Task::new(
                ctx.task_id.clone(),
                ctx.context_id.clone(),
                TaskStatus::new(TaskState::Canceled),
            );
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
        async fn create(&self, task: &Task) -> Result<TaskVersion, A2AError> {
            self.inner.create(task).await
        }

        async fn update(
            &self,
            task: &Task,
            expected: TaskVersion,
        ) -> Result<TaskVersion, A2AError> {
            self.inner.update(task, expected).await
        }

        async fn get(&self, task_id: &str) -> Result<Option<StoredTask>, A2AError> {
            self.inner.get(task_id).await
        }

        async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
            self.inner.begin_cancel(task_id).await
        }

        async fn list(
            &self,
            req: &ListTasksRequest,
            _order: compat::TaskOrder,
        ) -> Result<ListTasksResponse, A2AError> {
            self.seen_page_size
                .store(req.page_size.unwrap_or(-1), Ordering::SeqCst);
            let served = if self.honour_page_size {
                req.page_size.unwrap_or(i32::MAX).max(0) as usize
            } else {
                self.count
            }
            .min(self.count);
            let tasks = (0..served)
                .map(|i| {
                    Task::new(
                        format!("t-{i:04}"),
                        "c1",
                        TaskStatus::new(TaskState::Completed),
                    )
                })
                .collect::<Vec<_>>();
            let total = tasks.len() as i32;
            Ok(ListTasksResponse::new(
                tasks,
                self.next_page_token.clone(),
                total,
                total,
            ))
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
                .map(|i| {
                    TaskPushNotificationConfig::new(
                        task_id.to_string(),
                        format!("https://example.com/hook/{i}"),
                    )
                    .with_id(format!("cfg-{i:04}"))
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
            let update = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
                ctx.task_id,
                ctx.context_id,
                TaskStatus::new(state),
            ));
            Box::pin(stream::once(async move { Ok(update) }))
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let event = match self.cancel {
                Cancel::Fails => Err(A2AError::internal("cancel failed")),
                Cancel::SendsAnInapplicableEvent => Ok(StreamResponse::ArtifactUpdate(
                    TaskArtifactUpdateEvent::new(
                        ctx.task_id,
                        ctx.context_id,
                        Artifact::new("missing", vec![Part::text("tail")]),
                    )
                    .with_append(true),
                )),
                Cancel::Cancels => Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
                    ctx.task_id,
                    ctx.context_id,
                    TaskStatus::new(TaskState::Canceled),
                ))),
            };
            Box::pin(stream::once(async move { event }))
        }
    }

    /// Pre-create a task so a message may legitimately reference it: A2A
    /// §3.4.2 forbids client-provided taskIds for *creating* tasks.
    async fn seed_task(handler: &DefaultRequestHandler, task_id: &str, context_id: &str) {
        handler
            .task_store
            .create(&Task::new(
                task_id,
                context_id,
                TaskStatus::new(TaskState::Submitted),
            ))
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
                &CallContext::default(),
                SendMessageRequest::new(make_message()),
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

        assert!(manager.admissions.is_empty());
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
            async move { handler.send_message(&CallContext::default(), req).await }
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
                let req = SendMessageRequest::new(message);
                let error = if streaming {
                    match handler
                        .send_streaming_message(&CallContext::default(), req)
                        .await
                    {
                        Ok(_) => panic!("invalid role was accepted"),
                        Err(error) => error,
                    }
                } else {
                    handler
                        .send_message(&CallContext::default(), req)
                        .await
                        .unwrap_err()
                };
                assert_eq!(error.code, error_code::INVALID_PARAMS);
                let received = role.as_str();
                assert_eq!(
                    error.message,
                    format!(
                        "client messages must have role ROLE_USER, got decoded role {received}"
                    )
                );
                assert_eq!(executions.load(Ordering::SeqCst), 0);
                let tasks = handler
                    .task_store
                    .list(
                        &ListTasksRequest::default(),
                        compat::TaskOrder::CreatedAtDesc,
                    )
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
            let request = SendMessageRequest::new(message);
            let error = if streaming {
                match handler
                    .send_streaming_message(&CallContext::default(), request)
                    .await
                {
                    Ok(_) => panic!("invalid role was accepted"),
                    Err(error) => error,
                }
            } else {
                handler
                    .send_message(&CallContext::default(), request)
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
            let request = SendMessageRequest::new(make_message());
            let task = if streaming {
                let mut stream = handler
                    .send_streaming_message(&CallContext::default(), request)
                    .await
                    .unwrap();
                match stream.next().await.unwrap().unwrap() {
                    StreamResponse::Task(task) => task,
                    other => panic!("expected task response, got {other:?}"),
                }
            } else {
                match handler
                    .send_message(&CallContext::default(), request)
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
                &CallContext::default(),
                CancelTaskRequest::new("pending-task"),
            )
            .await
            .unwrap();
        assert_eq!(task.status.state, TaskState::Canceled);
        assert_eq!(executions.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_send_message_creates_task() {
        let handler = make_handler();
        let ctx = CallContext::default();
        let req = SendMessageRequest::new(make_message());
        let result = handler.send_message(&ctx, req).await.unwrap();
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
        let ctx = CallContext::default();
        let req = SendMessageRequest::new(make_message());
        let mut stream = handler.send_streaming_message(&ctx, req).await.unwrap();
        let event = stream.next().await.unwrap().unwrap();
        assert!(matches!(event, StreamResponse::Task(_)));
    }

    /// DM-SERIAL-001: a live subscriber receives the published event, never
    /// a reload from the store, so the event carries the stamped timestamp.
    #[tokio::test]
    async fn test_streamed_task_event_has_a_backfilled_timestamp() {
        use futures::StreamExt;
        let handler = make_handler();
        let ctx = CallContext::default();
        let req = SendMessageRequest::new(make_message());
        let mut stream = handler.send_streaming_message(&ctx, req).await.unwrap();
        let event = stream.next().await.unwrap().unwrap();
        match event {
            StreamResponse::Task(task) => assert!(
                task.status.timestamp.is_some(),
                "a live-streamed task event must carry a backfilled timestamp"
            ),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_stream_disconnect_preserves_execution_for_resubscription() {
        use futures::StreamExt;

        let (handler, release) = make_resumable_handler();
        let ctx = CallContext::default();
        let mut message = make_message();
        message.task_id = Some("t-disconnect".into());
        message.context_id = Some("c-disconnect".into());
        seed_task(&handler, "t-disconnect", "c-disconnect").await;

        let mut stream = handler
            .send_streaming_message(&ctx, SendMessageRequest::new(message))
            .await
            .unwrap();

        let initial = stream.next().await.unwrap().unwrap();
        match initial {
            StreamResponse::Task(task) => assert_eq!(task.status.state, TaskState::Working),
            _ => panic!("expected initial working task"),
        }
        drop(stream);

        let mut resumed = handler
            .subscribe_to_task(&ctx, SubscribeToTaskRequest::new("t-disconnect"))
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

    impl ChannelEvent {
        /// The item, which the event must be.
        fn result(self) -> Result<StreamResponse, A2AError> {
            match self {
                ChannelEvent::Item(result) => result,
                ChannelEvent::TurnStarted(_) => panic!("expected an item, got a turn start"),
                ChannelEvent::TurnEnded(_) => panic!("expected an item, got a turn end"),
                ChannelEvent::Answer(_, message) => Ok(StreamResponse::Message(message)),
            }
        }
    }

    /// An execution on a channel of its own.
    fn active_execution(snapshot: Option<Task>) -> Arc<ActiveExecution> {
        let channels = Arc::new(TaskChannels::default());
        ActiveExecution::new(channels.hold("t"), snapshot)
    }

    // Two holds dropped at once on two threads: whichever is last still
    // closes the channel.
    #[test]
    fn holds_dropped_at_once_close_the_channel() {
        let channels = Arc::new(TaskChannels::default());
        for _ in 0..500 {
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let threads: Vec<_> = (0..2)
                .map(|_| {
                    let hold = channels.hold("t");
                    let barrier = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        barrier.wait();
                        drop(hold);
                    })
                })
                .collect();
            for thread in threads {
                thread.join().unwrap();
            }
            assert!(channels.is_empty());
        }
    }

    fn working_at(generation: i64) -> StreamResponse {
        let update = TaskStatusUpdateEvent::new("t", "c", TaskStatus::new(TaskState::Working));
        StreamResponse::StatusUpdate(update.with_generation(generation))
    }

    fn generations(events: &[StreamResponse]) -> Vec<i64> {
        events.iter().filter_map(generation_of).collect()
    }

    // A channel keeps its latest task events, heard or not, and nothing
    // else. A stream that resumes gets the kept events after its generation,
    // then, live, only what is sent after them.
    #[test]
    fn a_channel_keeps_its_latest_task_events_for_a_resume() {
        let channels = Arc::new(TaskChannels::default());
        let hold = channels.hold("t");
        for generation in 1..=70 {
            hold.send(ChannelEvent::Item(Ok(working_at(generation))));
        }
        hold.send(ChannelEvent::TurnEnded(None));
        hold.send(ChannelEvent::Item(Err(A2AError::internal("failed"))));
        let answer = StreamResponse::Message(make_message());
        hold.send(ChannelEvent::Item(Ok(answer)));

        // 64 kept: 7 to 70.
        let missed = hold.resume(6).1.unwrap();
        assert_eq!(generations(&missed), (7..=70).collect::<Vec<_>>());
        assert_eq!(missed.len(), REPLAY_CAPACITY);
        for seen in [5, 70, 99] {
            assert!(hold.resume(seen).1.is_none(), "{seen}");
        }

        let (mut receiver, missed) = hold.resume(68);
        assert_eq!(generations(&missed.unwrap()), [69, 70]);
        hold.send(ChannelEvent::Item(Ok(working_at(71))));
        let ChannelEvent::Item(Ok(live)) = receiver.try_recv().unwrap() else {
            panic!("expected a task event");
        };
        assert_eq!(generation_of(&live), Some(71));
        assert!(receiver.try_recv().is_err());
    }

    fn snapshot_at(generation: i64) -> StreamResponse {
        let status = TaskStatus::new(TaskState::Working);
        StreamResponse::Task(Task::new("t", "c", status).with_generation(generation))
    }

    // A whole task covers the events before it, so a channel keeps it alone:
    // a run of task snapshots does not fill the ring with copies of the task.
    #[test]
    fn a_whole_task_replaces_the_events_kept_before_it() {
        let channels = Arc::new(TaskChannels::default());
        let hold = channels.hold("t");
        for generation in 1..=5 {
            hold.send(ChannelEvent::Item(Ok(working_at(generation))));
        }
        for generation in 6..=200 {
            hold.send(ChannelEvent::Item(Ok(snapshot_at(generation))));
        }
        hold.send(ChannelEvent::Item(Ok(working_at(201))));
        hold.send(ChannelEvent::Item(Ok(working_at(202))));

        let kept = hold.kept();
        assert_eq!(
            generations(&kept.events.iter().cloned().collect::<Vec<_>>()),
            [200, 201, 202]
        );
        drop(kept);
        // A stream one behind the task still resumes; one further back opens
        // with the task.
        assert_eq!(generations(&hold.resume(199).1.unwrap()), [200, 201, 202]);
        assert!(hold.resume(150).1.is_none());
    }

    // A refused request takes back the push config it made, not one it named:
    // another call may have set that one meanwhile.
    #[tokio::test]
    async fn a_refused_requests_push_config_is_deleted_only_when_it_made_it() {
        let store = InMemoryPushConfigStore::new();
        let made = save_push_config(
            &store,
            None,
            TaskPushNotificationConfig::new("t", "http://x/"),
        )
        .await
        .unwrap();
        let id = made.made.clone().unwrap();
        assert!(store.get("t", &id).await.is_ok());
        made.undo(&store).await;
        assert!(store.get("t", &id).await.is_err());

        let mut named = TaskPushNotificationConfig::new("t", "http://x/");
        named.id = Some("hook".into());
        let named = save_push_config(&store, None, named).await.unwrap();
        assert!(named.made.is_none());
        named.undo(&store).await;
        assert!(store.get("t", "hook").await.is_ok());
    }

    fn working_of(generation: i64, text: &str) -> StreamResponse {
        let message = Message::new(Role::Agent, vec![Part::text(text)]);
        let status = TaskStatus::new(TaskState::Working).with_message(message);
        let update = TaskStatusUpdateEvent::new("t", "c", status);
        StreamResponse::StatusUpdate(update.with_generation(generation))
    }

    // The ring holds a megabyte at most: the oldest events go first, an event
    // too big to keep takes the ring with it, and a stream that resumes past
    // what is kept opens with the task.
    #[test]
    fn a_channel_keeps_no_more_than_its_byte_budget() {
        let channels = Arc::new(TaskChannels::default());
        let hold = channels.hold("t");
        let big = "x".repeat(REPLAY_BYTES / 4);
        for generation in 1..=10 {
            hold.send(ChannelEvent::Item(Ok(working_of(generation, &big))));
        }
        let kept = hold.kept();
        assert!(kept.bytes <= REPLAY_BYTES, "{}", kept.bytes);
        assert!(kept.events.len() < 4, "{}", kept.events.len());
        assert_eq!(kept.bytes, kept.sizes.iter().sum::<usize>());
        drop(kept);
        assert_eq!(generations(&hold.resume(9).1.unwrap()), [10]);
        assert!(hold.resume(2).1.is_none());

        // One that does not fit is not kept; the next is, and a stream past
        // the big one resumes from it.
        let huge = "x".repeat(REPLAY_BYTES);
        hold.send(ChannelEvent::Item(Ok(working_of(11, &huge))));
        assert_eq!(hold.kept().bytes, 0);
        hold.send(ChannelEvent::Item(Ok(working_at(12))));
        assert_eq!(generations(&hold.resume(11).1.unwrap()), [12]);
        assert!(hold.resume(10).1.is_none());
    }

    // A resume needs every generation after the caller's, with no gap.
    #[test]
    fn a_resume_needs_every_generation_since() {
        let kept: VecDeque<_> = [3, 4, 6, 7].into_iter().map(working_at).collect();
        assert_eq!(
            missed(&kept, 5).as_deref().map(generations),
            Some(vec![6, 7])
        );
        assert_eq!(missed(&kept, 6).as_deref().map(generations), Some(vec![7]));
        for seen in [1, 2, 3, 4, 7, i64::MAX] {
            assert!(missed(&kept, seen).is_none(), "{seen}");
        }
    }

    // The kept events live with the channel: its last hold dropped, they go.
    #[test]
    fn the_kept_events_go_with_the_channel() {
        let channels = Arc::new(TaskChannels::default());
        let hold = channels.hold("t");
        hold.send(ChannelEvent::Item(Ok(working_at(2))));
        assert!(hold.resume(1).1.is_some());
        drop(hold);
        assert!(channels.is_empty());
        assert!(channels.hold("t").resume(1).1.is_none());
    }

    // Once the turn is over and nothing listens, the task's channel is
    // closed: a stream that resumes one generation behind opens with the
    // task, as the events it missed went with the channel.
    #[tokio::test]
    async fn a_resume_after_the_channel_closed_opens_with_the_task() {
        let handler = make_input_required_handler();
        let task = task_awaiting_input(&handler).await;
        let channels = &handler.execution_manager.channels;
        within(async {
            while !channels.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let v1_1 = context(A2AVersion::V1_1);
        let resume = SubscribeToTaskRequest::new(&task.id).with_last_seen_generation(1);
        let mut stream = handler.subscribe_to_task(&v1_1, resume).await.unwrap();
        let first = within(stream.next()).await.unwrap().unwrap();
        assert!(
            matches!(&first, StreamResponse::Task(task) if task.generation == Some(2)),
            "{first:?}"
        );
    }

    // A long-poll's watch goes with it, whether it timed out or was dropped
    // while it waited.
    #[tokio::test(start_paused = true)]
    async fn a_long_poll_leaves_no_watch_behind() {
        let handler = make_input_required_handler();
        let task = task_awaiting_input(&handler).await;
        let v1_1 = context(A2AVersion::V1_1);
        let poll = GetTaskRequest::new(&task.id).with_current_generation(2);
        let polled = handler.get_task(&v1_1, poll.clone()).await.unwrap();
        assert_eq!(polled.generation, Some(2));
        assert_eq!(handler.writer.watchers(&task.id), 0);

        let mut waiting = Box::pin(handler.get_task(&v1_1, poll));
        within(async {
            while handler.writer.watchers(&task.id) == 0 {
                assert!(futures::poll!(&mut waiting).is_pending());
                tokio::task::yield_now().await;
            }
        })
        .await;
        drop(waiting);
        assert_eq!(handler.writer.watchers(&task.id), 0);
    }

    async fn snapshot_id(active: &ActiveExecution) -> TaskId {
        let state = active.state.read().await;
        state.snapshot_task.as_ref().unwrap().id.clone()
    }

    #[tokio::test]
    async fn test_active_execution_keeps_snapshot_without_subscribers() {
        let task = Task::new(
            "t-buffering",
            "c-buffering",
            TaskStatus::new(TaskState::Working),
        );
        let active = active_execution(Some(task.clone()));

        let event = StreamResponse::Task(task.clone());
        active.publish(Ok(&event), Some(task)).await;

        let mut receiver = active.subscribe();
        assert_eq!(snapshot_id(&active).await, "t-buffering");
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_active_execution_publishes_errors_to_subscribers() {
        let task = Task::new(
            "t-buffering-error",
            "c-buffering-error",
            TaskStatus::new(TaskState::Working),
        );
        let active = active_execution(Some(task));
        let mut receiver = active.subscribe();
        let error = A2AError::internal("execution failed");

        active.publish(Err(&error), None).await;

        let event = receiver.recv().await.unwrap();
        assert_eq!(event.result().unwrap_err().code, error.code);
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
            .send_streaming_message(&CallContext::default(), send_request())
            .await
            .unwrap()
            .collect()
            .await;
        assert!(matches!(events.last(), Some(Err(error)) if error.message == "executor exploded"));
        let task_id = task_id_for_event(events[0].as_ref().unwrap())
            .unwrap()
            .to_owned();

        let task = handler
            .get_task(&CallContext::default(), GetTaskRequest::new(task_id))
            .await
            .unwrap();
        assert_eq!(task.status.state, TaskState::Failed);
        assert_eq!(
            task.status.message.as_ref().and_then(Message::text),
            Some("Internal error")
        );
    }

    /// An event the server cannot apply fails the task the same way, once
    /// the task exists.
    #[tokio::test]
    async fn test_unappliable_event_leaves_the_task_failed() {
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(|ctx: &ExecutorContext| {
                let working = status_event(ctx, TaskState::Working, None);
                let append = StreamResponse::ArtifactUpdate(
                    TaskArtifactUpdateEvent::new(
                        ctx.task_id.clone(),
                        ctx.context_id.clone(),
                        Artifact::new("unknown", vec![Part::text("more")]),
                    )
                    .with_append(true),
                );
                vec![(None, Ok(working)), (None, Ok(append))]
            }),
            InMemoryTaskStore::new(),
        );
        let error = handler
            .send_message(&CallContext::default(), send_request())
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::INVALID_AGENT_RESPONSE);

        let listed = handler
            .list_tasks(&CallContext::default(), ListTasksRequest::default())
            .await
            .unwrap();
        assert_eq!(listed.tasks[0].status.state, TaskState::Failed);
    }

    /// A push the sender cannot deliver leaves the task as the executor left
    /// it: delivery is off the write path.
    #[tokio::test]
    async fn test_failed_push_does_not_fail_the_task() {
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(|ctx: &ExecutorContext| {
                vec![(None, Ok(status_event(ctx, TaskState::Working, None)))]
            }),
            InMemoryTaskStore::new(),
        )
        .with_push_notifications(
            InMemoryPushConfigStore::new(),
            crate::HttpPushSender::new(None),
        );
        let mut request = send_request();
        // A loopback webhook is refused by the default URL validation.
        request.configuration = Some(
            SendMessageConfiguration::default().with_task_push_notification_config({
                let mut config = push_config("");
                config.url = "http://127.0.0.1:9/callback".into();
                config
            }),
        );
        handler
            .send_message(&CallContext::default(), request)
            .await
            .unwrap();

        let listed = handler
            .list_tasks(&CallContext::default(), ListTasksRequest::default())
            .await
            .unwrap();
        assert_eq!(listed.tasks[0].status.state, TaskState::Working);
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
        request.configuration =
            Some(SendMessageConfiguration::default().with_return_immediately(true));
        handler
            .send_message(&CallContext::default(), request)
            .await
            .unwrap();
        let task_id = handler
            .list_tasks(&CallContext::default(), ListTasksRequest::default())
            .await
            .unwrap()
            .tasks[0]
            .id
            .clone();
        let canceled = handler
            .cancel_task(
                &CallContext::default(),
                CancelTaskRequest::new(task_id.clone()),
            )
            .await
            .unwrap();
        assert_eq!(canceled.status.state, TaskState::Canceled);

        let stored = handler
            .get_task(&CallContext::default(), GetTaskRequest::new(task_id))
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
        let ctx = CallContext::default();
        let ask = {
            let mut request = send_request();
            request.message = Some(Message::new(Role::User, vec![Part::text("ask")]));
            request
        };
        handler.send_message(&ctx, ask).await.unwrap();
        let task_id = handler
            .list_tasks(&ctx, ListTasksRequest::default())
            .await
            .unwrap()
            .tasks[0]
            .id
            .clone();
        let answer = {
            let mut request = send_request();
            request.message = Some({
                let mut message = Message::new(Role::User, vec![Part::text("main.rs")]);
                message.task_id = Some(task_id.clone());
                message
            });
            request
        };
        handler.send_message(&ctx, answer).await.unwrap();

        let task = handler
            .get_task(&ctx, GetTaskRequest::new(task_id))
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
                        StreamResponse::Task(
                            Task::new(
                                ctx.task_id.clone(),
                                ctx.context_id.clone(),
                                TaskStatus::new(TaskState::InputRequired)
                                    .with_message(question.clone()),
                            )
                            .with_history(vec![ask.clone(), question]),
                        )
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
            let ctx = CallContext::default();
            let request = {
                let mut request = send_request();
                request.message = Some(message);
                request
            };
            if streaming {
                let _: Vec<_> = handler
                    .send_streaming_message(&ctx, request)
                    .await
                    .unwrap()
                    .collect()
                    .await;
            } else {
                handler.send_message(&ctx, request).await.unwrap();
            }
        }

        let ctx = CallContext::default();
        turn(
            handler,
            streaming,
            Message::new(Role::User, vec![Part::text("ask")]),
        )
        .await;
        let task_id = handler
            .list_tasks(&ctx, ListTasksRequest::default())
            .await
            .unwrap()
            .tasks[0]
            .id
            .clone();
        let answer = {
            let mut message = Message::new(Role::User, vec![Part::text("main.rs")]);
            message.task_id = Some(task_id.clone());
            message
        };
        turn(handler, streaming, answer).await;
        let task = handler
            .get_task(&ctx, GetTaskRequest::new(task_id))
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
                let task = Task::new(
                    ctx.task_id.clone(),
                    ctx.context_id.clone(),
                    TaskStatus::new(TaskState::Completed),
                )
                .with_history(history);
                vec![(None, Ok(StreamResponse::Task(task)))]
            }),
            InMemoryTaskStore::new(),
        );
        let request = {
            let mut request = send_request();
            request.configuration =
                Some(SendMessageConfiguration::default().with_history_length(1));
            request
        };
        let events: Vec<_> = handler
            .send_streaming_message(&CallContext::default(), request)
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
            .send_message(&CallContext::default(), send_request())
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::INVALID_AGENT_RESPONSE);
    }

    /// Client-written artifacts are refused, not dropped, unless the card
    /// declares them (UA-1); a 1.0 caller's are refused as before. The
    /// executor never runs. An empty list is no write.
    #[tokio::test]
    async fn test_client_written_artifacts_are_refused_unless_declared() {
        let runs = Arc::new(AtomicI32::new(0));
        let handler = |declared: Option<bool>| {
            let runs = runs.clone();
            let executor = ScriptedExecutor(move |_: &ExecutorContext| {
                runs.fetch_add(1, Ordering::SeqCst);
                let reply = Message::new(Role::Agent, vec![Part::text("ok")]);
                vec![(None, Ok(StreamResponse::Message(reply)))]
            });
            let mut capabilities = AgentCapabilities::default();
            capabilities.user_artifacts = declared;
            DefaultRequestHandler::new(executor, InMemoryTaskStore::new())
                .with_capabilities(capabilities)
        };
        let update =
            TaskArtifactUpdateEvent::new("", "", Artifact::new("a1", vec![Part::text("x")]));
        let refused = send_request().with_artifact_updates(vec![update]);
        let v1_1 = CallContext::default().with_version(A2AVersion::V1_1);
        for (declared, ctx) in [
            (Some(true), CallContext::default()),
            (None, v1_1.clone()),
            (Some(false), v1_1.clone()),
        ] {
            let handler = handler(declared);
            let error = handler
                .send_message(&ctx, refused.clone())
                .await
                .unwrap_err();
            assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
            let error = handler
                .send_streaming_message(&ctx, refused.clone())
                .await
                .err()
                .unwrap();
            assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
        }
        assert_eq!(runs.load(Ordering::SeqCst), 0);

        let empty = send_request().with_artifact_updates(Vec::new());
        let response = handler(None)
            .send_message(&CallContext::default(), empty)
            .await
            .unwrap();
        assert!(matches!(response, SendMessageResponse::Message(_)));
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // Declared, a 1.1 caller's are taken; a Message answer saves nothing.
        let handler = handler(Some(true));
        let response = handler.send_message(&v1_1, refused).await.unwrap();
        assert!(matches!(response, SendMessageResponse::Message(_)));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        let listed = handler
            .list_tasks(&v1_1, ListTasksRequest::default())
            .await
            .unwrap();
        assert!(listed.tasks.is_empty());
    }

    /// A payload only the server sends: a `MessageUpdate`, or with `error`
    /// a StreamError.
    fn server_payload(ctx: &ExecutorContext, error: bool) -> StreamResponse {
        if error {
            return StreamResponse::Error(
                StreamError::new("INVALID_ARGUMENT").with_task_id(ctx.task_id.clone()),
            );
        }
        StreamResponse::MessageUpdate(TaskMessageUpdateEvent::new(
            ctx.task_id.clone(),
            ctx.context_id.clone(),
            Message::new(Role::User, vec![Part::text("hi")]),
        ))
    }

    /// A `MessageUpdate` or `Error` from the executor is an invalid agent
    /// response: first, it creates no task; after the task's own events, the
    /// task fails.
    #[tokio::test]
    async fn test_a_server_payload_from_the_executor_is_an_invalid_agent_response() {
        for (error, after_working) in [(false, false), (true, false), (false, true), (true, true)] {
            let handler = DefaultRequestHandler::new(
                ScriptedExecutor(move |ctx: &ExecutorContext| {
                    let mut steps = Vec::new();
                    if after_working {
                        steps.push((None, Ok(status_event(ctx, TaskState::Working, None))));
                    }
                    steps.push((None, Ok(server_payload(ctx, error))));
                    steps
                }),
                InMemoryTaskStore::new(),
            );
            let response = handler
                .send_message(&CallContext::default(), send_request())
                .await;
            let code = response.map(|_| ()).unwrap_err().code;
            assert_eq!(
                code,
                error_code::INVALID_AGENT_RESPONSE,
                "{error} {after_working}"
            );

            let listed = handler
                .list_tasks(&CallContext::default(), ListTasksRequest::default())
                .await
                .unwrap();
            let states: Vec<_> = listed
                .tasks
                .into_iter()
                .map(|task| task.status.state)
                .collect();
            let want = if after_working {
                vec![TaskState::Failed]
            } else {
                vec![]
            };
            assert_eq!(states, want, "{error} {after_working}");
        }
    }

    /// The same holds for the events of a cancellation.
    #[tokio::test]
    async fn test_a_server_payload_from_a_cancellation_is_an_invalid_agent_response() {
        for error in [false, true] {
            let handler = DefaultRequestHandler::new(
                ScriptedExecutor(move |ctx: &ExecutorContext| {
                    vec![(None, Ok(server_payload(ctx, error)))]
                }),
                InMemoryTaskStore::new(),
            );
            let task = Task::new("t1", "c1", TaskStatus::new(TaskState::Working));
            handler.task_store.create(&task).await.unwrap();
            let code = handler
                .cancel_task(&CallContext::default(), CancelTaskRequest::new("t1"))
                .await
                .unwrap_err()
                .code;
            assert_eq!(code, error_code::INVALID_AGENT_RESPONSE, "{error}");
        }
    }

    /// Nothing may follow a Message that answered the request: the response
    /// stream ends at the Message (§3.1.2), and the later event fails the
    /// continued task in the store.
    #[tokio::test]
    async fn test_event_after_an_answering_message_fails_the_task_behind_the_closed_stream() {
        let handler = DefaultRequestHandler::new(
            ScriptedExecutor(|ctx: &ExecutorContext| {
                if ctx.message.as_ref().and_then(Message::text) == Some("ask") {
                    return vec![(None, Ok(status_event(ctx, TaskState::InputRequired, None)))];
                }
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
        let task_id = ask_for_input(&handler).await.id;
        let stream = handler
            .send_streaming_message(&CallContext::default(), follow_up(&task_id))
            .await
            .unwrap();
        let events = within(stream.collect::<Vec<_>>()).await;
        assert!(
            matches!(&events[..], [Ok(StreamResponse::Message(_))]),
            "{events:?}"
        );

        timeout(Duration::from_secs(5), async {
            while handler.execution_manager.get(&task_id).await.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let task = handler
            .get_task(&CallContext::default(), GetTaskRequest::new(task_id))
            .await
            .unwrap();
        assert_eq!(task.status.state, TaskState::Failed);
    }

    /// The id of the one execution the handler runs.
    async fn only_execution_id(handler: &DefaultRequestHandler) -> TaskId {
        let executions = handler.execution_manager.executions.read().await;
        assert_eq!(executions.len(), 1);
        executions.keys().next().unwrap().clone()
    }

    /// A task the executor leaves awaiting input on "ask".
    async fn ask_for_input(handler: &DefaultRequestHandler) -> Task {
        let ask = {
            let mut request = send_request();
            request.message = Some(Message::new(Role::User, vec![Part::text("ask")]));
            request
        };
        let response = handler.send_message(&CallContext::default(), ask).await;
        let Ok(SendMessageResponse::Task(task)) = response else {
            panic!("expected a task awaiting input: {response:?}");
        };
        assert_eq!(task.status.state, TaskState::InputRequired);
        task
    }

    /// A message that continues the task.
    fn follow_up(task_id: &str) -> SendMessageRequest {
        let mut request = send_request();
        request.message = Some({
            let mut message = Message::new(Role::User, vec![Part::text("go")]);
            message.task_id = Some(task_id.into());
            message
        });
        request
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
            .send_streaming_message(&CallContext::default(), send_request())
            .await
            .unwrap();
        let task_id = only_execution_id(&handler).await;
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
                match events.recv().await.unwrap().result() {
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
        let request = CancelTaskRequest::new(task_id);
        tokio::spawn(async move { handler.cancel_task(&CallContext::default(), request).await })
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
        let task_id = ask_for_input(&handler).await.id;
        let mut stream = handler
            .send_streaming_message(&CallContext::default(), follow_up(&task_id))
            .await
            .unwrap();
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
        let task_id = ask_for_input(&handler).await.id;
        let _stream = handler
            .send_streaming_message(&CallContext::default(), follow_up(&task_id))
            .await
            .unwrap();
        let subscription = handler
            .subscribe_to_task(
                &CallContext::default(),
                SubscribeToTaskRequest::new(task_id.clone()),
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
                    if task.status.state == TaskState::InputRequired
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
        let ctx = CallContext::default();
        let task = ask_for_input(&handler).await;
        let subscription = handler
            .subscribe_to_task(&ctx, SubscribeToTaskRequest::new(task.id.clone()))
            .await
            .unwrap();

        let _stream = handler
            .send_streaming_message(&ctx, follow_up(&task.id))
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
            .send_streaming_message(&CallContext::default(), request)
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
            .get_task(&CallContext::default(), GetTaskRequest::new(id))
            .await
            .unwrap()
    }

    fn artifact_event(ctx: &ExecutorContext, text: &str, append: Option<bool>) -> StreamResponse {
        StreamResponse::ArtifactUpdate({
            let mut event = TaskArtifactUpdateEvent::new(
                ctx.task_id.clone(),
                ctx.context_id.clone(),
                Artifact::new("a-1", vec![Part::text(text)]),
            );
            event.append = append;
            event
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
        let request = {
            let mut request = send_request();
            request.configuration =
                Some(SendMessageConfiguration::default().with_history_length(0));
            request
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
                let working = StreamResponse::Task(Task::new(
                    ctx.task_id.clone(),
                    ctx.context_id.clone(),
                    TaskStatus::new(TaskState::Working),
                ));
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

        let answer = {
            let mut request = send_request();
            request.message = Some({
                let mut message = Message::new(Role::User, vec![Part::text("done")]);
                message.task_id = Some(task.id.clone());
                message
            });
            request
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
        let task = Task::new(
            "t-error-no-sub",
            "c-error-no-sub",
            TaskStatus::new(TaskState::Working),
        );
        let active = active_execution(Some(task.clone()));
        let error = A2AError::internal("execution failed");

        // Publish error without any subscribers
        active.publish(Err(&error), Some(task.clone())).await;

        // Subscribe to verify snapshot was updated but no event was buffered
        let mut receiver = active.subscribe();
        assert_eq!(snapshot_id(&active).await, "t-error-no-sub");
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_active_execution_publishes_events_with_snapshot_updates() {
        let initial_task = Task::new(
            "t-snapshot-update",
            "c-snapshot-update",
            TaskStatus::new(TaskState::Working),
        );
        let active = active_execution(Some(initial_task.clone()));
        let mut receiver = active.subscribe();

        let updated_task = Task::new(
            "t-snapshot-update",
            "c-snapshot-update",
            TaskStatus::new(TaskState::Working),
        );

        let event = StreamResponse::Task(updated_task.clone());
        active.publish(Ok(&event), Some(updated_task.clone())).await;

        // Verify event was published to subscriber
        let published = receiver.recv().await.unwrap();
        match published.result() {
            Ok(StreamResponse::Task(task)) => {
                assert_eq!(task.id, "t-snapshot-update");
            }
            _ => panic!("expected Ok(Task) event"),
        }

        // Verify snapshot was updated
        assert_eq!(snapshot_id(&active).await, "t-snapshot-update");
    }

    #[tokio::test]
    async fn test_active_execution_broadcasts_to_multiple_subscribers() {
        let task = Task::new(
            "t-multi-sub",
            "c-multi-sub",
            TaskStatus::new(TaskState::Working),
        );
        let active = active_execution(Some(task.clone()));

        // Create two subscribers
        let mut sub1 = active.subscribe();
        let mut sub2 = active.subscribe();

        let event = StreamResponse::Task(task);
        active.publish(Ok(&event), None).await;

        // Both subscribers should receive the same event
        let evt1 = sub1.recv().await.unwrap();
        let evt2 = sub2.recv().await.unwrap();

        assert!(matches!(evt1.result(), Ok(StreamResponse::Task(_))));
        assert!(matches!(evt2.result(), Ok(StreamResponse::Task(_))));
    }

    #[tokio::test]
    async fn test_get_task_not_found() {
        let handler = make_handler();
        let ctx = CallContext::default();
        let req = GetTaskRequest::new("nonexistent");
        let result = handler.get_task(&ctx, req).await;
        assert!(result.is_err());
    }

    // A2A §3.4.2 / §3.4.3: taskId and contextId rules on send_message (#248).

    fn send_req(task_id: Option<&str>, context_id: Option<&str>) -> SendMessageRequest {
        let mut msg = make_message();
        msg.task_id = task_id.map(Into::into);
        msg.context_id = context_id.map(Into::into);
        SendMessageRequest::new(msg)
    }

    #[tokio::test]
    async fn test_send_message_rejects_unsupported_content_type() {
        install_crypto_provider();
        let handler = make_handler().with_default_input_modes(vec!["text/plain".into()]);
        let mut req = send_req(None, None);
        req.message.as_mut().unwrap().parts = vec![
            Part::data(serde_json::json!({"value": "unsupported"}))
                .with_media_type("application/x-unsupported-type-12345"),
        ];
        let err = handler
            .send_message(&CallContext::default(), req)
            .await
            .expect_err("an undeclared content type must be rejected");
        assert_eq!(err.code, error_code::CONTENT_TYPE_NOT_SUPPORTED);
    }

    #[tokio::test]
    async fn test_send_message_accepts_a_declared_content_type() {
        install_crypto_provider();
        let handler = make_handler().with_default_input_modes(vec!["text/plain".into()]);
        let mut req = send_req(None, None);
        req.message.as_mut().unwrap().parts =
            vec![Part::text("hello").with_media_type("text/plain")];
        handler
            .send_message(&CallContext::default(), req)
            .await
            .expect("a declared content type must be accepted");
    }

    #[tokio::test]
    async fn test_send_message_allows_any_content_type_when_none_declared() {
        install_crypto_provider();
        let handler = make_handler();
        let mut req = send_req(None, None);
        req.message.as_mut().unwrap().parts = vec![
            Part::data(serde_json::json!({"value": "x"})).with_media_type("application/x-anything"),
        ];
        handler
            .send_message(&CallContext::default(), req)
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
            .send_message(&CallContext::default(), send_req(Some("t-absent"), None))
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
            .create(&Task::new(
                "t-done",
                "c-done",
                TaskStatus::new(TaskState::Completed),
            ))
            .await
            .unwrap();
        let err = handler
            .send_message(&CallContext::default(), send_req(Some("t-done"), None))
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
                &CallContext::default(),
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
            .send_message(
                &CallContext::default(),
                send_req(Some("t-ok"), Some("c-ok")),
            )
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
            .send_message(&CallContext::default(), SendMessageRequest::new(turn1))
            .await
            .unwrap();
        let task_id = match resp1 {
            SendMessageResponse::Task(t) => t.id,
            _ => panic!("expected a task"),
        };

        for text in ["turn two", "done"] {
            let mut turn = make_message();
            turn.task_id = Some(task_id.clone());
            turn.parts = vec![Part::text(text)];
            handler
                .send_message(&CallContext::default(), SendMessageRequest::new(turn))
                .await
                .unwrap();
        }

        let task = handler
            .task_store
            .get(&task_id)
            .await
            .unwrap()
            .unwrap()
            .task;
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
                &CallContext::default(),
                SendMessageRequest::new(message)
                    .with_configuration(SendMessageConfiguration::default().with_history_length(0)),
            )
            .await
            .unwrap();
        let task = match resp {
            SendMessageResponse::Task(t) => t,
            _ => panic!("expected a task"),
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
            .send_message(&CallContext::default(), send_req(Some("t-infer"), None))
            .await
            .unwrap();
        let task = handler
            .task_store
            .get("t-infer")
            .await
            .unwrap()
            .unwrap()
            .task;
        assert_eq!(task.context_id, "c-infer");
    }

    #[tokio::test]
    async fn test_send_message_without_task_id_still_creates_one() {
        install_crypto_provider();
        let handler = make_handler();
        // The server generates the id. A contextId alone is allowed and starts
        // a new task within that conversation.
        let resp = handler
            .send_message(&CallContext::default(), send_req(None, Some("c-new")))
            .await
            .expect("a message with no taskId must still create a task");
        let _ = resp;
        let listed = handler
            .task_store
            .list(
                &ListTasksRequest::default().with_context_id("c-new"),
                compat::TaskOrder::CreatedAtDesc,
            )
            .await
            .unwrap();
        assert_eq!(listed.tasks.len(), 1);
        assert_eq!(listed.tasks[0].context_id, "c-new");
    }

    #[tokio::test]
    async fn test_get_task_after_send() {
        let handler = make_handler();
        let ctx = CallContext::default();
        let mut msg = make_message();
        msg.task_id = Some("t1".into());
        msg.context_id = Some("c1".into());
        seed_task(&handler, "t1", "c1").await;
        let req = SendMessageRequest::new(msg);
        handler.send_message(&ctx, req).await.unwrap();
        let task = handler
            .get_task(&ctx, GetTaskRequest::new("t1"))
            .await
            .unwrap();
        assert_eq!(task.id, "t1");
    }

    #[tokio::test]
    async fn test_list_tasks() {
        let handler = make_handler();
        let ctx = CallContext::default();
        let req = ListTasksRequest::default();
        let resp = handler.list_tasks(&ctx, req).await.unwrap();
        assert!(resp.tasks.is_empty());
    }

    /// ListTasks omits artifacts unless `includeArtifacts` is true (§3.1.4).
    #[tokio::test]
    async fn test_list_tasks_includes_artifacts_only_on_request() {
        let store = InMemoryTaskStore::new();
        store
            .create(
                &Task::new(
                    "t-artifact",
                    "ctx",
                    TaskStatus::new(TaskState::Completed).with_timestamp(chrono::Utc::now()),
                )
                .with_artifacts(vec![Artifact::new("a1", vec![Part::text("result")])]),
            )
            .await
            .unwrap();
        let handler = DefaultRequestHandler::new(EchoExecutor, store);
        let ctx = CallContext::default();
        for (include_artifacts, expected) in
            [(None, false), (Some(false), false), (Some(true), true)]
        {
            let resp = handler
                .list_tasks(&ctx, {
                    let mut request = ListTasksRequest::default();
                    request.include_artifacts = include_artifacts;
                    request
                })
                .await
                .unwrap();
            assert_eq!(
                resp.tasks[0].artifacts.is_some(),
                expected,
                "include_artifacts={include_artifacts:?}"
            );
        }
    }

    /// An artifact, then COMPLETED: a task with artifacts, history and a
    /// timeline for a view to leave out.
    fn artifact_steps(ctx: &ExecutorContext) -> Vec<Step> {
        let artifact = Artifact::new("a1", vec![Part::text("result")]);
        let added =
            TaskArtifactUpdateEvent::new(ctx.task_id.clone(), ctx.context_id.clone(), artifact);
        let done = status_event(ctx, TaskState::Completed, None);
        [StreamResponse::ArtifactUpdate(added), done]
            .into_iter()
            .map(|event| (None, Ok(event)))
            .collect()
    }

    fn artifact_handler() -> DefaultRequestHandler {
        DefaultRequestHandler::new(ScriptedExecutor(artifact_steps), InMemoryTaskStore::new())
    }

    /// A message whose configuration asks for `view`.
    fn send_with_view(view: Option<TaskView>) -> SendMessageRequest {
        let mut configuration = SendMessageConfiguration::default();
        configuration.task_view = view;
        let mut request = send_request();
        request.configuration = Some(configuration);
        request
    }

    fn sent_task(response: SendMessageResponse) -> Task {
        match response {
            SendMessageResponse::Task(task) => task,
            other => panic!("expected a task, got {other:?}"),
        }
    }

    /// Whether `task` has artifacts, history and a timeline.
    fn fields(task: &Task) -> (bool, bool, bool) {
        let Task {
            artifacts,
            history,
            timeline,
            ..
        } = task;
        (artifacts.is_some(), history.is_some(), timeline.is_some())
    }

    const ALL_FIELDS: (bool, bool, bool) = (true, true, true);
    const SUMMARY_FIELDS: (bool, bool, bool) = (false, false, false);

    #[tokio::test]
    async fn test_get_task_returns_the_fields_of_the_view() {
        let handler = artifact_handler();
        let (v1_0, v1_1) = (context(A2AVersion::V1_0), context(A2AVersion::V1_1));
        let id = sent_task(handler.send_message(&v1_1, send_request()).await.unwrap()).id;
        for (view, expected) in [
            (None, ALL_FIELDS),
            (Some(TaskView::Unspecified), ALL_FIELDS),
            (Some(TaskView::Full), ALL_FIELDS),
            (Some(TaskView::Summary), SUMMARY_FIELDS),
        ] {
            let mut get = GetTaskRequest::new(id.clone());
            get.view = view;
            let task = handler.get_task(&v1_1, get).await.unwrap();
            assert_eq!(fields(&task), expected, "{view:?}");
            assert_eq!(task.id, id);
            assert_eq!(task.status.state, TaskState::Completed);
            assert_eq!(task.generation, Some(3), "{view:?}");
        }

        // The deprecated historyLength still caps a full view's history.
        let capped = GetTaskRequest::new(id.clone())
            .with_view(TaskView::Full)
            .with_history_length(0);
        let task = handler.get_task(&v1_1, capped).await.unwrap();
        assert_eq!(task.history, Some(Vec::new()));
        assert!(task.timeline.is_some_and(|timeline| timeline.len() == 2));

        // A 1.0 caller has no views.
        let plain = GetTaskRequest::new(id.clone());
        let plain = handler.get_task(&v1_0, plain).await.unwrap();
        let summary = GetTaskRequest::new(id).with_view(TaskView::Summary);
        assert_eq!(handler.get_task(&v1_0, summary).await.unwrap(), plain);
        assert_eq!(fields(&plain), (true, true, false));
    }

    #[tokio::test]
    async fn test_send_message_returns_the_fields_of_the_task_view() {
        let handler = artifact_handler();
        let (v1_0, v1_1) = (context(A2AVersion::V1_0), context(A2AVersion::V1_1));
        for (view, expected) in [
            (None, ALL_FIELDS),
            (Some(TaskView::Full), ALL_FIELDS),
            (Some(TaskView::Summary), SUMMARY_FIELDS),
        ] {
            let sent = handler.send_message(&v1_1, send_with_view(view)).await;
            let task = sent_task(sent.unwrap());
            assert_eq!(fields(&task), expected, "{view:?}");
            assert_eq!(task.status.state, TaskState::Completed);
            // The view shapes the answer, not the task.
            let stored = handler.get_task(&v1_1, GetTaskRequest::new(task.id)).await;
            assert_eq!(fields(&stored.unwrap()), ALL_FIELDS);
        }

        // A streamed task too, here the task as created, before the artifact,
        // and the events after it are as they were.
        for (view, expected) in [
            (None, (false, true, true)),
            (Some(TaskView::Summary), SUMMARY_FIELDS),
        ] {
            let events: Vec<_> = handler
                .send_streaming_message(&v1_1, send_with_view(view))
                .await
                .unwrap()
                .map(Result::unwrap)
                .collect()
                .await;
            assert!(
                matches!(&events[..], [
                    StreamResponse::Task(task),
                    StreamResponse::ArtifactUpdate(_),
                    StreamResponse::StatusUpdate(_),
                ] if fields(task) == expected),
                "{view:?}: {events:?}"
            );
        }

        // A 1.0 caller has no views.
        let sent = handler
            .send_message(&v1_0, send_with_view(Some(TaskView::Summary)))
            .await;
        assert_eq!(fields(&sent_task(sent.unwrap())), (true, true, false));
    }

    #[tokio::test]
    async fn test_list_tasks_returns_the_fields_of_the_view() {
        let handler = artifact_handler();
        let (v1_0, v1_1) = (context(A2AVersion::V1_0), context(A2AVersion::V1_1));
        handler.send_message(&v1_1, send_request()).await.unwrap();
        let list = |view: Option<TaskView>, include_artifacts: Option<bool>| {
            let mut request = ListTasksRequest::default();
            (request.view, request.include_artifacts) = (view, include_artifacts);
            request
        };
        for (view, include_artifacts, expected) in [
            // No view: artifacts on request, and never a timeline.
            (None, None, (false, true, false)),
            (None, Some(true), (true, true, false)),
            (Some(TaskView::Unspecified), Some(true), (true, true, false)),
            // A view ignores includeArtifacts.
            (Some(TaskView::Full), Some(false), ALL_FIELDS),
            (Some(TaskView::Full), None, ALL_FIELDS),
            (Some(TaskView::Summary), Some(true), SUMMARY_FIELDS),
        ] {
            let page = handler
                .list_tasks(&v1_1, list(view, include_artifacts))
                .await;
            let tasks = page.unwrap().tasks;
            assert_eq!(tasks.len(), 1);
            let case = format!("{view:?} {include_artifacts:?}");
            assert_eq!(fields(&tasks[0]), expected, "{case}");
        }

        let mut capped = list(Some(TaskView::Full), None);
        capped.history_length = Some(0);
        let page = handler.list_tasks(&v1_1, capped).await.unwrap();
        assert_eq!(page.tasks[0].history, Some(Vec::new()));

        // A 1.0 caller has no views: includeArtifacts decides.
        let page = handler.list_tasks(&v1_0, list(Some(TaskView::Full), Some(false)));
        assert_eq!(fields(&page.await.unwrap().tasks[0]), (false, true, false));
    }

    /// ACTS CORE-LIST-004 and CORE-LIST-005: A is created first and
    /// updated last.
    #[tokio::test]
    async fn test_list_tasks_order_follows_the_caller_version() {
        let ticks = Arc::new(std::sync::atomic::AtomicI64::new(1_000));
        let handler = make_input_required_handler().with_clock(Arc::new(move || {
            chrono::DateTime::from_timestamp(ticks.fetch_add(1, Ordering::SeqCst), 0).unwrap()
        }));
        let a = task_awaiting_input(&handler).await.id;
        let b = task_awaiting_input(&handler).await.id;
        let (v1_0, v1_1) = (context(A2AVersion::V1_0), context(A2AVersion::V1_1));
        let answer = handler.send_message(&v1_0, follow_up(&a)).await;
        assert_eq!(
            sent_task(answer.unwrap()).status.state,
            TaskState::Completed
        );

        let ids =
            |page: ListTasksResponse| page.tasks.into_iter().map(|t| t.id).collect::<Vec<_>>();
        let by_update = handler.list_tasks(&v1_0, ListTasksRequest::default());
        assert_eq!(ids(by_update.await.unwrap()), [a.clone(), b.clone()]);
        let by_creation = handler.list_tasks(&v1_1, ListTasksRequest::default());
        assert_eq!(ids(by_creation.await.unwrap()), [b.clone(), a.clone()]);

        // Each version pages its own order, and takes no token of the other.
        for (ctx, other, order) in [(&v1_0, &v1_1, [&a, &b]), (&v1_1, &v1_0, [&b, &a])] {
            let one = ListTasksRequest::default().with_page_size(1);
            let first = handler.list_tasks(ctx, one.clone()).await.unwrap();
            let next = one.with_page_token(first.next_page_token.clone());
            assert_eq!(ids(first), [order[0].clone()]);
            let second = handler.list_tasks(ctx, next.clone()).await.unwrap();
            assert!(second.next_page_token.is_empty());
            assert_eq!(ids(second), [order[1].clone()]);
            let error = handler.list_tasks(other, next).await.unwrap_err();
            assert_eq!(error.code, error_code::INVALID_PARAMS);
        }
    }

    #[tokio::test]
    async fn test_cancel_task_not_found() {
        let handler = make_handler();
        let ctx = CallContext::default();
        let req = CancelTaskRequest::new("nonexistent");
        let result = handler.cancel_task(&ctx, req).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_cancel_task_working() {
        let handler = make_handler();
        let ctx = CallContext::default();
        // First create a task via the store directly
        let task = Task::new("t2", "c2", TaskStatus::new(TaskState::Working));
        handler.task_store.create(&task).await.unwrap();
        let req = CancelTaskRequest::new("t2");
        let result = handler.cancel_task(&ctx, req).await.unwrap();
        assert_eq!(result.status.state, TaskState::Canceled);
    }

    /// The other test executors cancel a working task too.
    #[tokio::test]
    async fn test_cancel_task_working_with_other_executors() {
        install_crypto_provider();
        let handlers = [
            make_push_delivery_handler(),
            make_resumable_handler().0,
            DefaultRequestHandler::new(MultiTurnExecutor, InMemoryTaskStore::new()),
        ];
        for handler in handlers {
            let task = Task::new("t1", "c1", TaskStatus::new(TaskState::Working));
            handler.task_store.create(&task).await.unwrap();
            let req = CancelTaskRequest::new("t1");
            let task = handler
                .cancel_task(&CallContext::default(), req)
                .await
                .unwrap();
            assert_eq!(task.status.state, TaskState::Canceled);
        }
    }

    #[tokio::test]
    async fn test_cancel_task_concurrent_both_succeed_idempotently() {
        let handler = Arc::new(make_handler());
        let ctx = CallContext::default();
        let task = Task::new("t-race", "c-race", TaskStatus::new(TaskState::Working));
        handler.task_store.create(&task).await.unwrap();

        let handlers = vec![Arc::clone(&handler), Arc::clone(&handler)];
        let mut results = Vec::new();
        for handler in handlers {
            let ctx = ctx.clone();
            let req = CancelTaskRequest::new("t-race");
            results.push(tokio::spawn(
                async move { handler.cancel_task(&ctx, req).await },
            ));
        }
        for result in results {
            let task = result.await.unwrap().unwrap();
            assert_eq!(task.status.state, TaskState::Canceled);
        }
    }

    #[tokio::test]
    async fn test_cancel_task_already_completed() {
        let handler = make_handler();
        let ctx = CallContext::default();
        let task = Task::new("t3", "c3", TaskStatus::new(TaskState::Completed));
        handler.task_store.create(&task).await.unwrap();
        let req = CancelTaskRequest::new("t3");
        let result = handler.cancel_task(&ctx, req).await;
        match result {
            Ok(_) => panic!("expected cancel of COMPLETED to fail"),
            Err(error) => assert_eq!(error.code, error_code::TASK_NOT_CANCELABLE),
        }
    }

    #[tokio::test]
    async fn test_cancel_task_already_canceled_is_idempotent() {
        let handler = make_handler();
        let ctx = CallContext::default();
        let task = Task::new(
            "t-canceled",
            "c-canceled",
            TaskStatus::new(TaskState::Canceled),
        );
        handler.task_store.create(&task).await.unwrap();
        let req = CancelTaskRequest::new("t-canceled");
        let result = handler.cancel_task(&ctx, req).await.unwrap();
        assert_eq!(result.status.state, TaskState::Canceled);
    }

    #[tokio::test]
    async fn test_cancel_task_failed_and_rejected_are_not_cancelable() {
        let handler = make_handler();
        let ctx = CallContext::default();
        for (id, state) in [
            ("t-failed", TaskState::Failed),
            ("t-rejected", TaskState::Rejected),
        ] {
            handler
                .task_store
                .create(&Task::new(id, format!("c-{id}"), TaskStatus::new(state)))
                .await
                .unwrap();
            let result = handler.cancel_task(&ctx, CancelTaskRequest::new(id)).await;
            match result {
                Ok(_) => panic!("expected cancel of {id} to fail"),
                Err(error) => assert_eq!(error.code, error_code::TASK_NOT_CANCELABLE),
            }
        }
    }

    fn task_with_history(id: &str, context_id: &str, n: usize) -> Task {
        Task::new(id, context_id, TaskStatus::new(TaskState::Completed)).with_history(
            (0..n)
                .map(|i| Message::new(Role::User, vec![Part::text(format!("m{i}"))]))
                .collect(),
        )
    }

    #[tokio::test]
    async fn test_get_task_applies_history_length() {
        let handler = make_handler();
        let ctx = CallContext::default();
        handler
            .task_store
            .create(&task_with_history("hist", "c", 3))
            .await
            .unwrap();

        let full = handler
            .get_task(&ctx, GetTaskRequest::new("hist"))
            .await
            .unwrap();
        assert_eq!(full.history.as_ref().unwrap().len(), 3);

        let last = handler
            .get_task(&ctx, GetTaskRequest::new("hist").with_history_length(1))
            .await
            .unwrap();
        assert_eq!(last.history.as_ref().unwrap().len(), 1);

        for hl in [0, -1] {
            let empty = handler
                .get_task(&ctx, GetTaskRequest::new("hist").with_history_length(hl))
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
        let ctx = CallContext::default();

        assert!(
            handler
                .send_message(&ctx, SendMessageRequest::new(make_message()),)
                .await
                .is_err()
        );
        assert!(
            handler
                .get_task(&ctx, GetTaskRequest::new("t"),)
                .await
                .is_err()
        );
        assert!(
            handler
                .list_tasks(&ctx, ListTasksRequest::default(),)
                .await
                .is_err()
        );
        assert!(
            handler
                .cancel_task(&ctx, CancelTaskRequest::new("t"),)
                .await
                .is_err()
        );
        assert!(
            handler
                .subscribe_to_task(&ctx, SubscribeToTaskRequest::new("t"),)
                .await
                .is_err()
        );
        assert!(
            handler
                .create_push_config(
                    &ctx,
                    TaskPushNotificationConfig::new("t", "https://example.com/push"),
                )
                .await
                .is_err()
        );
        assert!(
            handler
                .get_push_config(&ctx, GetTaskPushNotificationConfigRequest::new("t", "cfg"),)
                .await
                .is_err()
        );
        assert!(
            handler
                .list_push_configs(&ctx, ListTaskPushNotificationConfigsRequest::new("t"),)
                .await
                .is_err()
        );
        assert!(
            handler
                .delete_push_config(
                    &ctx,
                    DeleteTaskPushNotificationConfigRequest::new("t", "cfg"),
                )
                .await
                .is_err()
        );
        assert!(
            handler
                .get_extended_agent_card(&ctx, GetExtendedAgentCardRequest::default())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_subscribe_to_an_unknown_task_is_not_found() {
        let handler = make_handler();
        let ctx = CallContext::default();
        let req = SubscribeToTaskRequest::new("t1");
        let result = handler.subscribe_to_task(&ctx, req).await;
        match result {
            Ok(_) => panic!("expected subscribe_to_task to fail"),
            Err(error) => assert_eq!(error.code, error_code::TASK_NOT_FOUND),
        }
        assert!(handler.execution_manager.channels.is_empty());
    }

    #[tokio::test]
    async fn test_subscribe_to_terminal_task_is_unsupported_not_not_found() {
        let handler = make_handler();
        handler
            .task_store
            .create(&Task::new(
                "t-done",
                "c-done",
                TaskStatus::new(TaskState::Completed),
            ))
            .await
            .unwrap();
        let result = handler
            .subscribe_to_task(
                &CallContext::default(),
                SubscribeToTaskRequest::new("t-done"),
            )
            .await;
        match result {
            Ok(_) => panic!("expected subscribe_to_task to fail"),
            Err(error) => assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION),
        }
        assert!(handler.execution_manager.channels.is_empty());
    }

    #[tokio::test]
    async fn test_subscribe_to_a_task_awaiting_input_opens_with_the_stored_task() {
        let handler = make_input_required_handler();
        let ctx = CallContext::default();
        let task = task_awaiting_input(&handler).await;
        let stored = handler
            .get_task(&ctx, GetTaskRequest::new(task.id.clone()))
            .await
            .unwrap();
        assert_eq!(stored.status.state, TaskState::InputRequired);

        let mut subscription = handler
            .subscribe_to_task(&ctx, SubscribeToTaskRequest::new(task.id.clone()))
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
        let ctx = CallContext::default();
        let task = task_awaiting_input(&handler).await;
        let subscription = handler
            .subscribe_to_task(&ctx, SubscribeToTaskRequest::new(task.id.clone()))
            .await
            .unwrap();

        let canceled = handler
            .cancel_task(&ctx, CancelTaskRequest::new(task.id.clone()))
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
        assert!(handler.execution_manager.channels.is_empty());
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
            let ctx = CallContext::default();
            let task = task_awaiting_input(&handler).await;
            let subscription = handler
                .subscribe_to_task(&ctx, SubscribeToTaskRequest::new(task.id.clone()))
                .await
                .unwrap();

            let error = handler
                .cancel_task(&ctx, CancelTaskRequest::new(task.id.clone()))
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
            assert!(handler.execution_manager.channels.is_empty());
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
            let artifact = StreamResponse::ArtifactUpdate(
                TaskArtifactUpdateEvent::new(
                    ctx.task_id.clone(),
                    ctx.context_id.clone(),
                    Artifact::new("cancel-note", vec![Part::text("canceling")]),
                )
                .with_last_chunk(true),
            );
            let canceled = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
                ctx.task_id,
                ctx.context_id,
                TaskStatus::new(TaskState::Canceled),
            ));
            Box::pin(stream::iter([Ok(artifact), Ok(canceled)]))
        }
    }

    #[tokio::test]
    async fn test_cancel_between_turns_gives_waiting_subscriptions_all_its_events() {
        let handler =
            DefaultRequestHandler::new(ArtifactThenCancelExecutor, InMemoryTaskStore::new());
        let ctx = CallContext::default();
        let task = task_awaiting_input(&handler).await;
        let mut subscriptions = Vec::new();
        for _ in 0..2 {
            subscriptions.push(
                handler
                    .subscribe_to_task(&ctx, SubscribeToTaskRequest::new(task.id.clone()))
                    .await
                    .unwrap(),
            );
        }

        let canceled = handler
            .cancel_task(&ctx, CancelTaskRequest::new(task.id.clone()))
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
        assert!(handler.execution_manager.channels.is_empty());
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
        async fn create(&self, task: &Task) -> Result<TaskVersion, A2AError> {
            self.inner.create(task).await
        }

        async fn update(
            &self,
            task: &Task,
            expected: TaskVersion,
        ) -> Result<TaskVersion, A2AError> {
            self.inner.update(task, expected).await
        }

        async fn get(&self, task_id: &str) -> Result<Option<StoredTask>, A2AError> {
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

        async fn list(
            &self,
            req: &ListTasksRequest,
            order: compat::TaskOrder,
        ) -> Result<ListTasksResponse, A2AError> {
            self.inner.list(req, order).await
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
        store.create(&task_with_history("a", "c", 0)).await.unwrap();
        store.create(&task_with_history("b", "c", 0)).await.unwrap();
        let all = ListTasksRequest::default();
        let listed = store.list(&all, compat::TaskOrder::CreatedAtDesc).await;
        let listed = listed.unwrap();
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
                        .subscribe_to_task(&CallContext::default(), SubscribeToTaskRequest::new(id))
                        .await
                }
            });
            // Its waiter is registered: `subscribe_to_task` is reading the store.
            timeout(Duration::from_secs(5), gate.entered.notified())
                .await
                .expect("subscribe_to_task did not read the store");

            let canceled = handler
                .cancel_task(
                    &CallContext::default(),
                    CancelTaskRequest::new(task.id.clone()),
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
            assert!(handler.execution_manager.channels.is_empty());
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
                Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
                    ctx.task_id,
                    ctx.context_id,
                    TaskStatus::new(TaskState::Canceled),
                )))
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
                &CallContext::default(),
                SubscribeToTaskRequest::new(task.id.clone()),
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
                    .send_message(&CallContext::default(), SendMessageRequest::new(message))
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
                    .cancel_task(&CallContext::default(), CancelTaskRequest::new(id))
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
                &CallContext::default(),
                GetTaskRequest::new(task.id.clone()),
            )
            .await
            .unwrap();
        assert_eq!(stored.status.state, TaskState::Canceled);
        assert!(handler.execution_manager.channels.is_empty());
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
        StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
            ctx.task_id.clone(),
            ctx.context_id.clone(),
            TaskStatus::new(state),
        ))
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
            let artifact = StreamResponse::ArtifactUpdate(
                TaskArtifactUpdateEvent::new(
                    ctx.task_id.clone(),
                    ctx.context_id.clone(),
                    Artifact::new("cancel-note", vec![Part::text("canceling")]),
                )
                .with_last_chunk(true),
            );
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
            Ok(vec![{
                let mut config = push_config(task_id);
                config.url = "http://127.0.0.1:9/callback".into();
                config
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
        let two = {
            let mut config = push_config("t1");
            config.id = Some("cfg-2".into());
            config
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
        let loopback = vec![{
            let mut config = push_config("t1");
            config.url = "http://127.0.0.1:9/callback".into();
            config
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
                &CallContext::default(),
                SubscribeToTaskRequest::new(task_id),
            )
            .await
            .unwrap()
    }

    fn cancel_request(task_id: &str) -> CancelTaskRequest {
        CancelTaskRequest::new(task_id)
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
            .cancel_task(&CallContext::default(), cancel_request(&task.id))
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
        assert!(handler.execution_manager.channels.is_empty());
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
            .cancel_task(&CallContext::default(), cancel_request(&task.id))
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
        assert!(handler.execution_manager.channels.is_empty());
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
        // The artifact's push goes nowhere; CANCELED's push is refused, which
        // the cancel does not see.
        armed.store(true, Ordering::SeqCst);
        let canceled = handler
            .cancel_task(&CallContext::default(), cancel_request(&task.id))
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
        assert!(handler.execution_manager.channels.is_empty());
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
                let ctx = CallContext::default();
                let cancel = handler.cancel_task(&ctx, cancel_request(&id));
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
        assert!(handler.execution_manager.channels.is_empty());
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
                let ctx = CallContext::default();
                let cancel = handler.cancel_task(&ctx, cancel_request(&id));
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
        assert!(handler.execution_manager.channels.is_empty());
    }

    #[tokio::test]
    async fn test_subscriptions_to_a_task_awaiting_input_follow_its_next_turn() {
        let handler = make_input_required_handler();
        let ctx = CallContext::default();
        let task = task_awaiting_input(&handler).await;
        let subscribe = || SubscribeToTaskRequest::new(task.id.clone());
        let first = handler.subscribe_to_task(&ctx, subscribe()).await.unwrap();
        let second = handler.subscribe_to_task(&ctx, subscribe()).await.unwrap();

        // The whole next turn runs before either stream is polled: what it
        // publishes must still reach both.
        let mut follow_up = make_message();
        follow_up.task_id = Some(task.id.clone());
        let response = handler
            .send_message(&ctx, SendMessageRequest::new(follow_up))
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
        let result = handler.subscribe_to_task(&ctx, subscribe()).await;
        assert!(matches!(result, Err(error) if error.code == error_code::UNSUPPORTED_OPERATION));
    }

    #[tokio::test]
    async fn test_a_dropped_subscription_to_a_task_awaiting_input_unregisters() {
        let handler = make_input_required_handler();
        let ctx = CallContext::default();
        let task = task_awaiting_input(&handler).await;
        let subscription = handler
            .subscribe_to_task(&ctx, SubscribeToTaskRequest::new(task.id.clone()))
            .await
            .unwrap();
        assert_eq!(handler.execution_manager.channels.len(), 1);
        drop(subscription);
        assert!(handler.execution_manager.channels.is_empty());
    }

    /// A turn that asks for input, and a next one that takes its time.
    struct SlowSecondTurn;

    impl crate::AgentExecutor for SlowSecondTurn {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let waiting = ctx.stored_task.as_ref().map(|task| &task.status.state)
                == Some(&TaskState::InputRequired);
            Box::pin(stream::once(async move {
                let state = if waiting {
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                    TaskState::Completed
                } else {
                    TaskState::InputRequired
                };
                Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
                    ctx.task_id,
                    ctx.context_id,
                    TaskStatus::new(state),
                )))
            }))
        }

        fn cancel(
            &self,
            _ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            Box::pin(stream::empty())
        }
    }

    /// Input to a task that awaits it is answered once the server has applied
    /// it, not once the agent has produced its first event of the next turn.
    #[tokio::test(start_paused = true)]
    async fn test_send_message_return_immediately_on_a_task_awaiting_input_does_not_wait_for_the_agent()
     {
        let handler = DefaultRequestHandler::new(SlowSecondTurn, InMemoryTaskStore::new());
        let task = task_awaiting_input(&handler).await;
        let mut message = make_message();
        message.message_id = "follow-up".into();
        message.task_id = Some(task.id.clone());
        message.context_id = Some(task.context_id.clone());
        let request = SendMessageRequest::new(message)
            .with_configuration(SendMessageConfiguration::default().with_return_immediately(true));

        let answered = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            handler.send_message(&context(A2AVersion::V1_1), request),
        )
        .await;

        let response = answered.expect("the call waited for the agent").unwrap();
        let SendMessageResponse::Task(task) = response else {
            panic!("expected Task response");
        };
        let history = task.history.as_deref().unwrap_or_default();
        assert!(history.iter().any(|m| m.message_id == "follow-up"));
    }

    /// A 1.0 caller's answer is what the agent's first event makes of the task.
    #[tokio::test(start_paused = true)]
    async fn test_send_message_return_immediately_at_1_0_waits_for_the_agent() {
        let handler = DefaultRequestHandler::new(SlowSecondTurn, InMemoryTaskStore::new());
        let task = task_awaiting_input(&handler).await;
        let mut message = make_message();
        message.task_id = Some(task.id.clone());
        message.context_id = Some(task.context_id.clone());
        let request = SendMessageRequest::new(message)
            .with_configuration(SendMessageConfiguration::default().with_return_immediately(true));

        let answered = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            handler.send_message(&CallContext::default(), request),
        )
        .await;

        assert!(answered.is_err());
    }

    #[tokio::test]
    async fn test_send_message_return_immediately_allows_resubscribe() {
        use futures::StreamExt;

        let (handler, release) = make_resumable_handler();
        let ctx = CallContext::default();
        let mut message = make_message();
        message.task_id = Some("t-resume".into());
        message.context_id = Some("c-resume".into());
        seed_task(&handler, "t-resume", "c-resume").await;

        let response = handler
            .send_message(
                &ctx,
                SendMessageRequest::new(message).with_configuration(
                    SendMessageConfiguration::default().with_return_immediately(true),
                ),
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
            .subscribe_to_task(&ctx, SubscribeToTaskRequest::new("t-resume"))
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
            .subscribe_to_task(&ctx, SubscribeToTaskRequest::new("t-resume"))
            .await;
        match result {
            Ok(_) => panic!("expected subscribe_to_task to fail after completion"),
            Err(error) => assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION),
        }
    }

    #[tokio::test]
    async fn test_push_config_not_supported_without_store() {
        let handler = make_handler();
        let ctx = CallContext::default();
        let result = handler
            .create_push_config(
                &ctx,
                TaskPushNotificationConfig::new("t1", "http://example.com"),
            )
            .await;
        assert!(result.is_err());
    }

    // Without a worker there is nothing to drain or reset; a config with no
    // id has no lane to reset.
    #[tokio::test]
    async fn test_push_drain_and_reset_are_no_ops_without_a_lane() {
        install_crypto_provider();
        let handler = make_handler();
        assert!(handler.drain_push_notifications(Duration::ZERO).await);
        handler.reset_push_failures("t1", Some("cfg-1"));
        let handler = make_handler_with_push_configs();
        handler.reset_push_failures("t1", None);
        assert!(handler.drain_push_notifications(Duration::ZERO).await);
    }

    #[tokio::test]
    async fn test_list_push_configs_empty_page_token_is_the_first_page() {
        install_crypto_provider();
        let handler = make_handler_with_push_configs();
        let ctx = CallContext::default();
        for id in ["cfg-1", "cfg-2"] {
            handler
                .create_push_config(
                    &ctx,
                    TaskPushNotificationConfig::new("t1", "https://example.com/callback")
                        .with_id(id),
                )
                .await
                .unwrap();
        }
        let list = |page_token: Option<&str>| {
            let request = ListTaskPushNotificationConfigsRequest::new("t1").with_page_size(1);
            let request = match page_token {
                Some(token) => request.with_page_token(token),
                None => request,
            };
            handler.list_push_configs(&ctx, request)
        };

        let first = list(None).await.unwrap();
        let empty = list(Some("")).await.unwrap();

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
        let ctx = CallContext::default();
        handler
            .create_push_config(
                &ctx,
                TaskPushNotificationConfig::new("t1", "https://example.com/callback")
                    .with_id("cfg-1"),
            )
            .await
            .unwrap();

        let result = handler
            .list_push_configs(
                &ctx,
                ListTaskPushNotificationConfigsRequest::new("t1").with_page_token("not-a-number"),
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
                &CallContext::default(),
                ListTasksRequest::default().with_page_size(1_000_000),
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
        let task = Task::new("t-delegated", "c1", TaskStatus::new(TaskState::Submitted));
        tasks.create(&task).await.unwrap();
        assert_eq!(
            tasks
                .get("t-delegated")
                .await
                .unwrap()
                .map(|t| t.task.status.state),
            Some(TaskState::Submitted)
        );
        let mut done = task.clone();
        done.status.state = TaskState::Completed;
        tasks.update(&done, TaskVersion::new(1)).await.unwrap();
        assert_eq!(
            tasks
                .get("t-delegated")
                .await
                .unwrap()
                .map(|t| t.task.status.state),
            Some(TaskState::Completed)
        );

        // begin_cancel has no default (#250), so this must reach
        // InMemoryTaskStore's atomic implementation -- and refuse a task that
        // is already terminal, as the trait documents.
        let mut cancelable = task.clone();
        cancelable.id = "t-cancelable".into();
        cancelable.status.state = TaskState::Working;
        tasks.create(&cancelable).await.unwrap();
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
            .save(
                TaskPushNotificationConfig::new("t1", "https://example.com/callback")
                    .with_id("cfg-1"),
            )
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
                &CallContext::default(),
                ListTasksRequest::default().with_page_size(1_000_000),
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
            .list_tasks(&CallContext::default(), ListTasksRequest::default())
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
                &CallContext::default(),
                ListTasksRequest::default().with_page_size(7),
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
                &CallContext::default(),
                ListTaskPushNotificationConfigsRequest::new("t1").with_page_size(1_000_000),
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
        let ctx = CallContext::default();
        // Keep the count below InMemoryPushConfigStore's per-task cap
        // (MAX_PUSH_CONFIGS_PER_TASK), which rejects the 51st config.
        for i in 0..40 {
            handler
                .create_push_config(
                    &ctx,
                    TaskPushNotificationConfig::new(
                        "t1",
                        format!("https://example.com/callback/{i}"),
                    )
                    .with_id(format!("cfg-{i:03}")),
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
                &ctx,
                ListTaskPushNotificationConfigsRequest::new("t1").with_page_size(1000),
            )
            .await
            .unwrap();
        assert_eq!(resp.configs.len(), 40);
    }

    #[tokio::test]
    async fn test_push_config_crud_with_store() {
        install_crypto_provider();
        let handler = make_handler_with_push_configs();
        let ctx = CallContext::default();

        let created = handler
            .create_push_config(
                &ctx,
                TaskPushNotificationConfig::new("t1", "https://example.com/first")
                    .with_id("cfg-1")
                    .with_tenant("tenant-a"),
            )
            .await
            .unwrap();
        assert_eq!(created.id.as_deref(), Some("cfg-1"));

        handler
            .create_push_config(
                &ctx,
                TaskPushNotificationConfig::new("t1", "https://example.com/second")
                    .with_id("cfg-2")
                    .with_tenant("tenant-a"),
            )
            .await
            .unwrap();

        let fetched = handler
            .get_push_config(
                &ctx,
                GetTaskPushNotificationConfigRequest::new("t1", "cfg-1").with_tenant("tenant-a"),
            )
            .await
            .unwrap();
        assert_eq!(fetched.url, "https://example.com/first");

        let first_page = handler
            .list_push_configs(
                &ctx,
                ListTaskPushNotificationConfigsRequest::new("t1")
                    .with_page_size(1)
                    .with_page_token("0")
                    .with_tenant("tenant-a"),
            )
            .await
            .unwrap();
        assert_eq!(first_page.configs.len(), 1);
        assert_eq!(first_page.configs[0].id.as_deref(), Some("cfg-1"));
        assert_eq!(first_page.next_page_token.as_deref(), Some("1"));

        let default_page = handler
            .list_push_configs(
                &ctx,
                ListTaskPushNotificationConfigsRequest::new("t1")
                    .with_page_size(0)
                    .with_tenant("tenant-a"),
            )
            .await
            .unwrap();
        assert_eq!(default_page.configs.len(), 2);
        assert!(default_page.next_page_token.is_none());

        handler
            .delete_push_config(
                &ctx,
                DeleteTaskPushNotificationConfigRequest::new("t1", "cfg-1").with_tenant("tenant-a"),
            )
            .await
            .unwrap();

        let remaining = handler
            .list_push_configs(
                &ctx,
                ListTaskPushNotificationConfigsRequest::new("t1").with_tenant("tenant-a"),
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
        let ctx = CallContext::default();
        let mut message = make_message();
        message.task_id = Some("t-push-request".into());
        message.context_id = Some("c-push-request".into());
        seed_task(&handler, "t-push-request", "c-push-request").await;

        let response = handler
            .send_message(
                &ctx,
                SendMessageRequest::new(message).with_configuration(
                    SendMessageConfiguration::default().with_task_push_notification_config(
                        TaskPushNotificationConfig::new(String::new(), url.clone())
                            .with_id("cfg-request")
                            .with_token("notify-token")
                            .with_authentication(
                                AuthenticationInfo::new("bearer").with_credentials("secret-token"),
                            ),
                    ),
                ),
            )
            .await
            .unwrap();

        match response {
            SendMessageResponse::Task(task) => assert_eq!(task.status.state, TaskState::Completed),
            _ => panic!("expected Task response"),
        }

        let saved = handler
            .get_push_config(
                &ctx,
                GetTaskPushNotificationConfigRequest::new("t-push-request", "cfg-request"),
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
        let ctx = CallContext::default();

        handler
            .create_push_config(
                &ctx,
                TaskPushNotificationConfig::new("t-push-stored", url.clone())
                    .with_id("cfg-stored")
                    .with_token("stored-token"),
            )
            .await
            .unwrap();

        let mut message = make_message();
        message.task_id = Some("t-push-stored".into());
        message.context_id = Some("c-push-stored".into());
        seed_task(&handler, "t-push-stored", "c-push-stored").await;
        let response = handler
            .send_message(&ctx, SendMessageRequest::new(message))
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
        make_handler().with_capabilities(
            AgentCapabilities::default().with_extensions(
                extensions
                    .into_iter()
                    .map(|(uri, required)| {
                        let mut extension = AgentExtension::new(uri);
                        extension.required = required;
                        extension
                    })
                    .collect(),
            ),
        )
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
        let mut ctx = CallContext::default();
        ctx.service_params
            .insert("a2a-extensions".into(), vec!["urn:ext:optional".into()]);

        let error = handler
            .send_message(&ctx, send_request())
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::EXTENSION_SUPPORT_REQUIRED);
        assert!(
            error.message.contains("urn:ext:required"),
            "{}",
            error.message
        );

        let error = handler
            .get_task(&ctx, GetTaskRequest::new("t1"))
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
            let mut ctx = CallContext::default();
            ctx.service_params
                .insert("a2a-extensions".into(), activated);
            handler.send_message(&ctx, send_request()).await.unwrap();
        }

        // Nothing required: no activation needed.
        let handler = handler_with_extensions(vec![("urn:ext:optional", None)]);
        handler
            .send_message(&CallContext::default(), send_request())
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
        request.configuration = Some(
            SendMessageConfiguration::default().with_task_push_notification_config({
                let mut config = push_config("");
                config.url = url.clone();
                config
            }),
        );
        handler
            .send_message(&CallContext::default(), request)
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
        let ctx = CallContext::default();
        seed_task(&handler, "t-push-race", "c-push-race").await;
        // A delivery failure must not prevent the owner from inspecting and
        // removing the task's push configurations.
        for id in ["cfg-1", "cfg-2"] {
            handler
                .create_push_config(&ctx, {
                    let mut config = push_config("t-push-race");
                    config.id = Some(id.into());
                    config
                })
                .await
                .unwrap();
        }
        let mut request = send_request();
        request.message.as_mut().unwrap().task_id = Some("t-push-race".into());
        let _stream = handler.send_streaming_message(&ctx, request).await.unwrap();
        timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        let active = handler.execution_manager.get("t-push-race").await.unwrap();
        let mut subscriber = active.subscribe();

        // The push store fails the cancel's listing; the cancel stands.
        assert!(
            handler
                .cancel_task(&ctx, CancelTaskRequest::new("t-push-race"))
                .await
                .is_ok()
        );
        assert!(matches!(
            subscriber.recv().await.unwrap().result(),
            Ok(StreamResponse::StatusUpdate(ref update)) if update.status.state == TaskState::Canceled
        ));
        let get_config = |id: &str| GetTaskPushNotificationConfigRequest::new("t-push-race", id);
        assert_eq!(
            handler
                .get_push_config(&ctx, get_config("cfg-1"))
                .await
                .unwrap()
                .id
                .as_deref(),
            Some("cfg-1")
        );
        handler
            .delete_push_config(
                &ctx,
                DeleteTaskPushNotificationConfigRequest::new("t-push-race", "cfg-1"),
            )
            .await
            .unwrap();
        assert!(
            handler
                .get_push_config(&ctx, get_config("cfg-1"))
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
                .get_push_config(&ctx, get_config("cfg-2"))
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
        let ctx = CallContext::default();
        seed_task(&handler, "t-cancel-push-error", "c-cancel-push-error").await;
        let task = handler.load_task("t-cancel-push-error").await.unwrap();
        let active = handler
            .execution_manager
            .start(task.id.clone(), Some(task))
            .await
            .unwrap();
        let mut subscriber = active.subscribe();
        handler
            .create_push_config(&ctx, {
                let mut config = push_config("t-cancel-push-error");
                config.url = "http://127.0.0.1:9/callback".into();
                config
            })
            .await
            .unwrap();

        handler
            .cancel_task(&ctx, CancelTaskRequest::new("t-cancel-push-error"))
            .await
            .unwrap();

        let event = timeout(Duration::from_secs(1), subscriber.recv())
            .await
            .expect("the active subscriber must not remain blocked")
            .unwrap();
        assert!(matches!(
            event.result(),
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
        let ctx = CallContext::default();
        let mut stream = handler
            .send_streaming_message(&ctx, send_request())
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
            .create_push_config(&ctx, {
                let mut config = push_config(&task_id);
                config.url = "http://127.0.0.1:9/callback".into();
                config
            })
            .await
            .unwrap();

        assert!(
            handler
                .cancel_task(&ctx, CancelTaskRequest::new(task_id.clone()))
                .await
                .is_ok()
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
        let ctx = CallContext::default();
        let mut stream = handler
            .send_streaming_message(&ctx, send_request())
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
            .cancel_task(&ctx, CancelTaskRequest::new(task_id.clone()))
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

    /// Notifies when dropped, so a test sees the handler let go of a stream.
    struct NotifyOnDrop(Arc<Notify>);

    impl Drop for NotifyOnDrop {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    /// `execute` reports `Working`, then blocks on a call that never returns
    /// until `ctx.cancel` fires, and ends. `cancel` reports `Canceled`.
    #[derive(Default)]
    struct CancelAwareExecutor {
        observed: Arc<Notify>,
        dropped: Arc<Notify>,
        cancel_ctx_fired: Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::AgentExecutor for CancelAwareExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let working = status_event(&ctx, TaskState::Working, None);
            let (cancel, observed) = (ctx.cancel.clone(), self.observed.clone());
            let guard = NotifyOnDrop(self.dropped.clone());
            let blocked = stream::once(async move {
                tokio::select! {
                    _ = cancel.cancelled() => observed.notify_one(),
                    _ = future::pending::<()>() => {}
                }
                None
            })
            .filter_map(future::ready);
            stream::once(async move { Ok(working) })
                .chain(blocked)
                .map(move |item| {
                    let _ = &guard;
                    item
                })
                .boxed()
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            self.cancel_ctx_fired
                .store(ctx.cancel.is_cancelled(), Ordering::SeqCst);
            let canceled = status_event(&ctx, TaskState::Canceled, None);
            stream::once(async move { Ok(canceled) }).boxed()
        }
    }

    async fn next_within(
        stream: &mut BoxStream<'static, Result<StreamResponse, A2AError>>,
    ) -> Option<Result<StreamResponse, A2AError>> {
        timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("the stream stalled")
    }

    // A turn blocked on a call that never returns sees `ctx.cancel` fire and
    // ends. The cancel's response and the stream are as without the token.
    #[tokio::test]
    async fn test_cancel_signals_a_blocked_turn_which_then_ends() {
        let executor = CancelAwareExecutor::default();
        let (observed, dropped) = (executor.observed.clone(), executor.dropped.clone());
        let cancel_ctx_fired = executor.cancel_ctx_fired.clone();
        let handler = DefaultRequestHandler::new(executor, InMemoryTaskStore::new());
        let mut stream = handler
            .send_streaming_message(&CallContext::default(), send_request())
            .await
            .unwrap();
        assert!(matches!(
            next_within(&mut stream).await,
            Some(Ok(StreamResponse::Task(task))) if task.status.state == TaskState::Submitted
        ));
        let Some(Ok(working)) = next_within(&mut stream).await else {
            panic!("expected the working status");
        };
        assert!(matches!(
            &working,
            StreamResponse::StatusUpdate(update) if update.status.state == TaskState::Working
        ));
        let task_id = task_id_for_event(&working).unwrap().to_owned();

        let canceled = handler
            .cancel_task(&CallContext::default(), cancel_request(&task_id))
            .await
            .unwrap();
        assert_eq!(canceled.status.state, TaskState::Canceled);
        timeout(Duration::from_secs(5), observed.notified())
            .await
            .expect("the turn never saw the cancel");
        timeout(Duration::from_secs(5), dropped.notified())
            .await
            .expect("the turn's stream was never released");
        assert!(!cancel_ctx_fired.load(Ordering::SeqCst));
        assert!(matches!(
            next_within(&mut stream).await,
            Some(Ok(StreamResponse::StatusUpdate(update))) if update.status.state == TaskState::Canceled
        ));
        assert!(next_within(&mut stream).await.is_none());
        assert_eq!(
            handler.load_task(&task_id).await.unwrap().status.state,
            TaskState::Canceled
        );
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
        let active = handler
            .execution_manager
            .start(task.id.clone(), Some(task))
            .await
            .unwrap();
        let mut subscriber = active.subscribe();

        let error = handler
            .cancel_task(
                &CallContext::default(),
                CancelTaskRequest::new("t-apply-error"),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::INVALID_AGENT_RESPONSE);
        let delivered = timeout(Duration::from_secs(5), subscriber.recv())
            .await
            .expect("subscriber did not receive cancellation")
            .unwrap();
        assert!(matches!(
            delivered.result(),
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

    /// Commits CANCELED, then fails every write to the canceled task: the
    /// cancel's own events.
    struct CancelUpdateFailsStore(InMemoryTaskStore);

    #[async_trait]
    impl TaskStore for CancelUpdateFailsStore {
        async fn create(&self, task: &Task) -> Result<TaskVersion, A2AError> {
            self.0.create(task).await
        }

        async fn update(
            &self,
            task: &Task,
            expected: TaskVersion,
        ) -> Result<TaskVersion, A2AError> {
            let stored = self.0.get(&task.id).await?;
            if stored.is_some_and(|stored| stored.task.status.state == TaskState::Canceled) {
                return Err(A2AError::internal("cancel event persistence failed"));
            }
            self.0.update(task, expected).await
        }

        async fn get(&self, id: &str) -> Result<Option<StoredTask>, A2AError> {
            self.0.get(id).await
        }

        async fn list(
            &self,
            req: &ListTasksRequest,
            order: compat::TaskOrder,
        ) -> Result<ListTasksResponse, A2AError> {
            self.0.list(req, order).await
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
        let active = handler
            .execution_manager
            .start(task.id.clone(), Some(task))
            .await
            .unwrap();
        let mut subscriber = active.subscribe();

        let error = handler
            .cancel_task(
                &CallContext::default(),
                CancelTaskRequest::new("t-store-error"),
            )
            .await
            .unwrap_err();
        assert_eq!(error.message, "cancel event persistence failed");
        let delivered = timeout(Duration::from_secs(5), subscriber.recv())
            .await
            .expect("subscriber did not receive cancellation")
            .unwrap();
        assert!(matches!(
            delivered.result(),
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
        let active = handler
            .execution_manager
            .start(task.id.clone(), Some(task))
            .await
            .unwrap();
        let mut subscriber = active.subscribe();
        let call = tokio::spawn({
            let handler = handler.clone();
            async move {
                handler
                    .cancel_task(
                        &CallContext::default(),
                        CancelTaskRequest::new("t-aborted-cancel"),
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
            delivered.result(),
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
        let active = handler
            .execution_manager
            .start(task.id.clone(), Some(task))
            .await
            .unwrap();
        let mut subscriber = active.subscribe();
        let registry_lock = handler.execution_manager.executions.write().await;
        let call = tokio::spawn({
            let handler = handler.clone();
            async move {
                handler
                    .cancel_task(
                        &CallContext::default(),
                        CancelTaskRequest::new("t-blocked-registry"),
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
            delivered.result(),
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
        let active = handler
            .execution_manager
            .start(task.id.clone(), Some(task))
            .await
            .unwrap();
        let mut subscriber = active.subscribe();
        let turn_cancel = active.cancel.clone();
        let committed = handler
            .writer
            .commit(
                handler.task_store.as_ref(),
                "t-drop-thread",
                None,
                Precondition::Cancelable,
                vec![Mutation::Cancel],
            )
            .await
            .unwrap();
        let guard = FinishCancelOnDrop {
            manager: handler.execution_manager.clone(),
            active: Some(active),
            canceled: committed.event().clone(),
            task: committed.stored.task,
            armed: true,
            runtime: Some(tokio::runtime::Handle::current()),
        };
        std::thread::spawn(move || drop(guard)).join().unwrap();

        let delivered = timeout(Duration::from_secs(5), subscriber.recv())
            .await
            .expect("subscriber did not receive cancellation")
            .unwrap();
        assert!(matches!(
            delivered.result(),
            Ok(StreamResponse::StatusUpdate(ref update)) if update.status.state == TaskState::Canceled
        ));
        assert!(turn_cancel.is_cancelled());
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
            let ctx = CallContext::default();
            seed_task(&handler, "t-cancel-push", "c-cancel-push").await;
            handler
                .create_push_config(&ctx, {
                    let mut config = push_config("t-cancel-push");
                    config.url = url.clone();
                    config
                })
                .await
                .unwrap();

            let task = handler
                .cancel_task(&ctx, CancelTaskRequest::new("t-cancel-push"))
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
        let ctx = CallContext::default();
        seed_task(&handler, "t-cancel-error", "c-cancel-error").await;
        handler
            .create_push_config(&ctx, {
                let mut config = push_config("t-cancel-error");
                config.url = url.clone();
                config
            })
            .await
            .unwrap();

        handler
            .cancel_task(&ctx, CancelTaskRequest::new("t-cancel-error"))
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
        let ctx = CallContext::default();
        let result = handler
            .get_extended_agent_card(&ctx, GetExtendedAgentCardRequest::default())
            .await;
        assert!(result.is_err());
    }

    #[test]
    fn test_with_capabilities() {
        let handler =
            make_handler().with_capabilities(AgentCapabilities::default().with_streaming(true));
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
        let mut capabilities = AgentCapabilities::default();
        capabilities.streaming = streaming;
        capabilities.push_notifications = push;
        capabilities
    }

    fn send_request() -> SendMessageRequest {
        SendMessageRequest::new(Message::new(Role::User, vec![Part::text("hi")]))
    }

    fn push_config(task_id: &str) -> TaskPushNotificationConfig {
        TaskPushNotificationConfig::new(task_id, "https://example.com/callback").with_id("cfg-1")
    }

    #[tokio::test]
    async fn test_streaming_refused_when_the_card_declares_it_absent() {
        let handler = make_handler().with_capabilities(caps(Some(false), None));
        let ctx = CallContext::default();

        // The Ok arm is a BoxStream, which is not Debug, so match rather
        // than unwrap_err().
        match handler.send_streaming_message(&ctx, send_request()).await {
            Err(error) => assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION),
            Ok(_) => panic!("streaming must be refused when the card declares it absent"),
        }

        match handler
            .subscribe_to_task(&ctx, SubscribeToTaskRequest::new("t1"))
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
        let ctx = CallContext::default();

        let error = handler
            .create_push_config(&ctx, push_config("t1"))
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::PUSH_NOTIFICATION_NOT_SUPPORTED);

        let error = handler
            .list_push_configs(&ctx, ListTaskPushNotificationConfigsRequest::new("t1"))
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
        let ctx = CallContext::default();

        assert!(
            handler
                .send_streaming_message(&ctx, send_request())
                .await
                .is_ok(),
            "an undeclared capability must not be treated as refused"
        );
        assert!(
            handler
                .create_push_config(&ctx, push_config("t1"))
                .await
                .is_ok()
        );
    }

    /// Supplying a store defaults the capability to `true` but must not
    /// override an explicit `false`, so the outcome does not depend on which
    /// builder method was called last.
    #[tokio::test]
    async fn test_builder_order_does_not_change_the_declared_capability() {
        let ctx = CallContext::default();

        for handler in [
            make_handler()
                .with_capabilities(caps(None, Some(false)))
                .with_push_config_store(InMemoryPushConfigStore::new()),
            make_handler()
                .with_push_config_store(InMemoryPushConfigStore::new())
                .with_capabilities(caps(None, Some(false))),
        ] {
            let error = handler
                .create_push_config(&ctx, push_config("t1"))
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
        let ctx = CallContext::default();

        let handler = make_handler().with_push_notifications(
            InMemoryPushConfigStore::new(),
            crate::HttpPushSender::new(None),
        );
        assert_eq!(handler.capabilities.push_notifications, Some(true));
        assert!(
            handler
                .create_push_config(&ctx, push_config("t1"))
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
            .create_push_config(&ctx, push_config("t1"))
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
            .create_push_config(&CallContext::default(), push_config("t1"))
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
        let ctx = CallContext::default();
        let context_id = "ctx-shared";

        for (task_id, artifact_id) in [("t-first", "a-1"), ("t-second", "a-2")] {
            handler
                .task_store
                .create(&Task::new(
                    task_id,
                    context_id,
                    TaskStatus::new(TaskState::Working),
                ))
                .await
                .unwrap();

            let added = TaskArtifactUpdateEvent::new(
                task_id,
                context_id,
                Artifact::new(artifact_id, vec![Part::text("payload")]),
            );
            handler
                .writer
                .commit(
                    handler.task_store.as_ref(),
                    task_id,
                    None,
                    Precondition::Open,
                    vec![Mutation::Artifact(added)],
                )
                .await
                .unwrap();
        }

        for (task_id, expected) in [("t-first", "a-1"), ("t-second", "a-2")] {
            let task = handler
                .get_task(&ctx, GetTaskRequest::new(task_id))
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
        AgentCard::new(name, "extended", "1.0")
    }

    fn extended_request() -> GetExtendedAgentCardRequest {
        GetExtendedAgentCardRequest::default()
    }

    #[tokio::test]
    async fn test_extended_agent_card_is_served_when_configured() {
        let handler = make_handler().with_extended_agent_card(extended_card("secret skills"));
        let card = handler
            .get_extended_agent_card(&CallContext::default(), extended_request())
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
        let handler = make_handler()
            .with_capabilities(AgentCapabilities::default().with_extended_agent_card(true));
        let error = handler
            .get_extended_agent_card(&CallContext::default(), extended_request())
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
            .get_extended_agent_card(&CallContext::default(), extended_request())
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);

        // The same when other capabilities are declared but this one is not.
        let error = make_handler()
            .with_capabilities(
                AgentCapabilities::default()
                    .with_streaming(true)
                    .with_push_notifications(false),
            )
            .get_extended_agent_card(&CallContext::default(), extended_request())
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
            .get_extended_agent_card(&CallContext::default(), extended_request())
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
            .with_capabilities(AgentCapabilities::default().with_extended_agent_card(false));
        let error = handler
            .get_extended_agent_card(&CallContext::default(), extended_request())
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
            .get_extended_agent_card(&CallContext::default(), extended_request())
            .await
            .unwrap();
        assert_eq!(card.name, "limited");

        let mut ctx = CallContext::default();
        ctx.service_params
            .insert("x-privileged".into(), vec!["yes".into()]);
        let card = handler
            .get_extended_agent_card(&ctx, extended_request())
            .await
            .unwrap();
        assert_eq!(card.name, "full");
    }

    fn with_push_config(config: TaskPushNotificationConfig) -> SendMessageRequest {
        let mut request = send_request();
        request.configuration =
            Some(SendMessageConfiguration::default().with_task_push_notification_config(config));
        request
    }

    // The request's push config is saved before the new task, so the first
    // event's push reaches it. If the task then fails to save, the config
    // goes too.
    #[tokio::test]
    async fn a_new_task_that_fails_to_save_leaves_no_push_config() {
        let task_store = InMemoryTaskStore::new();
        // Saving a task id that is already taken fails.
        let task = task_with_history("t-taken", "c-taken", 0);
        task_store.create(&task).await.unwrap();
        let push_config_store = Arc::new(InMemoryPushConfigStore::new());
        let runtime = ExecutionRuntime {
            executor: Arc::new(EchoExecutor),
            task_store: Arc::new(task_store),
            writer: Arc::new(TaskWriter::new(crate::writer::system_clock())),
            push_config_store: Some(push_config_store.clone()),
            push_worker: None,
            execution_manager: Arc::new(ExecutionManager::default()),
            input_required_grace: DEFAULT_INPUT_REQUIRED_GRACE,
        };
        let pending = PendingTask {
            task,
            artifact_updates: Vec::new(),
            push_config: Some(push_config("t-taken")),
        };
        let event = status_event(
            &ExecutorContext::new("t-taken", "c-taken"),
            TaskState::Working,
            None,
        );
        let first = Mutation::from_event(&event).unwrap();
        let error = create_task(&runtime, pending, first).await.unwrap_err();
        assert_eq!(error.code, error_code::INTERNAL_ERROR);
        let configs = push_config_store.list("t-taken").await.unwrap();
        assert!(configs.is_empty(), "{configs:?}");
    }

    // A config that names its own tenant keeps it; the request's tenant only
    // fills a missing one.
    #[test]
    fn a_request_push_config_keeps_its_own_tenant() {
        let handler = DefaultRequestHandler::new(EchoExecutor, InMemoryTaskStore::new())
            .with_push_config_store(InMemoryPushConfigStore::new());
        let mut config = push_config("");
        config.tenant = Some("own".into());
        let mut request = with_push_config(config);
        request.tenant = Some("request".into());
        let config = handler
            .request_push_config("t-tenant", &request, A2AVersion::V1_0)
            .unwrap()
            .unwrap();
        assert_eq!(config.task_id, "t-tenant");
        assert_eq!(config.tenant.as_deref(), Some("own"));
    }

    // A Message answer leaves the task as it is.
    #[test]
    fn a_message_event_is_no_mutation() {
        let answer = Message::new(Role::Agent, vec![Part::text("hi")]);
        assert!(Mutation::from_event(&StreamResponse::Message(answer)).is_none());
    }

    #[tokio::test]
    async fn an_update_for_a_task_not_in_the_store_is_task_not_found() {
        let ctx = ExecutorContext::new("t-missing", "c-missing");
        let event = status_event(&ctx, TaskState::Working, None);
        let writer = TaskWriter::new(crate::writer::system_clock());
        let mutation = Mutation::from_event(&event).unwrap();
        let error = writer
            .commit(
                &InMemoryTaskStore::new(),
                "t-missing",
                None,
                Precondition::Open,
                vec![mutation],
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::TASK_NOT_FOUND);
    }

    #[tokio::test]
    async fn a_second_execution_of_a_running_task_is_refused() {
        let manager = ExecutionManager::default();
        let _first = manager.start("t-twice".into(), None).await.unwrap();
        let error = manager
            .start("t-twice".into(), None)
            .await
            .err()
            .expect("a second start fails");
        assert!(error.to_string().contains("already in progress"), "{error}");
    }

    /// A message for the running turn, to hand to `submit`.
    fn live_input() -> Submission {
        let message = Message::new(Role::User, vec![Part::text("hi")]);
        Submission {
            mutations: vec![Mutation::ClientMessage(message.clone())],
            input: Input::new(message),
            precondition: Precondition::Open,
            delivery: Delivery::Live,
            push_config: None,
        }
    }

    async fn submit(active: &ActiveExecution) -> Result<Option<Task>, A2AError> {
        active.submit(live_input(), None).await
    }

    // A request for a turn that ended is not lost: the driver has closed its
    // end after it deregistered the execution, and `submit` says so.
    #[tokio::test]
    async fn an_input_to_an_ended_turn_is_not_taken() {
        let manager = ExecutionManager::default();
        let active = manager.start("t-ended".into(), None).await.unwrap();
        let requests = active.take_intake();
        manager.finish("t-ended", &active).await;
        drop(requests);
        assert!(submit(&active).await.unwrap().is_none());
    }

    // A driver that is gone without finishing, as when its executor panics,
    // leaves the turn in progress.
    #[tokio::test]
    async fn an_input_to_an_abandoned_turn_is_refused_as_in_progress() {
        let manager = ExecutionManager::default();
        let active = manager.start("t-gone".into(), None).await.unwrap();
        drop(AbandonOnDrop(Arc::clone(&active)));
        drop(active.take_intake());
        let error = submit(&active).await.unwrap_err();
        assert!(error.message.contains("already in progress"), "{error:?}");
    }

    // A request that is waiting as the driver ends is answered `Over`, not left
    // to wait for a driver that is gone.
    #[tokio::test]
    async fn an_input_waiting_as_the_turn_ends_is_answered_over() {
        let manager = ExecutionManager::default();
        let active = manager.start("t-over".into(), None).await.unwrap();
        let mut requests = active.take_intake();
        let waiting = tokio::spawn({
            let active = Arc::clone(&active);
            async move { submit(&active).await }
        });
        // Queued, as the driver ends without reading it.
        while requests.is_empty() {
            tokio::task::yield_now().await;
        }
        turn_over(&mut requests).await;
        assert!(waiting.await.unwrap().unwrap().is_none());
        // Nothing can be queued after it.
        manager.finish("t-over", &active).await;
        assert!(submit(&active).await.unwrap().is_none());
    }

    // A turn that went back to work for input is working for a reply that
    // waited on it; one that is over stays over.
    #[tokio::test]
    async fn a_turn_resumes_work_unless_it_is_over() {
        let manager = ExecutionManager::default();
        let active = manager.start("t-work".into(), None).await.unwrap();
        for asked in [
            Turn::Asked,
            Turn::Published {
                until: Instant::now(),
            },
        ] {
            active.turn.send_replace(asked);
            active.resume_work();
            assert!(*active.turn.borrow() == Turn::Working);
        }
        manager.finish("t-work", &active).await;
        active.resume_work();
        assert!(*active.turn.borrow() == Turn::Over);
    }

    /// A task, an artifact update and a status update with every 1.1 field
    /// set. The server stamps its own over them.
    fn generation_steps(ctx: &ExecutorContext) -> Vec<Step> {
        let now = chrono::Utc::now();
        let mut artifact = Artifact::new("a1", vec![Part::text("draft")]);
        artifact.role = Some(Role::Agent);
        (artifact.start_generation, artifact.end_generation) = (Some(2), Some(2));
        artifact.updated_at = Some(now);
        let mut task = Task::new(
            ctx.task_id.clone(),
            ctx.context_id.clone(),
            TaskStatus::new(TaskState::Working),
        );
        task.generation = Some(1);
        (task.created_at, task.updated_at) = (Some(now), Some(now));
        task.timeline = Some(vec![TimelineEntry::status(TaskStatus::new(
            TaskState::Working,
        ))]);
        let mut update =
            TaskArtifactUpdateEvent::new(ctx.task_id.clone(), ctx.context_id.clone(), artifact);
        update.generation = Some(2);
        let mut done = TaskStatusUpdateEvent::new(
            ctx.task_id.clone(),
            ctx.context_id.clone(),
            TaskStatus::new(TaskState::Completed),
        );
        (done.generation, done.timestamp) = (Some(3), Some(now));
        [
            StreamResponse::Task(task),
            StreamResponse::ArtifactUpdate(update),
            StreamResponse::StatusUpdate(done),
        ]
        .into_iter()
        .map(|event| (None, Ok(event)))
        .collect()
    }

    fn generation_handler() -> DefaultRequestHandler {
        DefaultRequestHandler::new(ScriptedExecutor(generation_steps), InMemoryTaskStore::new())
    }

    fn context(version: A2AVersion) -> CallContext {
        CallContext {
            version,
            ..Default::default()
        }
    }

    /// Whether `task` has none of the 1.1 fields.
    fn is_1_0(task: &Task) -> bool {
        *task == compat::task(task.clone(), A2AVersion::V1_0)
    }

    #[tokio::test]
    async fn test_a_1_0_caller_gets_no_1_1_fields() {
        let handler = generation_handler();
        let v1_0 = context(A2AVersion::V1_0);
        let response = handler.send_message(&v1_0, send_request()).await.unwrap();
        assert!(
            matches!(&response, SendMessageResponse::Task(task) if is_1_0(task)),
            "{response:?}"
        );
        let mut list = ListTasksRequest::default();
        list.include_artifacts = Some(true);
        let page = handler.list_tasks(&v1_0, list.clone()).await.unwrap();
        assert!(page.tasks.iter().all(is_1_0));
        let get = GetTaskRequest::new(page.tasks[0].id.clone());
        assert!(is_1_0(&handler.get_task(&v1_0, get.clone()).await.unwrap()));

        let events: Vec<_> = handler
            .send_streaming_message(&v1_0, send_request())
            .await
            .unwrap()
            .map(Result::unwrap)
            .collect()
            .await;
        assert_eq!(events.len(), 3);
        for event in events {
            assert_eq!(compat::event(event.clone(), A2AVersion::V1_0), Some(event));
        }

        // The store keeps them, and a 1.1 caller sees them.
        let v1_1 = context(A2AVersion::V1_1);
        let task = handler.get_task(&v1_1, get).await.unwrap();
        // The message that created it, then the executor's three events.
        assert_eq!(task.generation, Some(4));
        assert!(task.artifacts.unwrap()[0].role.is_some());
        let page = handler.list_tasks(&v1_1, list).await.unwrap();
        assert!(page.tasks.iter().all(|task| task.created_at.is_some()));
    }

    #[tokio::test]
    async fn test_a_1_1_caller_gets_the_1_1_fields_as_streamed() {
        let events: Vec<_> = generation_handler()
            .send_streaming_message(&context(A2AVersion::V1_1), send_request())
            .await
            .unwrap()
            .map(Result::unwrap)
            .collect()
            .await;
        assert!(
            matches!(&events[..], [
                StreamResponse::Task(task),
                StreamResponse::ArtifactUpdate(update),
                StreamResponse::StatusUpdate(done),
            ] if (task.generation, update.generation, done.generation)
                == (Some(2), Some(3), Some(4))),
            "{events:?}"
        );
    }

    // Two turns through the writer: the message that creates the task, the
    // question, the answer saved on arrival and the end, one generation
    // each. The clock goes back at every reading; the task's time does not.
    #[tokio::test]
    async fn test_each_change_of_a_task_is_one_generation_on_its_timeline() {
        let ticks = Arc::new(std::sync::atomic::AtomicI64::new(1_000));
        let clock = Arc::clone(&ticks);
        let handler = make_input_required_handler().with_clock(Arc::new(move || {
            chrono::DateTime::from_timestamp(clock.fetch_sub(1, Ordering::SeqCst), 0).unwrap()
        }));
        let task = task_awaiting_input(&handler).await;
        handler
            .send_message(&CallContext::default(), follow_up(&task.id))
            .await
            .unwrap();

        let get = GetTaskRequest::new(task.id.clone());
        let task = handler
            .get_task(&context(A2AVersion::V1_1), get.clone())
            .await
            .unwrap();
        assert_eq!(task.status.state, TaskState::Completed);
        assert_eq!(task.generation, Some(4));
        let timeline: Vec<_> = task
            .timeline
            .iter()
            .flatten()
            .map(|entry| match &entry.entry {
                TimelineEntryKind::Message(_) => (None, entry.generation),
                TimelineEntryKind::Status(status) => (Some(status.state.clone()), entry.generation),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            timeline,
            [
                (None, Some(1)),
                (Some(TaskState::InputRequired), Some(2)),
                (None, Some(3)),
                (Some(TaskState::Completed), Some(4)),
            ]
        );
        let created = chrono::DateTime::from_timestamp(1_000, 0);
        assert_eq!((task.created_at, task.updated_at), (created, created));
        assert_eq!(task.history.map(|history| history.len()), Some(2));

        let task = handler
            .get_task(&context(A2AVersion::V1_0), get)
            .await
            .unwrap();
        assert!(is_1_0(&task));
    }

    #[tokio::test]
    async fn test_a_new_push_config_takes_the_creating_request_version() {
        let mut handler = make_handler_with_push_configs();
        let (v1_0, v1_1) = (context(A2AVersion::V1_0), context(A2AVersion::V1_1));
        let get = |id: &str| GetTaskPushNotificationConfigRequest::new("t1", id);

        // A 1.0 caller never sees the field, but its config is a 1.0 one.
        let created = handler.create_push_config(&v1_0, push_config("t1")).await;
        assert_eq!(created.unwrap().protocol_version, None);
        let stored = handler.get_push_config(&v1_1, get("cfg-1")).await.unwrap();
        assert_eq!(stored.protocol_version.as_deref(), Some("1.0"));
        let shown = handler.get_push_config(&v1_0, get("cfg-1")).await.unwrap();
        assert_eq!(shown.protocol_version, None);
        let list = ListTaskPushNotificationConfigsRequest::new("t1");
        let page = handler
            .list_push_configs(&v1_0, list.clone())
            .await
            .unwrap();
        assert!(page.configs.iter().all(|c| c.protocol_version.is_none()));
        let page = handler.list_push_configs(&v1_1, list).await.unwrap();
        assert!(page.configs.iter().all(|c| c.protocol_version.is_some()));

        // A version the handler does not serve is refused.
        for named in ["1.1", "2.0", "x"] {
            let mut config = push_config("t1").with_id("cfg-2");
            config.protocol_version = Some(named.into());
            let error = handler.create_push_config(&v1_1, config).await.unwrap_err();
            assert_eq!(error.code, error_code::VERSION_NOT_SUPPORTED, "{named}");
        }
        handler.versions = vec![A2AVersion::V1_0, A2AVersion::V1_1];
        let mut config = push_config("t1").with_id("cfg-2");
        config.protocol_version = Some("1.1".into());
        let created = handler.create_push_config(&v1_1, config).await.unwrap();
        assert_eq!(created.protocol_version.as_deref(), Some("1.1"));

        // A config sent with the message takes its version too.
        let request = with_push_config(push_config("").with_id("cfg-3"));
        let config = handler
            .request_push_config("t2", &request, A2AVersion::V1_1)
            .unwrap()
            .unwrap();
        assert_eq!(config.protocol_version.as_deref(), Some("1.1"));
    }

    /// Adds an artifact named for it, then asks for input again.
    struct RacingExecutor {
        name: &'static str,
    }

    impl crate::AgentExecutor for RacingExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let artifact = Artifact::new(self.name, vec![Part::text(self.name)]);
            let added = StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent::new(
                ctx.task_id.clone(),
                ctx.context_id.clone(),
                artifact,
            ));
            let asked = status_event(&ctx, TaskState::InputRequired, None);
            stream::iter([Ok(added), Ok(asked)]).boxed()
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            EchoExecutor.cancel(ctx)
        }
    }

    /// One handler's view of a store it shares with another. While armed, its
    /// next read waits at `barrier`, so both handlers read before either
    /// writes.
    struct RacingStore {
        inner: Arc<dyn crate::TaskStore>,
        barrier: Arc<tokio::sync::Barrier>,
        armed: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl TaskStore for RacingStore {
        async fn create(&self, task: &Task) -> Result<TaskVersion, A2AError> {
            self.inner.create(task).await
        }

        async fn update(
            &self,
            task: &Task,
            expected: TaskVersion,
        ) -> Result<TaskVersion, A2AError> {
            self.inner.update(task, expected).await
        }

        async fn get(&self, id: &str) -> Result<Option<StoredTask>, A2AError> {
            let read = self.inner.get(id).await;
            if self.armed.swap(false, Ordering::SeqCst) {
                self.barrier.wait().await;
            }
            read
        }

        async fn list(
            &self,
            req: &ListTasksRequest,
            order: compat::TaskOrder,
        ) -> Result<ListTasksResponse, A2AError> {
            self.inner.list(req, order).await
        }

        async fn begin_cancel(&self, id: &str) -> Result<Task, A2AError> {
            self.inner.begin_cancel(id).await
        }
    }

    // Two processes answer the same question: the message saved first wins,
    // and the other is refused before its turn runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_two_handlers_on_one_store_have_one_winner_per_round() {
        let store: Arc<dyn crate::TaskStore> = Arc::new(InMemoryTaskStore::new());
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let handler = |name| {
            let racing = Arc::new(RacingStore {
                inner: Arc::clone(&store),
                barrier: Arc::clone(&barrier),
                armed: false.into(),
            });
            let mut handler =
                DefaultRequestHandler::new(RacingExecutor { name }, InMemoryTaskStore::new());
            handler.task_store = racing.clone();
            (handler, racing)
        };
        let ((a, a_store), (b, b_store)) = (handler("a"), handler("b"));
        let ctx = CallContext::default();

        for round in 0..crate::task_store::contract::RACE_ROUNDS {
            let id = format!("t-race-{round}");
            let waiting = Task::new(&id, "c1", TaskStatus::new(TaskState::InputRequired));
            store.create(&waiting).await.unwrap();
            a_store.armed.store(true, Ordering::SeqCst);
            b_store.armed.store(true, Ordering::SeqCst);
            let (from_a, from_b) = timeout(
                Duration::from_secs(5),
                futures::future::join(
                    a.send_message(&ctx, follow_up(&id)),
                    b.send_message(&ctx, follow_up(&id)),
                ),
            )
            .await
            .expect("both turns end");

            let (winner, loser) = match (from_a, from_b) {
                (Ok(_), Err(error)) => ("a", error),
                (Err(error), Ok(_)) => ("b", error),
                other => panic!("round {round}: {other:?}"),
            };
            assert!(is_conflict(&loser), "round {round}: {loser:?}");
            let stored = store.get(&id).await.unwrap().unwrap().task;
            assert_eq!(stored.status.state, TaskState::InputRequired);
            let names: Vec<_> = stored
                .artifacts
                .iter()
                .flatten()
                .map(|a| a.artifact_id.as_str())
                .collect();
            assert_eq!(
                names,
                [winner],
                "round {round}: the loser's artifact is not kept"
            );
            assert_eq!(stored.history.map(|history| history.len()), Some(1));

            // The loser's failed write left the task writable.
            let loser = if winner == "a" { &b } else { &a };
            let canceled = loser
                .cancel_task(&ctx, CancelTaskRequest::new(id))
                .await
                .unwrap();
            assert_eq!(canceled.status.state, TaskState::Canceled, "round {round}");
        }
    }
}

#[cfg(test)]
mod lag_coverage_tests {
    use super::*;
    use futures::StreamExt;

    #[tokio::test]
    async fn test_subscription_lag_is_reported_as_a_sanitized_internal_error() {
        // A subscriber that falls behind its task's channel gets a generic
        // INTERNAL_ERROR rather than the broadcast internals, and the stream
        // terminates instead of spinning on a lost buffer.
        let manager = ExecutionManager::default();
        let subscription = manager.subscribe("t");
        let channel = manager.channels.hold("t");
        for _ in 0..=EXECUTION_BUFFER_CAPACITY {
            let working = TaskStatusUpdateEvent::new("t", "c", TaskStatus::new(TaskState::Working));
            channel.send(ChannelEvent::Item(Ok(StreamResponse::StatusUpdate(
                working,
            ))));
        }

        let mut stream = subscription.into_stream(Start::After(0), ClosePolicy::Terminal, None);
        let item = stream.next().await.expect("lagged item");

        let error = item.expect_err("lag must surface as an error");
        assert_eq!(error.code, a2a::error_code::INTERNAL_ERROR);
        assert_eq!(error.message, "Internal error");

        // `done` is set on lag, so the stream ends rather than repeating.
        assert!(stream.next().await.is_none());
    }

    #[test]
    fn test_a_message_event_names_no_task() {
        let event = StreamResponse::Message(a2a::Message::new(a2a::Role::Agent, Vec::new()));
        assert_eq!(task_id_for_event(&event), None);
    }
}
