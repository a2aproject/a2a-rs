// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use a2a::*;
use futures::stream::BoxStream;
use serde_json::Value;
use std::collections::HashMap;
use tokio_util::sync::CancellationToken;

use crate::middleware::{ServiceParams, User};

/// Context passed to the [`AgentExecutor`] for each execution.
///
/// New fields may be added in a minor release. Build one with
/// [`ExecutorContext::new`] and set the fields you need:
///
/// ```
/// # use a2a_server::ExecutorContext;
/// let mut ctx = ExecutorContext::new("task-1", "context-1");
/// ctx.tenant = Some("acme".into());
/// assert!(!ctx.cancel.is_cancelled());
/// ```
#[non_exhaustive]
pub struct ExecutorContext {
    /// The message that triggered execution. `None` for a cancellation, and
    /// for a request that sends only artifact updates.
    pub message: Option<Message>,
    /// The artifact updates the client sent with this request (A2A 1.1),
    /// in order and bound to this task. Empty for most requests.
    pub artifact_updates: Vec<TaskArtifactUpdateEvent>,
    /// The task ID being executed.
    pub task_id: TaskId,
    /// The existing task, if this is a continuation.
    pub stored_task: Option<Task>,
    /// Context ID grouping related interactions.
    pub context_id: String,
    /// Request metadata.
    pub metadata: Option<HashMap<String, Value>>,
    /// Authenticated user info.
    pub user: Option<User>,
    /// Service parameters (headers/metadata) from the request.
    pub service_params: ServiceParams,
    /// Optional tenant ID.
    pub tenant: Option<String>,
    /// Fires when `CancelTask` is accepted for this task while
    /// [`AgentExecutor::execute`] runs. The executor should then stop soon
    /// and yield nothing more. Never fired in the context
    /// [`AgentExecutor::cancel`] gets.
    pub cancel: CancellationToken,
}

impl ExecutorContext {
    /// A context for `task_id` in `context_id`, with no message, artifact
    /// updates, stored task, metadata, user, service parameters or tenant,
    /// and a fresh `cancel`.
    pub fn new(task_id: impl Into<TaskId>, context_id: impl Into<String>) -> Self {
        Self {
            message: None,
            artifact_updates: Vec::new(),
            task_id: task_id.into(),
            stored_task: None,
            context_id: context_id.into(),
            metadata: None,
            user: None,
            service_params: ServiceParams::default(),
            tenant: None,
            cancel: CancellationToken::new(),
        }
    }

    pub fn task_info(&self) -> (TaskId, String) {
        (self.task_id.clone(), self.context_id.clone())
    }
}

/// The user's business logic entry point.
///
/// Implement this trait to handle incoming messages and cancellation requests.
/// The executor returns a stream of events (status updates, artifact updates,
/// messages, or task objects).
#[async_trait::async_trait]
pub trait AgentExecutor: Send + Sync + 'static {
    /// Execute a message. Returns a stream of events.
    ///
    /// When the task is canceled meanwhile, `ctx.cancel` fires: wait on
    /// `ctx.cancel.cancelled()` alongside long calls and end the stream.
    fn execute(&self, ctx: ExecutorContext)
    -> BoxStream<'static, Result<StreamResponse, A2AError>>;

    /// Cancel an in-progress task. Returns a stream of events.
    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_executor_context_task_info() {
        let ctx = ExecutorContext::new("t1", "c1");
        let (tid, cid) = ctx.task_info();
        assert_eq!(tid, "t1");
        assert_eq!(cid, "c1");
    }

    #[test]
    fn test_executor_context_new_is_empty_and_not_canceled() {
        let ctx = ExecutorContext::new("t1", "c1");
        assert!(ctx.message.is_none());
        assert!(ctx.artifact_updates.is_empty());
        assert!(ctx.stored_task.is_none());
        assert!(ctx.metadata.is_none());
        assert!(ctx.user.is_none());
        assert!(ctx.service_params.is_empty());
        assert!(ctx.tenant.is_none());
        assert!(!ctx.cancel.is_cancelled());
    }
}
