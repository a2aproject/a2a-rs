// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use a2a::*;
use async_trait::async_trait;

use crate::compat::TaskOrder;

/// A store's version of a task, for compare-and-swap.
///
/// Opaque to the handler, which only hands back the version it was given. It
/// is not the task's `generation`: a store may use its native row version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TaskVersion(u64);

impl TaskVersion {
    pub const fn new(value: u64) -> Self {
        TaskVersion(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// A task as stored, with the version an update must name.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub struct StoredTask {
    pub task: Task,
    pub version: TaskVersion,
}

impl StoredTask {
    pub fn new(task: Task, version: TaskVersion) -> Self {
        StoredTask { task, version }
    }
}

const CONFLICT_REASON: &str = "TASK_VERSION_CONFLICT";
const CONFLICT_DOMAIN: &str = "a2a-server";

/// The error a store returns when a write finds the task other than the
/// caller expects: `create` for a task that exists, `update` for a version
/// other than `expected`.
pub fn conflict(task_id: &str) -> A2AError {
    A2AError::internal(format!("task {task_id} changed since it was read")).with_details(vec![
        TypedDetail::error_info(CONFLICT_REASON, CONFLICT_DOMAIN, None),
    ])
}

/// Whether `error` is a [`conflict`].
pub fn is_conflict(error: &A2AError) -> bool {
    error.details.iter().flatten().any(|detail| {
        detail.type_url == ERROR_INFO_TYPE
            && detail.value.get("reason").and_then(|v| v.as_str()) == Some(CONFLICT_REASON)
            && detail.value.get("domain").and_then(|v| v.as_str()) == Some(CONFLICT_DOMAIN)
    })
}

// --8<-- [start:task-store]
/// Interface for persisting and retrieving tasks.
///
/// Writes are compare-and-swap: `update` names the version it read, so two
/// writers sharing a store cannot lose each other's changes. The
/// [`contract`](super::contract) module checks an implementation.
#[async_trait]
pub trait TaskStore: Send + Sync + 'static {
    /// Saves a new task and returns its first version.
    ///
    /// [`conflict`] if a task with its id exists.
    async fn create(&self, task: &Task) -> Result<TaskVersion, A2AError>;

    /// Replaces a task whose stored version is still `expected`, and returns
    /// the new version. The check and the write are one atomic step.
    ///
    /// - [`conflict`] if the stored version is not `expected`.
    /// - `TASK_NOT_FOUND` if there is no such task.
    /// - `INVALID_REQUEST` if the stored task is terminal and `task` has
    ///   another state: a terminal state never changes. The same terminal
    ///   state again is accepted.
    async fn update(&self, task: &Task, expected: TaskVersion) -> Result<TaskVersion, A2AError>;

    /// Gets a task and its version.
    async fn get(&self, task_id: &str) -> Result<Option<StoredTask>, A2AError>;

    /// List tasks matching the request criteria, in `order`.
    ///
    /// Both orders are newest first and page with a cursor rather than an
    /// offset. `StatusTimestampDesc`, for a 1.0 caller, sorts by status
    /// timestamp (A2A 1.0.1 §3.1.4); `CreatedAtDesc`, for a 1.1 caller, by
    /// `created_at` (A2A 1.1 §3.1.4). A page token resumes only the order
    /// that issued it.
    ///
    /// An implementation must honour `req.page_size` and set
    /// `next_page_token` when more tasks remain. `DefaultRequestHandler`
    /// clamps `page_size` to
    /// [`MAX_PAGE_SIZE`](crate::pagination::MAX_PAGE_SIZE) before calling
    /// this, and truncates the response to that bound if more comes back --
    /// so a store that ignores `page_size` will have its extra tasks
    /// dropped, and the caller loses them, because the handler cannot
    /// synthesise a continuation token for a paging scheme it does not own.
    async fn list(
        &self,
        req: &ListTasksRequest,
        order: TaskOrder,
    ) -> Result<ListTasksResponse, A2AError>;

    /// Atomically check that a task is not in a terminal state and transition
    /// it to `CANCELED`, returning the updated task. Its version changes, so
    /// a writer holding the old one gets a [`conflict`].
    ///
    /// `TASK_NOT_CANCELABLE` if the task is already terminal,
    /// `TASK_NOT_FOUND` if it does not exist.
    ///
    /// Deliberately has no default implementation. A default could only read
    /// and then write, which is the check-then-act race this method exists to
    /// close, and an implementor who did not notice would inherit it silently.
    /// Serialise the check and the transition -- see `InMemoryTaskStore`, which
    /// holds its write lock across both.
    ///
    /// `DefaultRequestHandler` no longer calls it: it cancels with `update`,
    /// like every other write, so the change is stamped with a generation.
    async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError>;
}
// --8<-- [end:task-store]
