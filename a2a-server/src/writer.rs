// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! The one path every change to a task takes.
//!
//! [`apply`] is pure. It is the only code that sets a task's `generation`,
//! `timeline`, `created_at`, `updated_at` and `status.timestamp`, and an
//! artifact's `role`, `start_generation`, `end_generation` and `updated_at`.
//! It returns the event that reports the change, stamped with the task's
//! generation after it (spec §3.2.7, §3.2.8).
//!
//! [`TaskWriter`] reads the task, applies changes to it and saves it with the
//! store's compare-and-swap, one write per task at a time, and wakes the
//! long-polls that wait for the task to change.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use a2a::*;
use chrono::{DateTime, Utc};
use tokio::sync::{OwnedMutexGuard, watch};

use crate::TaskStore;
use crate::task_store::{StoredTask, TaskVersion, conflict, is_conflict};

/// Where the writer reads the time.
pub(crate) type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// The system clock.
pub(crate) fn system_clock() -> Clock {
    Arc::new(Utc::now)
}

/// One change to a task.
#[derive(Debug, Clone)]
pub(crate) enum Mutation {
    /// The executor's task. Its status, artifacts, history and metadata
    /// replace the task's, as a 1.0 server stores them; the counters stay
    /// the server's, and the client's artifacts stay.
    Snapshot(Task),
    /// An agent status.
    Status(TaskStatusUpdateEvent),
    /// A new, replaced or appended agent artifact.
    Artifact(TaskArtifactUpdateEvent),
    /// A client message that continues the task.
    ClientMessage(Message),
    /// A new, replaced or appended artifact the client writes (A2A 1.1).
    ClientArtifact(TaskArtifactUpdateEvent),
    /// A client's update to an artifact of the agent's, which the agent
    /// allowed (UA-3): it keeps the artifact's role.
    SharedArtifact(TaskArtifactUpdateEvent),
    /// CANCELED, keeping the current status message.
    Cancel,
}

impl Mutation {
    /// The change an executor event makes, or `None` for one that leaves
    /// the task as it is, such as a `Message`.
    pub(crate) fn from_event(event: &StreamResponse) -> Option<Self> {
        match event {
            StreamResponse::Task(task) => Some(Mutation::Snapshot(task.clone())),
            StreamResponse::StatusUpdate(update) => Some(Mutation::Status(update.clone())),
            StreamResponse::ArtifactUpdate(update) => Some(Mutation::Artifact(update.clone())),
            _ => None,
        }
    }

    /// Whether this sets `state`, the state of a terminal task, again.
    fn repeats(&self, state: &TaskState) -> bool {
        match self {
            Mutation::Snapshot(task) => task.status.state == *state,
            Mutation::Status(update) => update.status.state == *state,
            Mutation::Cancel => *state == TaskState::Canceled,
            Mutation::Artifact(_)
            | Mutation::ClientMessage(_)
            | Mutation::ClientArtifact(_)
            | Mutation::SharedArtifact(_) => false,
        }
    }
}

/// Stamps a task that is not saved yet as created at `now`: generation 1
/// (GEN-1), with its history, the client's first message, as its first
/// timeline entry.
pub(crate) fn create(task: &mut Task, now: DateTime<Utc>) {
    task.generation = Some(1);
    task.created_at = Some(now);
    task.updated_at = Some(now);
    let entries = task.history.iter().flatten().map(|message| {
        TimelineEntry::message(message.clone())
            .with_generation(1)
            .with_timestamp(now)
    });
    task.timeline = Some(entries.collect());
}

/// Applies `mutation` to `task` at `now` and returns the event that reports
/// it. Every mutation advances the generation by one and its event carries
/// the generation after it (GEN-2, GEN-3), so no two events share one
/// (GEN-4).
pub(crate) fn apply(
    task: &mut Task,
    mutation: Mutation,
    now: DateTime<Utc>,
) -> Result<StreamResponse, A2AError> {
    match mutation {
        Mutation::Snapshot(snapshot) => apply_snapshot(task, snapshot, now),
        Mutation::Status(update) => Ok(apply_status(task, update, now)),
        Mutation::Artifact(update) => apply_artifact(task, update, Role::Agent, now),
        Mutation::ClientMessage(message) => Ok(apply_message(task, message, now)),
        Mutation::ClientArtifact(update) | Mutation::SharedArtifact(update) => {
            apply_client_artifact(task, update, now)
        }
        Mutation::Cancel => {
            let mut status = TaskStatus::new(TaskState::Canceled);
            status.message = task.status.message.clone();
            let update =
                TaskStatusUpdateEvent::new(task.id.clone(), task.context_id.clone(), status);
            Ok(apply_status(task, update, now))
        }
    }
}

/// Moves the task to its next generation at `now`.
fn advance(task: &mut Task, now: DateTime<Utc>) -> i64 {
    let generation = task.generation.unwrap_or(0) + 1;
    task.generation = Some(generation);
    // TL-5: never earlier than the last change, whatever the clock says.
    task.updated_at = Some(task.updated_at.map_or(now, |last| last.max(now)));
    generation
}

/// Makes `status` the task's status and its next timeline entry, and returns
/// the entry's generation and time. A time the agent gave is kept (TL-6).
fn record_status(
    task: &mut Task,
    mut status: TaskStatus,
    now: DateTime<Utc>,
) -> (i64, DateTime<Utc>) {
    let at = *status.timestamp.get_or_insert(now);
    let generation = advance(task, now);
    let entry = TimelineEntry::status(status.clone())
        .with_generation(generation)
        .with_timestamp(at);
    task.timeline.get_or_insert_with(Vec::new).push(entry);
    task.status = status;
    (generation, at)
}

fn apply_status(
    task: &mut Task,
    mut update: TaskStatusUpdateEvent,
    now: DateTime<Utc>,
) -> StreamResponse {
    let (generation, at) = record_status(task, update.status.clone(), now);
    update.status = task.status.clone();
    StreamResponse::StatusUpdate(update.with_generation(generation).with_timestamp(at))
}

/// Sets an agent artifact's stamps: who created it, the generations it spans
/// and when it last changed (TL-3, TL-8).
fn stamp(artifact: &mut Artifact, role: Option<Role>, start: i64, end: i64, now: DateTime<Utc>) {
    artifact.role = role.or(Some(Role::Agent));
    artifact.start_generation = Some(start);
    artifact.end_generation = Some(end);
    artifact.updated_at = Some(now);
}

/// Each update moves the artifact's `end_generation` to its own; the update
/// with `last_chunk` is the last, so its generation is the final one. A new
/// artifact is `creator`'s; one that exists keeps its role (UA-2).
fn apply_artifact(
    task: &mut Task,
    mut update: TaskArtifactUpdateEvent,
    creator: Role,
    now: DateTime<Utc>,
) -> Result<StreamResponse, A2AError> {
    let id = &update.artifact.artifact_id;
    let index = task
        .artifacts
        .iter()
        .flatten()
        .position(|artifact| artifact.artifact_id == *id);
    let append = update.append.unwrap_or(false);
    if append && index.is_none() {
        return Err(A2AError::invalid_agent_response());
    }
    let generation = advance(task, now);
    let artifacts = task.artifacts.get_or_insert_with(Vec::new);
    let (role, start) = match index.map(|index| &artifacts[index]) {
        Some(before) => (
            before.role.clone(),
            before.start_generation.unwrap_or(generation),
        ),
        None => (Some(creator), generation),
    };
    stamp(&mut update.artifact, role, start, generation, now);
    match index {
        Some(index) if append => {
            let artifact = &mut artifacts[index];
            artifact.parts.extend(update.artifact.parts.iter().cloned());
            if let Some(metadata) = &update.artifact.metadata {
                artifact
                    .metadata
                    .get_or_insert_with(Default::default)
                    .extend(metadata.clone());
            }
            let role = artifact.role.clone();
            stamp(artifact, role, start, generation, now);
        }
        Some(index) => artifacts[index] = update.artifact.clone(),
        None => artifacts.push(update.artifact.clone()),
    }
    Ok(StreamResponse::ArtifactUpdate(
        update.with_generation(generation),
    ))
}

/// A client's update goes to this task, whatever ids it named (UA-5). Its
/// error is the client's: an append needs the artifact to exist.
fn apply_client_artifact(
    task: &mut Task,
    mut update: TaskArtifactUpdateEvent,
    now: DateTime<Utc>,
) -> Result<StreamResponse, A2AError> {
    let id = &update.artifact.artifact_id;
    if update.append == Some(true)
        && !task
            .artifacts
            .iter()
            .flatten()
            .any(|a| a.artifact_id == *id)
    {
        return Err(A2AError::invalid_params(format!(
            "artifact {id} does not exist: nothing to append to"
        )));
    }
    update.task_id = task.id.clone();
    update.context_id = task.context_id.clone();
    apply_artifact(task, update, Role::User, now)
}

/// UA-3: whether the client may update an artifact of the agent's is the
/// agent's call, made before the write (`AgentExecutor::admit`). An update
/// the agent did not allow, to an artifact that is the agent's by the time of
/// the write, is refused.
fn admit_client_artifacts(task: &Task, mutations: &[Mutation]) -> Result<(), A2AError> {
    for mutation in mutations {
        let Mutation::ClientArtifact(update) = mutation else {
            continue;
        };
        let id = &update.artifact.artifact_id;
        let existing = task
            .artifacts
            .iter()
            .flatten()
            .find(|a| a.artifact_id == *id);
        // An artifact with no role predates 1.1: the agent's.
        if existing.is_some_and(|artifact| artifact.role != Some(Role::User)) {
            return Err(A2AError::invalid_params(format!(
                "artifact {id} was written by the agent, which does not let the client update it"
            )));
        }
    }
    Ok(())
}

/// Whether two artifacts are the same but for their stamps.
fn same_content(a: &Artifact, b: &Artifact) -> bool {
    let unstamped = |artifact: &Artifact| {
        let mut artifact = artifact.clone();
        artifact.role = None;
        artifact.start_generation = None;
        artifact.end_generation = None;
        artifact.updated_at = None;
        artifact
    };
    unstamped(a) == unstamped(b)
}

/// A snapshot is one status mutation. Its artifacts take that generation
/// where they are new or changed, and keep their stamps where unchanged.
fn apply_snapshot(
    task: &mut Task,
    snapshot: Task,
    now: DateTime<Utc>,
) -> Result<StreamResponse, A2AError> {
    if snapshot.id != task.id || snapshot.context_id != task.context_id {
        return Err(A2AError::invalid_agent_response());
    }
    let before = task.artifacts.take().unwrap_or_default();
    let (generation, _) = record_status(task, snapshot.status, now);
    task.artifacts = snapshot.artifacts.map(|artifacts| {
        let stamped = artifacts.into_iter().map(|mut artifact| {
            let kept = before
                .iter()
                .find(|kept| kept.artifact_id == artifact.artifact_id);
            match kept {
                Some(kept) if same_content(kept, &artifact) && kept.end_generation.is_some() => {
                    kept.clone()
                }
                Some(kept) => {
                    let start = kept.start_generation.unwrap_or(generation);
                    stamp(&mut artifact, kept.role.clone(), start, generation, now);
                    artifact
                }
                None => {
                    stamp(&mut artifact, None, generation, generation, now);
                    artifact
                }
            }
        });
        stamped.collect()
    });
    // The client's artifacts are not the executor's to drop.
    let theirs: Vec<_> = before
        .into_iter()
        .filter(|kept| kept.role == Some(Role::User))
        .filter(|kept| {
            let mut artifacts = task.artifacts.iter().flatten();
            artifacts.all(|a| a.artifact_id != kept.artifact_id)
        })
        .collect();
    if !theirs.is_empty() {
        task.artifacts.get_or_insert_with(Vec::new).extend(theirs);
    }
    task.history = snapshot.history;
    task.metadata = snapshot.metadata;
    Ok(StreamResponse::Task(task.clone()))
}

fn apply_message(task: &mut Task, message: Message, now: DateTime<Utc>) -> StreamResponse {
    // A 1.0 history: the agent's question lives only in `status.message`,
    // which the next status replaces, so it goes in before the answer.
    let asked = task.status.message.clone();
    let history = task.history.get_or_insert_with(Vec::new);
    if let Some(asked) = asked.filter(|asked| {
        history
            .iter()
            .all(|seen| seen.message_id != asked.message_id)
    }) {
        history.push(asked);
    }
    history.push(message.clone());
    let generation = advance(task, now);
    let entry = TimelineEntry::message(message.clone())
        .with_generation(generation)
        .with_timestamp(now);
    task.timeline.get_or_insert_with(Vec::new).push(entry);
    let event = TaskMessageUpdateEvent::new(task.id.clone(), task.context_id.clone(), message);
    StreamResponse::MessageUpdate(event.with_generation(generation).with_timestamp(now))
}

/// One async lock per task. An entry is dropped with its last holder or
/// waiter.
#[derive(Default)]
pub(crate) struct TaskLocks {
    locks: Mutex<HashMap<TaskId, Arc<tokio::sync::Mutex<()>>>>,
}

/// Holds a task's lock in a [`TaskLocks`].
pub(crate) struct TaskLock {
    locks: Arc<TaskLocks>,
    task_id: TaskId,
    /// `None` while the lock is awaited.
    guard: Option<OwnedMutexGuard<()>>,
}

impl TaskLocks {
    /// Waits for the task's lock, in arrival order.
    pub(crate) async fn lock(self: &Arc<Self>, task_id: &str) -> TaskLock {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(locks.entry(task_id.to_owned()).or_default())
        };
        // Built before the wait, so a waiter dropped at any point, even with
        // the lock just handed to it, still clears its entry.
        let mut held = TaskLock {
            locks: Arc::clone(self),
            task_id: task_id.to_owned(),
            guard: None,
        };
        held.guard = Some(lock.lock_owned().await);
        held
    }

    /// Whether no task's lock is held or awaited.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }
}

impl Drop for TaskLock {
    fn drop(&mut self) {
        self.guard.take();
        let mut locks = self
            .locks
            .locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // This holder's reference is gone, and new ones are only taken under
        // the map's lock: the map alone means nobody holds or waits.
        if locks
            .get(&self.task_id)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            locks.remove(&self.task_id);
        }
    }
}

/// The generation each watched task was last saved at, for the long-polls
/// that wait on it (§3.2.7). An entry is dropped with its last watcher.
#[derive(Default)]
struct GenerationWatches {
    watches: Mutex<HashMap<TaskId, Watched>>,
}

/// A task's watch and the number of watchers that keep it.
struct Watched {
    sender: watch::Sender<i64>,
    watchers: usize,
}

/// Wakes when its task is saved; it misses no save made after it was taken.
pub(crate) struct GenerationWatch {
    watches: Arc<GenerationWatches>,
    task_id: TaskId,
    receiver: watch::Receiver<i64>,
}

impl GenerationWatches {
    fn lock(&self) -> MutexGuard<'_, HashMap<TaskId, Watched>> {
        self.watches.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Watches the task's saves from now on, opening its watch if needed.
    fn watch(self: &Arc<Self>, task_id: &str) -> GenerationWatch {
        let mut watches = self.lock();
        let watched = watches
            .entry(task_id.to_owned())
            .or_insert_with(|| Watched {
                sender: watch::Sender::new(0),
                watchers: 0,
            });
        watched.watchers += 1;
        GenerationWatch {
            watches: Arc::clone(self),
            task_id: task_id.to_owned(),
            receiver: watched.sender.subscribe(),
        }
    }

    /// Tells the task's watchers, if it has any, that it was saved at
    /// `generation`.
    fn saved(&self, task_id: &str, generation: i64) {
        if let Some(watched) = self.lock().get(task_id) {
            watched.sender.send_replace(generation);
        }
    }

    /// The number of watchers of the task.
    #[cfg(test)]
    fn watchers(&self, task_id: &str) -> usize {
        self.lock()
            .get(task_id)
            .map_or(0, |watched| watched.watchers)
    }
}

impl GenerationWatch {
    /// Waits for the task's next save; false if no save can come any more.
    pub(crate) async fn changed(&mut self) -> bool {
        self.receiver.changed().await.is_ok()
    }

    /// The generation of the task's last save seen, 0 before any.
    #[cfg(test)]
    fn generation(&self) -> i64 {
        *self.receiver.borrow()
    }
}

impl Drop for GenerationWatch {
    fn drop(&mut self) {
        let mut watches = self.watches.lock();
        // Watchers are counted under the map's lock, so of two dropped at
        // once the last one removes the entry.
        if let Some(watched) = watches.get_mut(&self.task_id) {
            watched.watchers -= 1;
            if watched.watchers == 0 {
                watches.remove(&self.task_id);
            }
        }
    }
}

/// What a write needs to find before it goes ahead.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Precondition {
    /// A terminal task's own state may be set again: the store's guard
    /// decides the rest. For a cancel's own events.
    Any,
    /// The task is not terminal, unless the write repeats its terminal
    /// status. For a turn's events.
    Open,
    /// The task is not terminal: `TASK_NOT_CANCELABLE` otherwise.
    Cancelable,
    /// A client's `ifGenerationMatch` (§3.2.2) for a message to a task whose
    /// turn runs: the task is at `generation` and not terminal, over a fresh
    /// read. No version: the turn writes meanwhile.
    OpenAt(i64),
    /// The task is still at this version: the caller decided on that read.
    Version(TaskVersion),
    /// A client's `ifGenerationMatch` (§3.2.2): the task is at `generation`,
    /// then still at `version`. Always checked over a fresh read.
    Generation {
        generation: i64,
        version: TaskVersion,
    },
}

/// Whether the task is at `expected`, the generation a client named in
/// `ifGenerationMatch` (§3.2.2). A task saved before 1.1 is at 0.
pub(crate) fn check_generation(task: &Task, expected: i64) -> Result<(), A2AError> {
    let current = task.generation.unwrap_or(0);
    if current == expected {
        Ok(())
    } else {
        Err(A2AError::task_generation_mismatch(
            &task.id, expected, current,
        ))
    }
}

impl Precondition {
    fn check(self, stored: &StoredTask, mutations: &[Mutation]) -> Result<(), A2AError> {
        let task = &stored.task;
        let state = &task.status.state;
        match self {
            Precondition::Any => Ok(()),
            Precondition::Open
                if state.is_terminal() && !mutations.iter().all(|m| m.repeats(state)) =>
            {
                Err(A2AError::invalid_request(format!(
                    "task {} is in terminal state {state:?}",
                    task.id
                )))
            }
            Precondition::Cancelable if state.is_terminal() => {
                Err(A2AError::task_not_cancelable(&task.id))
            }
            Precondition::OpenAt(generation) => {
                check_generation(task, generation)?;
                Precondition::Open.check(stored, mutations)
            }
            Precondition::Version(version) if stored.version != version => Err(conflict(&task.id)),
            Precondition::Generation {
                generation,
                version,
            } => {
                check_generation(task, generation)?;
                Precondition::Version(version).check(stored, mutations)
            }
            _ => Ok(()),
        }
    }
}

/// A saved write: the task as saved, and one event per mutation, in order.
#[derive(Debug)]
pub(crate) struct Committed {
    pub(crate) stored: StoredTask,
    pub(crate) events: Vec<StreamResponse>,
}

impl Committed {
    /// The event of the last mutation: a write's own, after any client
    /// artifacts a new task is created with.
    pub(crate) fn event(&self) -> &StreamResponse {
        &self.events[self.events.len() - 1]
    }
}

/// Makes every write to a task: one at a time per task, in arrival order,
/// each over the task as stored just before it.
pub(crate) struct TaskWriter {
    locks: Arc<TaskLocks>,
    watches: Arc<GenerationWatches>,
    clock: Clock,
}

impl TaskWriter {
    pub(crate) fn new(clock: Clock) -> Self {
        TaskWriter {
            locks: Arc::default(),
            watches: Arc::default(),
            clock,
        }
    }

    /// Watches the task's saves through this writer from now on.
    pub(crate) fn watch(&self, task_id: &str) -> GenerationWatch {
        self.watches.watch(task_id)
    }

    /// The number of watchers of the task.
    #[cfg(test)]
    pub(crate) fn watchers(&self, task_id: &str) -> usize {
        self.watches.watchers(task_id)
    }

    /// The task as stored now, read under its lock: a write that was in
    /// progress has finished, and one that follows is yet to start.
    pub(crate) async fn read(
        &self,
        store: &dyn TaskStore,
        task_id: &str,
    ) -> Result<Option<StoredTask>, A2AError> {
        let _lock = self.locks.lock(task_id).await;
        store.get(task_id).await
    }

    /// Saves `task`, new, with `mutations` applied in order: the client's
    /// artifacts, if any, then the executor's first event. A snapshot names
    /// the task, as a 1.0 server lets the executor do. Also returns the task
    /// as created, at generation 1, before the mutations.
    pub(crate) async fn create(
        &self,
        store: &dyn TaskStore,
        mut task: Task,
        mutations: Vec<Mutation>,
    ) -> Result<(Task, Committed), A2AError> {
        if let Some(Mutation::Snapshot(snapshot)) = mutations.last() {
            task.id = snapshot.id.clone();
            task.context_id = snapshot.context_id.clone();
        }
        let _lock = self.locks.lock(&task.id).await;
        let now = (self.clock)();
        create(&mut task, now);
        let created = task.clone();
        let events = mutations
            .into_iter()
            .map(|mutation| apply(&mut task, mutation, now))
            .collect::<Result<Vec<_>, _>>()?;
        let version = store.create(&task).await?;
        self.watches.saved(&task.id, task.generation.unwrap_or(0));
        let committed = Committed {
            stored: StoredTask::new(task, version),
            events,
        };
        Ok((created, committed))
    }

    /// Applies `mutations` in order and saves the result, if the task meets
    /// `precondition`. They apply over `known`, the task as the caller last
    /// read or wrote it, or over a fresh read when there is none. A conflict,
    /// another writer's change since, reads the task again and retries once.
    /// A [`Precondition::Generation`] or [`Precondition::OpenAt`] ignores
    /// `known` and reads the task.
    pub(crate) async fn commit(
        &self,
        store: &dyn TaskStore,
        task_id: &str,
        known: Option<StoredTask>,
        precondition: Precondition,
        mutations: Vec<Mutation>,
    ) -> Result<Committed, A2AError> {
        let _lock = self.locks.lock(task_id).await;
        // A client's generation is compared with the task as stored now.
        let mut known = known.filter(|_| {
            !matches!(
                precondition,
                Precondition::Generation { .. } | Precondition::OpenAt(_)
            )
        });
        let mut retried = false;
        loop {
            let stored = match known.take() {
                Some(stored) => stored,
                None => store
                    .get(task_id)
                    .await?
                    .ok_or_else(|| A2AError::task_not_found(task_id))?,
            };
            precondition.check(&stored, &mutations)?;
            admit_client_artifacts(&stored.task, &mutations)?;
            let mut task = stored.task;
            let now = (self.clock)();
            let events = mutations
                .iter()
                .map(|mutation| apply(&mut task, mutation.clone(), now))
                .collect::<Result<Vec<_>, _>>()?;
            match store.update(&task, stored.version).await {
                Ok(version) => {
                    self.watches.saved(task_id, task.generation.unwrap_or(0));
                    return Ok(Committed {
                        stored: StoredTask::new(task, version),
                        events,
                    });
                }
                Err(error) if is_conflict(&error) && !retried => retried = true,
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::InMemoryTaskStore;

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + seconds, 0).unwrap()
    }

    /// A client message whose id is its text, so two compare equal.
    fn user(text: &str) -> Message {
        let mut message = Message::new(Role::User, vec![Part::text(text)]);
        message.message_id = text.into();
        message
    }

    /// A task as `create` leaves it at `at(0)`.
    fn created() -> Task {
        let mut task = Task::new("t", "c", TaskStatus::new(TaskState::Submitted))
            .with_history(vec![user("hi")]);
        create(&mut task, at(0));
        task
    }

    fn status(state: TaskState) -> Mutation {
        Mutation::Status(TaskStatusUpdateEvent::new("t", "c", TaskStatus::new(state)))
    }

    fn artifact(id: &str, text: &str, append: bool) -> Mutation {
        let artifact = Artifact::new(id, vec![Part::text(text)]);
        Mutation::Artifact(TaskArtifactUpdateEvent::new("t", "c", artifact).with_append(append))
    }

    fn client_artifact(id: &str, text: &str, append: bool) -> Mutation {
        let artifact = Artifact::new(id, vec![Part::text(text)]);
        Mutation::ClientArtifact(TaskArtifactUpdateEvent::new("", "", artifact).with_append(append))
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

    #[test]
    fn a_new_task_starts_at_generation_1_with_its_message() {
        let task = created();
        assert_eq!(task.generation, Some(1));
        assert_eq!(
            (task.created_at, task.updated_at),
            (Some(at(0)), Some(at(0)))
        );
        let timeline = task.timeline.unwrap();
        assert_eq!(timeline.len(), 1);
        assert!(
            matches!(&timeline[0].entry, TimelineEntryKind::Message(m) if m.text() == Some("hi"))
        );
        assert_eq!(
            (timeline[0].generation, timeline[0].timestamp),
            (Some(1), Some(at(0)))
        );
    }

    // TL-6: the status, its timeline entry and its event share one time: the
    // agent's when it gave one, `now` otherwise.
    #[test]
    fn a_status_keeps_the_agents_time_or_takes_now() {
        let mut task = created();
        let event = apply(&mut task, status(TaskState::Working), at(5)).unwrap();
        let StreamResponse::StatusUpdate(update) = event else {
            panic!("{event:?}")
        };
        assert_eq!(update.timestamp, Some(at(5)));
        assert_eq!(update.status.timestamp, Some(at(5)));
        assert_eq!(task.status.timestamp, Some(at(5)));

        let given = TaskStatus::new(TaskState::InputRequired).with_timestamp(at(-100));
        let mutation = Mutation::Status(TaskStatusUpdateEvent::new("t", "c", given));
        let StreamResponse::StatusUpdate(update) = apply(&mut task, mutation, at(6)).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(update.timestamp, Some(at(-100)));
        let entry = task.timeline.as_ref().unwrap().last().unwrap();
        assert_eq!(entry.timestamp, Some(at(-100)));
        // TL-5: the task's own time does not go back with it.
        assert_eq!(task.updated_at, Some(at(6)));
    }

    // TL-8: an artifact starts and ends at its creation; each update moves
    // the end and keeps the start; an append keeps the parts so far.
    #[test]
    fn an_artifact_spans_the_generations_of_its_updates() {
        let mut task = created();
        apply(&mut task, artifact("a", "one", false), at(1)).unwrap();
        apply(&mut task, status(TaskState::Working), at(2)).unwrap();
        let event = apply(&mut task, artifact("a", "two", true), at(3)).unwrap();
        let StreamResponse::ArtifactUpdate(update) = event else {
            panic!("{event:?}")
        };
        assert_eq!(update.generation, Some(4));
        assert_eq!(
            update.artifact.parts.len(),
            1,
            "the event carries the chunk"
        );
        let stored = &task.artifacts.as_ref().unwrap()[0];
        assert_eq!(stored.parts.len(), 2);
        assert_eq!(
            (stored.start_generation, stored.end_generation),
            (Some(2), Some(4))
        );
        assert_eq!(stored.role, Some(Role::Agent));
        assert_eq!(stored.updated_at, Some(at(3)));
        assert_eq!(update.artifact.start_generation, Some(2));

        // An append to an artifact that does not exist changes nothing.
        let before = task.clone();
        let error = apply(&mut task, artifact("b", "x", true), at(4)).unwrap_err();
        assert_eq!(error.code, error_code::INVALID_AGENT_RESPONSE);
        assert_eq!(task, before);
    }

    // A snapshot is one status mutation: its content replaces the task's,
    // and the counters stay the server's.
    #[test]
    fn a_snapshot_replaces_the_content_and_keeps_the_counters() {
        let mut task = created();
        apply(&mut task, artifact("kept", "same", false), at(1)).unwrap();
        apply(&mut task, artifact("changed", "old", false), at(1)).unwrap();
        let mut snapshot = Task::new("t", "c", TaskStatus::new(TaskState::Completed));
        snapshot.generation = Some(99);
        snapshot.timeline = Some(Vec::new());
        snapshot.artifacts = Some(vec![
            Artifact::new("kept", vec![Part::text("same")]),
            Artifact::new("changed", vec![Part::text("new")]),
            Artifact::new("added", vec![Part::text("new")]),
        ]);
        snapshot.history = Some(vec![user("replaced")]);

        let event = apply(&mut task, Mutation::Snapshot(snapshot), at(2)).unwrap();
        assert_eq!(event, StreamResponse::Task(task.clone()));
        assert_eq!(task.generation, Some(4));
        assert_eq!(task.timeline.as_ref().unwrap().len(), 2);
        assert_eq!(task.status.timestamp, Some(at(2)));
        let spans: Vec<_> = task
            .artifacts
            .iter()
            .flatten()
            .map(|a| (a.start_generation.unwrap(), a.end_generation.unwrap()))
            .collect();
        assert_eq!(spans, [(2, 2), (3, 4), (4, 4)]);
        assert_eq!(task.history, Some(vec![user("replaced")]));

        let mut other = task.clone();
        other.id = "elsewhere".into();
        let error = apply(&mut task, Mutation::Snapshot(other), at(3)).unwrap_err();
        assert_eq!(error.code, error_code::INVALID_AGENT_RESPONSE);
    }

    // A follow-up: the question the agent asked goes into the 1.0 history
    // before the answer, and the answer is a timeline entry of its own.
    #[test]
    fn a_client_message_follows_the_question_it_answers() {
        let mut task = created();
        let question = Message::new(Role::Agent, vec![Part::text("which?")]);
        let asked = TaskStatus::new(TaskState::InputRequired).with_message(question.clone());
        let mutation = Mutation::Status(TaskStatusUpdateEvent::new("t", "c", asked));
        apply(&mut task, mutation, at(1)).unwrap();

        let event = apply(&mut task, Mutation::ClientMessage(user("that")), at(2)).unwrap();
        let StreamResponse::MessageUpdate(update) = event else {
            panic!("{event:?}")
        };
        assert_eq!(
            (update.generation, update.timestamp),
            (Some(3), Some(at(2)))
        );
        assert_eq!(task.history, Some(vec![user("hi"), question, user("that")]));
        let entry = task.timeline.as_ref().unwrap().last().unwrap();
        assert!(matches!(&entry.entry, TimelineEntryKind::Message(m) if *m == user("that")));
    }

    #[test]
    fn a_cancel_keeps_the_status_message() {
        let mut task = created();
        let working = TaskStatus::new(TaskState::Working).with_message(user("busy"));
        apply(
            &mut task,
            Mutation::Status(TaskStatusUpdateEvent::new("t", "c", working)),
            at(1),
        )
        .unwrap();
        let event = apply(&mut task, Mutation::Cancel, at(2)).unwrap();
        let StreamResponse::StatusUpdate(update) = event else {
            panic!("{event:?}")
        };
        assert_eq!(update.status.state, TaskState::Canceled);
        assert_eq!(update.status.message, Some(user("busy")));
    }

    // UA-2, UA-5, UA-6, UA-8: a client's artifact is the client's, goes to
    // this task, and takes the server's generation and time.
    #[test]
    fn a_client_artifact_is_the_clients_at_the_servers_generation() {
        let mut task = created();
        let Mutation::ClientArtifact(mut sent) = client_artifact("u", "one", false) else {
            unreachable!()
        };
        sent.generation = Some(9_000_000_000_000_000_000);
        sent.artifact.role = Some(Role::Agent);
        sent.artifact.end_generation = Some(77);
        let event = apply(&mut task, Mutation::ClientArtifact(sent), at(1)).unwrap();
        let StreamResponse::ArtifactUpdate(update) = event else {
            panic!("{event:?}")
        };
        assert_eq!(
            (update.task_id.as_str(), update.context_id.as_str()),
            ("t", "c")
        );
        assert_eq!(update.generation, Some(2));
        assert_eq!(update.artifact.role, Some(Role::User));
        assert_eq!(update.artifact.updated_at, Some(at(1)));
        let stored = |task: &Task| task.artifacts.as_ref().unwrap()[0].clone();
        assert_eq!(stored(&task), update.artifact);
        assert_eq!(
            (stored(&task).start_generation, stored(&task).end_generation),
            (Some(2), Some(2))
        );

        // An append adds to it, a replace swaps its parts: it stays the client's.
        apply(&mut task, client_artifact("u", "two", true), at(2)).unwrap();
        assert_eq!(stored(&task).parts.len(), 2);
        apply(&mut task, client_artifact("u", "new", false), at(3)).unwrap();
        assert_eq!(stored(&task).parts, [Part::text("new")]);
        assert_eq!(stored(&task).role, Some(Role::User));
        assert_eq!(
            (stored(&task).start_generation, stored(&task).end_generation),
            (Some(2), Some(4))
        );

        // An append to nothing is the client's error, and changes nothing.
        let before = task.clone();
        let error = apply(&mut task, client_artifact("v", "x", true), at(4)).unwrap_err();
        assert_eq!(error.code, error_code::INVALID_PARAMS);
        assert_eq!(task, before);
    }

    // The executor's snapshot replaces the agent's artifacts, not the client's.
    #[test]
    fn a_snapshot_keeps_the_clients_artifacts() {
        let mut task = created();
        apply(&mut task, artifact("a", "agent", false), at(1)).unwrap();
        apply(&mut task, client_artifact("u", "client", false), at(1)).unwrap();
        let snapshot = Task::new("t", "c", TaskStatus::new(TaskState::Completed));
        apply(&mut task, Mutation::Snapshot(snapshot), at(2)).unwrap();
        let ids: Vec<_> = task
            .artifacts
            .iter()
            .flatten()
            .map(|a| a.artifact_id.as_str())
            .collect();
        assert_eq!(ids, ["u"]);
        assert_eq!(task.artifacts.as_ref().unwrap()[0].role, Some(Role::User));
    }

    /// A small deterministic generator, so a failing seed can be replayed.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    fn random_mutation(rng: &mut Rng, task: &Task) -> Mutation {
        let id = ["a", "b", "c"][rng.below(3) as usize];
        match rng.below(7) {
            0 => {
                let state = [
                    TaskState::Working,
                    TaskState::InputRequired,
                    TaskState::Completed,
                ];
                let mut status = TaskStatus::new(state[rng.below(3) as usize].clone());
                if rng.below(2) == 0 {
                    status.timestamp = Some(at(rng.below(200) as i64 - 100));
                }
                Mutation::Status(TaskStatusUpdateEvent::new("t", "c", status))
            }
            1 | 2 => {
                let Mutation::Artifact(update) = artifact(id, "x", rng.below(2) == 0) else {
                    unreachable!()
                };
                Mutation::Artifact(update.with_last_chunk(rng.below(2) == 0))
            }
            3 => Mutation::ClientMessage(user("more")),
            4 => {
                let id = ["a", "u"][rng.below(2) as usize];
                client_artifact(id, "y", rng.below(2) == 0)
            }
            5 => {
                let mut snapshot = task.clone();
                snapshot.status = TaskStatus::new(TaskState::Working);
                if let Some(artifacts) = snapshot.artifacts.as_mut().filter(|a| !a.is_empty()) {
                    let index = rng.below(artifacts.len() as u64) as usize;
                    artifacts[index].parts.push(Part::text("edited"));
                }
                snapshot
                    .artifacts
                    .get_or_insert_with(Vec::new)
                    .push(Artifact::new(
                        format!("s{}", rng.below(1000)),
                        vec![Part::text("new")],
                    ));
                Mutation::Snapshot(snapshot)
            }
            _ => Mutation::Cancel,
        }
    }

    // GEN-1 to GEN-4, TL-1 to TL-6 and TL-8 over random sequences of
    // mutations, with a clock that also goes back.
    #[test]
    fn every_mutation_sequence_keeps_the_generation_and_timeline_rules() {
        for seed in 1..=500u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut task = created();
            assert_eq!(task.generation, Some(1), "seed {seed}");
            for _ in 0..rng.below(30) {
                let now = at(rng.below(200) as i64 - 100);
                let before = task.clone();
                let mutation = random_mutation(&mut rng, &task);
                let Ok(event) = apply(&mut task, mutation, now) else {
                    assert_eq!(
                        task, before,
                        "seed {seed}: a refused mutation changes nothing"
                    );
                    continue;
                };
                let generation = task.generation.unwrap();
                // GEN-2, GEN-3, and so GEN-4.
                assert_eq!(generation, before.generation.unwrap() + 1, "seed {seed}");
                assert_eq!(
                    super::tests::generation(&event),
                    Some(generation),
                    "seed {seed}"
                );
                // TL-4, TL-5.
                assert_eq!(task.created_at, Some(at(0)), "seed {seed}");
                assert!(task.updated_at >= before.updated_at, "seed {seed}");
                assert!(task.updated_at >= Some(now), "seed {seed}");
                // TL-1, TL-2: generations rise along the timeline, each entry timed.
                let timeline = task.timeline.as_ref().unwrap();
                assert!(
                    timeline
                        .windows(2)
                        .all(|w| w[0].generation < w[1].generation)
                );
                assert!(timeline.iter().all(|entry| entry.timestamp.is_some()));
                let last = timeline.last().unwrap();
                match &event {
                    StreamResponse::StatusUpdate(update) => {
                        assert_eq!(last.generation, Some(generation), "seed {seed}");
                        // TL-6.
                        assert_eq!(update.timestamp, last.timestamp, "seed {seed}");
                        assert_eq!(update.status.timestamp, update.timestamp, "seed {seed}");
                        assert_eq!(update.status, task.status, "seed {seed}");
                    }
                    StreamResponse::MessageUpdate(update) => {
                        assert_eq!(last.generation, Some(generation), "seed {seed}");
                        assert_eq!(update.timestamp, last.timestamp, "seed {seed}");
                    }
                    StreamResponse::ArtifactUpdate(update) => {
                        assert_eq!(timeline, before.timeline.as_ref().unwrap(), "seed {seed}");
                        let id = &update.artifact.artifact_id;
                        let stored = task
                            .artifacts
                            .iter()
                            .flatten()
                            .find(|a| a.artifact_id == *id);
                        let was = before
                            .artifacts
                            .iter()
                            .flatten()
                            .find(|a| a.artifact_id == *id);
                        let stored = stored.unwrap();
                        // UA-2: the creator's role, on the event and the artifact.
                        assert_eq!(update.artifact.role, stored.role, "seed {seed}");
                        if let Some(was) = was {
                            assert_eq!(stored.role, was.role, "seed {seed}");
                        }
                        // TL-8.
                        assert_eq!(stored.end_generation, Some(generation), "seed {seed}");
                        let start = was.map_or(Some(generation), |was| was.start_generation);
                        assert_eq!(stored.start_generation, start, "seed {seed}");
                        assert_eq!(update.artifact.start_generation, start, "seed {seed}");
                        assert_eq!(
                            update.artifact.end_generation,
                            Some(generation),
                            "seed {seed}"
                        );
                    }
                    StreamResponse::Task(snapshot) => {
                        assert_eq!(snapshot, &task, "seed {seed}");
                        assert_eq!(last.generation, Some(generation), "seed {seed}");
                    }
                    other => panic!("seed {seed}: {other:?}"),
                }
                // The client's artifacts stay, whatever the agent does.
                for theirs in before.artifacts.iter().flatten() {
                    if theirs.role == Some(Role::User) {
                        let kept = task.artifacts.iter().flatten();
                        assert!(
                            kept.filter(|a| a.role == Some(Role::User))
                                .any(|a| a.artifact_id == theirs.artifact_id),
                            "seed {seed}"
                        );
                    }
                }
                // TL-3, TL-8: every artifact is stamped within the task's span.
                for artifact in task.artifacts.iter().flatten() {
                    let (start, end) = (
                        artifact.start_generation.unwrap(),
                        artifact.end_generation.unwrap(),
                    );
                    assert!(
                        1 <= start && start <= end && end <= generation,
                        "seed {seed}"
                    );
                    assert!(
                        artifact.updated_at.is_some() && artifact.role.is_some(),
                        "seed {seed}"
                    );
                }
            }
        }
    }

    async fn stored(store: &InMemoryTaskStore, state: TaskState) -> StoredTask {
        let mut task = created();
        task.status = TaskStatus::new(state);
        store.create(&task).await.unwrap();
        store.get("t").await.unwrap().unwrap()
    }

    fn writer() -> TaskWriter {
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(0));
        TaskWriter::new(Arc::new(move || {
            at(clock.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
        }))
    }

    // A write over a task another writer changed since: it reads the task
    // again and goes over that, once.
    #[tokio::test]
    async fn a_conflict_reads_the_task_again_and_retries_once() {
        let store = InMemoryTaskStore::new();
        let read = stored(&store, TaskState::Working).await;
        let writer = writer();
        let other = writer
            .commit(
                &store,
                "t",
                None,
                Precondition::Open,
                vec![artifact("a", "x", false)],
            )
            .await
            .unwrap();

        let committed = writer
            .commit(
                &store,
                "t",
                Some(read.clone()),
                Precondition::Open,
                vec![status(TaskState::InputRequired)],
            )
            .await
            .unwrap();
        let task = committed.stored.task;
        assert_eq!(task.generation, Some(3), "over the other write");
        assert_eq!(task.artifacts, other.stored.task.artifacts);
        assert_eq!(
            store.get("t").await.unwrap().unwrap(),
            StoredTask::new(task, committed.stored.version)
        );

        // A write that must go over the version it read fails instead.
        let error = writer
            .commit(
                &store,
                "t",
                Some(read.clone()),
                Precondition::Version(read.version),
                vec![status(TaskState::Working)],
            )
            .await
            .unwrap_err();
        assert!(is_conflict(&error), "{error:?}");
    }

    // A terminal task takes its own terminal status again and nothing else;
    // a cancel finds it not cancelable.
    #[tokio::test]
    async fn a_terminal_task_takes_only_its_own_state_again() {
        let store = InMemoryTaskStore::new();
        stored(&store, TaskState::Canceled).await;
        let writer = writer();
        let commit =
            |precondition, mutation| writer.commit(&store, "t", None, precondition, vec![mutation]);

        let error = commit(Precondition::Open, artifact("a", "x", false))
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::INVALID_REQUEST);
        let error = commit(Precondition::Open, status(TaskState::Failed))
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::INVALID_REQUEST);
        let error = commit(Precondition::Cancelable, Mutation::Cancel)
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::TASK_NOT_CANCELABLE);
        let again = commit(Precondition::Open, status(TaskState::Canceled))
            .await
            .unwrap();
        assert_eq!(again.stored.task.generation, Some(2));
        // A cancel's own events: the store's guard decides.
        commit(Precondition::Any, artifact("a", "x", false))
            .await
            .unwrap();
        let error = commit(Precondition::Any, status(TaskState::Completed))
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::INVALID_REQUEST);
    }

    // A continuation's arrival: the message first, then the updates in list
    // order, one generation each, in one write.
    #[tokio::test]
    async fn a_message_and_its_artifacts_are_one_write() {
        let store = InMemoryTaskStore::new();
        let read = stored(&store, TaskState::InputRequired).await;
        let committed = writer()
            .commit(
                &store,
                "t",
                Some(read.clone()),
                Precondition::Version(read.version),
                vec![
                    Mutation::ClientMessage(user("here")),
                    client_artifact("u", "one", false),
                    client_artifact("u", "two", true),
                ],
            )
            .await
            .unwrap();
        let generations: Vec<_> = committed.events.iter().map(generation).collect();
        assert_eq!(generations, [Some(2), Some(3), Some(4)]);
        assert!(matches!(
            committed.events[0],
            StreamResponse::MessageUpdate(_)
        ));
        assert_eq!(store.get("t").await.unwrap().unwrap(), committed.stored);
        let artifact = &committed.stored.task.artifacts.as_ref().unwrap()[0];
        assert_eq!(artifact.parts.len(), 2);
    }

    // UA-3: an update to the agent's artifact is refused, until the agent can
    // allow it (#657), and the write saves nothing, the message included.
    #[tokio::test]
    async fn the_agents_artifacts_are_not_the_clients_to_update() {
        let store = InMemoryTaskStore::new();
        stored(&store, TaskState::InputRequired).await;
        let writer = writer();
        writer
            .commit(
                &store,
                "t",
                None,
                Precondition::Open,
                vec![artifact("a", "x", false)],
            )
            .await
            .unwrap();
        // One from before 1.1, with no role, is the agent's too.
        let mut legacy = store.get("t").await.unwrap().unwrap();
        legacy.task.artifacts.as_mut().unwrap()[0].role = None;
        store.update(&legacy.task, legacy.version).await.unwrap();
        let read = store.get("t").await.unwrap().unwrap();

        for append in [false, true] {
            let error = writer
                .commit(
                    &store,
                    "t",
                    None,
                    Precondition::Open,
                    vec![
                        Mutation::ClientMessage(user("edit")),
                        client_artifact("a", "edit", append),
                    ],
                )
                .await
                .unwrap_err();
            assert_eq!(error.code, error_code::INVALID_PARAMS, "{error:?}");
            assert_eq!(store.get("t").await.unwrap().unwrap(), read);
        }
    }

    // UA-3: an update the agent allowed is applied to the agent's artifact,
    // which stays the agent's.
    #[tokio::test]
    async fn an_update_the_agent_allowed_keeps_the_agents_role() {
        let store = InMemoryTaskStore::new();
        stored(&store, TaskState::InputRequired).await;
        let writer = writer();
        let added = vec![artifact("a", "x", false)];
        let added = writer
            .commit(&store, "t", None, Precondition::Open, added)
            .await
            .unwrap();
        let Mutation::ClientArtifact(update) = client_artifact("a", "edit", false) else {
            unreachable!()
        };
        let allowed = vec![Mutation::SharedArtifact(update)];
        let committed = writer
            .commit(&store, "t", Some(added.stored), Precondition::Open, allowed)
            .await
            .unwrap();
        let edited = &committed.stored.task.artifacts.as_ref().unwrap()[0];
        assert_eq!(edited.parts, [Part::text("edit")]);
        assert_eq!(edited.role, Some(Role::Agent));
    }

    // A message to a turn that runs names a generation, not a version: the
    // turn writes meanwhile. It is checked over a fresh read, and the task
    // must be open.
    #[tokio::test]
    async fn a_generation_holds_while_the_turn_writes() {
        let store = InMemoryTaskStore::new();
        let read = stored(&store, TaskState::Working).await;
        let writer = writer();
        let first = writer
            .commit(
                &store,
                "t",
                None,
                Precondition::Open,
                vec![status(TaskState::Working)],
            )
            .await
            .unwrap();
        // `read` is stale and the generation is the current one: it commits.
        let current = first.stored.task.generation.unwrap();
        let answer = || vec![Mutation::ClientMessage(user("that"))];
        let taken = writer
            .commit(
                &store,
                "t",
                Some(read),
                Precondition::OpenAt(current),
                answer(),
            )
            .await
            .unwrap();
        assert_eq!(taken.stored.task.generation, Some(current + 1));

        let stale = Precondition::OpenAt(current);
        let error = writer
            .commit(&store, "t", None, stale, answer())
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::TASK_GENERATION_MISMATCH);

        let done = vec![status(TaskState::Completed)];
        writer
            .commit(&store, "t", None, Precondition::Open, done)
            .await
            .unwrap();
        let ended = Precondition::OpenAt(current + 2);
        let error = writer.commit(&store, "t", None, ended, answer()).await;
        assert_eq!(error.unwrap_err().code, error_code::INVALID_REQUEST);
    }

    // A new task's client artifacts apply after its message and before the
    // executor's first event, which is the write's own.
    #[tokio::test]
    async fn a_new_task_takes_its_client_artifacts_first() {
        let store = InMemoryTaskStore::new();
        let mut task = Task::new("t", "c", TaskStatus::new(TaskState::Submitted));
        task.history = Some(vec![user("hi")]);
        let (created, committed) = writer()
            .create(
                &store,
                task,
                vec![
                    client_artifact("u", "one", false),
                    status(TaskState::Working),
                ],
            )
            .await
            .unwrap();
        assert_eq!(created.generation, Some(1));
        let generations: Vec<_> = committed.events.iter().map(generation).collect();
        assert_eq!(generations, [Some(2), Some(3)]);
        assert!(matches!(committed.event(), StreamResponse::StatusUpdate(_)));
        assert_eq!(
            committed.stored.task.artifacts.as_ref().unwrap()[0].role,
            Some(Role::User)
        );
    }

    #[tokio::test]
    async fn a_lock_dropped_while_waiting_leaves_no_entry() {
        let locks = Arc::new(TaskLocks::default());
        let first = locks.lock("t").await;
        let mut second = Box::pin(locks.lock("t"));
        assert!(futures::poll!(&mut second).is_pending());
        drop(first);
        drop(second);
        assert!(locks.is_empty());
    }

    // A watch wakes at every save made after it was taken, with the
    // generation saved; a save made before is not news to it.
    #[tokio::test]
    async fn a_watch_wakes_at_every_save_after_it_was_taken() {
        let store = InMemoryTaskStore::new();
        let writer = writer();
        let mut first = writer.watch("t");
        let task = Task::new("t", "c", TaskStatus::new(TaskState::Submitted));
        let created = writer.create(&store, task, vec![status(TaskState::Working)]);
        created.await.unwrap();
        assert!(first.changed().await);
        assert_eq!(first.generation(), 2);

        let mut second = writer.watch("t");
        assert!(futures::poll!(Box::pin(second.changed())).is_pending());
        let added = vec![artifact("a", "x", false)];
        writer
            .commit(&store, "t", None, Precondition::Open, added)
            .await
            .unwrap();
        for watch in [&mut first, &mut second] {
            assert!(watch.changed().await);
            assert_eq!(watch.generation(), 3);
        }
    }

    // Watchers are counted under the registry's lock: of two dropped at once
    // on two threads, the last removes the entry. A save opens none.
    #[tokio::test]
    async fn the_last_watcher_dropped_removes_the_entry() {
        let writer = writer();
        for _ in 0..500 {
            let watches = [writer.watch("t"), writer.watch("t")];
            assert_eq!(writer.watchers("t"), 2);
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let threads: Vec<_> = watches
                .into_iter()
                .map(|watch| {
                    let barrier = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        barrier.wait();
                        drop(watch);
                    })
                })
                .collect();
            for thread in threads {
                thread.join().unwrap();
            }
            assert!(writer.watches.lock().is_empty());
        }

        let store = InMemoryTaskStore::new();
        stored(&store, TaskState::Working).await;
        let added = vec![artifact("a", "x", false)];
        writer
            .commit(&store, "t", None, Precondition::Open, added)
            .await
            .unwrap();
        assert!(writer.watches.lock().is_empty());
    }

    fn answer(generation: i64, version: TaskVersion) -> (Precondition, Vec<Mutation>) {
        let precondition = Precondition::Generation {
            generation,
            version,
        };
        (precondition, vec![Mutation::ClientMessage(user("that"))])
    }

    // §3.2.2: a client's generation is compared with the task as stored now,
    // not as the caller read it.
    #[tokio::test]
    async fn a_generation_is_checked_over_a_fresh_read() {
        let store = InMemoryTaskStore::new();
        let read = stored(&store, TaskState::InputRequired).await;
        let writer = writer();
        let commit = |(precondition, mutations)| {
            writer.commit(&store, "t", Some(read.clone()), precondition, mutations)
        };
        let first = commit(answer(1, read.version)).await.unwrap();
        // Checked over `read`, at 1, this one would fail.
        let second = commit(answer(2, first.stored.version)).await.unwrap();
        assert_eq!(second.stored.task.generation, Some(3));

        let error = commit(answer(2, second.stored.version)).await.unwrap_err();
        assert_eq!(error.code, error_code::TASK_GENERATION_MISMATCH);
        assert_eq!(
            error.message,
            "task generation mismatch: expected 2 but current generation is 3"
        );
        // A matching generation still needs the version the caller read.
        let error = commit(answer(3, first.stored.version)).await.unwrap_err();
        assert!(is_conflict(&error), "{error:?}");

        // A task saved before 1.1 is at 0.
        let mut task = created();
        task.generation = None;
        assert!(check_generation(&task, 0).is_ok());
        let error = check_generation(&task, 1).unwrap_err();
        assert!(error.message.ends_with("current generation is 0"));
    }

    /// The in-memory store; its next `armed` updates wait for each other, so
    /// racing writers have all read the task before any writes it.
    struct BarrierStore {
        inner: InMemoryTaskStore,
        barrier: tokio::sync::Barrier,
        armed: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl TaskStore for BarrierStore {
        async fn create(&self, task: &Task) -> Result<TaskVersion, A2AError> {
            self.inner.create(task).await
        }

        async fn update(
            &self,
            task: &Task,
            expected: TaskVersion,
        ) -> Result<TaskVersion, A2AError> {
            use std::sync::atomic::Ordering::SeqCst;
            // Takes one of the armed waits, if any is left.
            let mut armed = self.armed.load(SeqCst);
            while armed > 0 {
                match self
                    .armed
                    .compare_exchange(armed, armed - 1, SeqCst, SeqCst)
                {
                    Ok(_) => break,
                    Err(seen) => armed = seen,
                }
            }
            if armed > 0 {
                self.barrier.wait().await;
            }
            self.inner.update(task, expected).await
        }

        async fn get(&self, id: &str) -> Result<Option<StoredTask>, A2AError> {
            self.inner.get(id).await
        }

        async fn list(
            &self,
            req: &ListTasksRequest,
            order: crate::compat::TaskOrder,
        ) -> Result<ListTasksResponse, A2AError> {
            self.inner.list(req, order).await
        }

        async fn begin_cancel(&self, id: &str) -> Result<Task, A2AError> {
            self.inner.begin_cancel(id).await
        }
    }

    // Two answers with one generation: through one writer, its lock orders
    // them; through two on one store, as in two processes, the loser's
    // conflict reads the task again and finds the winner's message.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_answers_with_one_generation_have_one_winner() {
        for processes in [1, 2] {
            let store = BarrierStore {
                inner: InMemoryTaskStore::new(),
                barrier: tokio::sync::Barrier::new(2),
                armed: (if processes == 2 { 2 } else { 0 }).into(),
            };
            let read = stored(&store.inner, TaskState::InputRequired).await;
            let writers = [writer(), writer()];
            let second = &writers[processes - 1];
            let (a, b) = tokio::join!(
                {
                    let (precondition, mutations) = answer(1, read.version);
                    writers[0].commit(&store, "t", None, precondition, mutations)
                },
                {
                    let (precondition, mutations) = answer(1, read.version);
                    second.commit(&store, "t", None, precondition, mutations)
                },
            );
            let error = match (a, b) {
                (Ok(_), Err(error)) | (Err(error), Ok(_)) => error,
                other => panic!("{processes} processes: {other:?}"),
            };
            assert_eq!(error.code, error_code::TASK_GENERATION_MISMATCH);
            assert!(
                error
                    .message
                    .ends_with("expected 1 but current generation is 2")
            );
            let task = store.get("t").await.unwrap().unwrap().task;
            assert_eq!(task.generation, Some(2), "{processes} processes");
        }
    }
}
