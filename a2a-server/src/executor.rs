// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use a2a::*;
use futures::stream::BoxStream;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::Notify;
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
    /// The A2A version the request was made with.
    pub version: A2AVersion,
    /// Input delivered live to this turn (A2A 1.1), the messages and
    /// artifact updates the agent accepted with [`Delivery::Live`]. Each is
    /// already saved. What the turn has not read when it ends starts the next
    /// turn: the first of those inputs is that run's `message` and
    /// `artifact_updates`, and the rest, with any accepted for
    /// [`Delivery::NextTurn`], arrive here in the order saved. Empty for an
    /// executor that accepts none.
    ///
    /// A [`StreamResponse::Task`] the executor yields replaces the task's
    /// `history`, as for a 1.0 server, so one that yields whole tasks while it
    /// reads input puts that input in its own history. The saved input stays
    /// in the task's `timeline` either way.
    pub inputs: InputReceiver,
}

impl ExecutorContext {
    /// A context for `task_id` in `context_id`, with no message, artifact
    /// updates, stored task, metadata, user, service parameters or tenant,
    /// a fresh `cancel`, version 1.0 and no live input.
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
            version: A2AVersion::V1_0,
            inputs: input_channel().1,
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

    /// Decides whether to take `input`, a message or an artifact update the
    /// client sent to an existing task, and how it reaches the executor. The
    /// spec leaves three decisions to the agent: to decline a single request
    /// and keep working, to take input while working, and whether the client
    /// may update an artifact the agent wrote.
    ///
    /// Called for each input of a request, on arrival, under the task's
    /// admission lock and before the input is saved. A [`Admission::Decline`]
    /// saves nothing and is the error of the call. It must be quick and do
    /// no I/O: share what it needs with `execute` through an `Arc`. It must be
    /// a pure decision. It may be called again for the same input, when the
    /// turn it was judged against ends before the input is saved, and an input
    /// it accepts is still declined if a later input of the request is, so
    /// record what was accepted in `execute`, when it arrives.
    ///
    /// The default is the behaviour without it: any input to a task that works
    /// is declined as in progress, an update to an artifact the agent wrote
    /// is declined with `InvalidParamsError`, and any other input is accepted
    /// for the next turn. A 1.0 caller's message to a task that works is
    /// declined the same way without asking this method.
    fn admit(&self, input: &InputView<'_>) -> Admission {
        default_admission(input)
    }
}

/// The decision [`AgentExecutor::admit`] makes by default, for an executor
/// that overrides it to decide some inputs and leave the rest.
pub fn default_admission(input: &InputView<'_>) -> Admission {
    if input.turn_running() {
        let task_id = &input.task().id;
        return Admission::Decline(A2AError::invalid_request(format!(
            "task execution is already in progress: {task_id}"
        )));
    }
    match input.artifact_update() {
        Some(update) if input.crosses_roles() => {
            let id = &update.artifact.artifact_id;
            Admission::Decline(A2AError::invalid_params(format!(
                "artifact {id} was written by the agent, which does not let the client update it"
            )))
        }
        _ => Admission::Accept(Delivery::NextTurn),
    }
}

/// What the agent decided about an input: see [`AgentExecutor::admit`].
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum Admission {
    /// Take the input and deliver it as given.
    Accept(Delivery),
    /// Refuse it with this error. The task is not changed.
    Decline(A2AError),
}

impl Admission {
    /// Declines with `code`, one of [`error_code`](a2a::error_code), and
    /// `message`.
    pub fn decline(code: i32, message: impl Into<String>) -> Self {
        Admission::Decline(A2AError::new(code, message))
    }
}

/// How an accepted input reaches the executor. The input is saved first in
/// either case, so the task's record follows the order inputs arrived in.
///
/// A request's inputs are delivered together: live only if each was accepted
/// live.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// To the turn that runs now, on [`ExecutorContext::inputs`]. With no
    /// turn running there is nothing to deliver to, and the input starts one,
    /// as [`Delivery::NextTurn`] does.
    Live,
    /// To the next turn. With no turn running, that is the one the input
    /// starts, with the input as its message and artifact updates. While one
    /// runs, the next starts when it ends, with the inputs in the order they
    /// were saved, unless that turn leaves the task terminal, is canceled or
    /// fails.
    NextTurn,
}

/// What [`AgentExecutor::admit`] looks at: an input, and the task it is for.
///
/// One view is one message, or one artifact update. The task is the
/// snapshot read when the input arrived: a turn that runs may have changed
/// it since.
#[derive(Debug, Clone)]
pub struct InputView<'a> {
    task: &'a Task,
    turn_running: bool,
    input: Viewed<'a>,
}

#[derive(Debug, Clone, Copy)]
enum Viewed<'a> {
    Message(&'a Message),
    ArtifactUpdate(&'a TaskArtifactUpdateEvent),
}

impl<'a> InputView<'a> {
    /// A view of `message`, sent to `task`.
    pub fn of_message(task: &'a Task, turn_running: bool, message: &'a Message) -> Self {
        Self {
            task,
            turn_running,
            input: Viewed::Message(message),
        }
    }

    /// A view of `update`, an artifact update the client sent to `task`.
    pub fn of_artifact_update(
        task: &'a Task,
        turn_running: bool,
        update: &'a TaskArtifactUpdateEvent,
    ) -> Self {
        Self {
            task,
            turn_running,
            input: Viewed::ArtifactUpdate(update),
        }
    }

    /// The task as it was when the input arrived.
    pub fn task(&self) -> &'a Task {
        self.task
    }

    /// Whether an execution of the task is running: a message that is
    /// accepted for [`Delivery::Live`] then reaches it.
    pub fn turn_running(&self) -> bool {
        self.turn_running
    }

    /// The message, if the input is one.
    pub fn message(&self) -> Option<&'a Message> {
        match self.input {
            Viewed::Message(message) => Some(message),
            Viewed::ArtifactUpdate(_) => None,
        }
    }

    /// The artifact update, if the input is one.
    pub fn artifact_update(&self) -> Option<&'a TaskArtifactUpdateEvent> {
        match self.input {
            Viewed::Message(_) => None,
            Viewed::ArtifactUpdate(update) => Some(update),
        }
    }

    /// The artifact the update names, if the task has it.
    pub fn existing_artifact(&self) -> Option<&'a Artifact> {
        let id = &self.artifact_update()?.artifact.artifact_id;
        let mut artifacts = self.task.artifacts.iter().flatten();
        artifacts.find(|artifact| artifact.artifact_id == *id)
    }

    /// The role recorded on the artifact the update names: who created it.
    /// One saved before A2A 1.1 has none recorded, and is the agent's.
    pub fn existing_role(&self) -> Option<Role> {
        let artifact = self.existing_artifact()?;
        Some(artifact.role.clone().unwrap_or(Role::Agent))
    }

    /// Whether the input is an update to an artifact the agent wrote, which
    /// is the agent's to allow.
    pub fn crosses_roles(&self) -> bool {
        self.existing_role().is_some_and(|role| role != Role::User)
    }
}

/// What one request sent, saved and delivered to the executor: a message,
/// artifact updates, or both, as [`ExecutorContext`] has them for a turn the
/// request starts.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct Input {
    /// The message, if the request had one.
    pub message: Option<Message>,
    /// The artifact updates, bound to the task.
    pub artifact_updates: Vec<TaskArtifactUpdateEvent>,
    /// The task's generation once the input was saved.
    pub generation: Option<i64>,
    /// The request's metadata.
    pub metadata: Option<HashMap<String, Value>>,
    /// The request's service parameters.
    pub service_params: ServiceParams,
    /// The request's tenant.
    pub tenant: Option<String>,
    /// The A2A version of the request.
    pub version: A2AVersion,
    /// The request the handler took it from, whose response follows it.
    pub(crate) origin: u64,
}

impl Input {
    /// An input of `message` alone, from a 1.1 caller.
    pub fn new(message: Message) -> Self {
        Self {
            message: Some(message),
            artifact_updates: Vec::new(),
            generation: None,
            metadata: None,
            service_params: ServiceParams::default(),
            tenant: None,
            version: A2AVersion::V1_1,
            origin: 0,
        }
    }
}

#[derive(Default)]
struct InboxState {
    unread: VecDeque<Input>,
    closed: bool,
}

#[derive(Default)]
struct Inbox {
    state: Mutex<InboxState>,
    wake: Notify,
}

impl Inbox {
    fn lock(&self) -> MutexGuard<'_, InboxState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The sending end of a turn's live input. The handler holds it for the turn
/// and sends what the agent accepted live; it also builds a context to test
/// an executor with. Dropping it closes the input: the receiver reads what is
/// unread, then ends.
pub struct InputSender {
    inbox: Arc<Inbox>,
}

/// The receiving end of a turn's live input: [`ExecutorContext::inputs`].
///
/// ```
/// # use a2a_server::executor::input_channel;
/// # use a2a_server::Input;
/// # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
/// let (sender, mut inputs) = input_channel();
/// sender.send(Input::new(a2a::Message::new(a2a::Role::User, vec![a2a::Part::text("hi")])));
/// assert!(inputs.recv().await.is_some());
/// drop(sender);
/// assert!(inputs.recv().await.is_none());
/// # });
/// ```
pub struct InputReceiver {
    inbox: Arc<Inbox>,
}

/// A live input channel: what the sender sends, the receiver reads, in order.
pub fn input_channel() -> (InputSender, InputReceiver) {
    let inbox = Arc::new(Inbox::default());
    let sender = InputSender {
        inbox: Arc::clone(&inbox),
    };
    (sender, InputReceiver { inbox })
}

impl InputSender {
    /// Queues `input` for the receiver. False if the input is closed.
    pub fn send(&self, input: Input) -> bool {
        let mut state = self.inbox.lock();
        if state.closed {
            return false;
        }
        state.unread.push_back(input);
        // One receiver: a permit is kept if it is not waiting yet.
        self.inbox.wake.notify_one();
        true
    }

    /// The requests the receiver has not read the input of.
    pub(crate) fn unread_origins(&self) -> Vec<u64> {
        let state = self.inbox.lock();
        state.unread.iter().map(|input| input.origin).collect()
    }

    /// Closes the input, and returns what the receiver has not read. It reads
    /// nothing more, and ends.
    pub fn close(&self) -> Vec<Input> {
        let mut state = self.inbox.lock();
        state.closed = true;
        self.inbox.wake.notify_one();
        state.unread.drain(..).collect()
    }
}

impl Drop for InputSender {
    fn drop(&mut self) {
        self.inbox.lock().closed = true;
        self.inbox.wake.notify_one();
    }
}

impl InputReceiver {
    /// The next input, waiting for one. `None` once the input is closed and
    /// everything sent has been read: the turn is over.
    pub async fn recv(&mut self) -> Option<Input> {
        loop {
            {
                let mut state = self.inbox.lock();
                if let Some(input) = state.unread.pop_front() {
                    return Some(input);
                }
                if state.closed {
                    return None;
                }
            }
            self.inbox.wake.notified().await;
        }
    }

    /// The next input if one is unread, without waiting.
    pub fn try_recv(&mut self) -> Option<Input> {
        self.inbox.lock().unread.pop_front()
    }
}

impl Default for InputReceiver {
    /// A receiver that is closed with nothing to read.
    fn default() -> Self {
        input_channel().1
    }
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

    fn text(input: Option<Input>) -> Option<String> {
        let message = input?.message?;
        message.text().map(str::to_owned)
    }

    fn said(text: &str) -> Input {
        Input::new(Message::new(Role::User, vec![Part::text(text)]))
    }

    #[tokio::test]
    async fn test_inputs_are_read_in_the_order_sent_and_wait_for_the_next() {
        let (sender, mut inputs) = input_channel();
        assert!(sender.send(said("a")));
        assert!(sender.send(said("b")));
        assert_eq!(text(inputs.recv().await).as_deref(), Some("a"));
        assert_eq!(text(inputs.try_recv()).as_deref(), Some("b"));
        assert!(inputs.try_recv().is_none());

        // A reader that waits is woken by a send.
        let waiting = tokio::spawn(async move { text(inputs.recv().await) });
        tokio::task::yield_now().await;
        sender.send(said("c"));
        assert_eq!(waiting.await.unwrap().as_deref(), Some("c"));
    }

    #[tokio::test]
    async fn test_closing_returns_what_is_unread_and_ends_the_reader() {
        let (sender, mut inputs) = input_channel();
        sender.send(said("a"));
        sender.send(said("b"));
        assert_eq!(text(inputs.try_recv()).as_deref(), Some("a"));
        let unread = sender.close();
        assert_eq!(unread.len(), 1);
        assert!(!sender.send(said("c")), "a closed input takes no more");
        assert!(inputs.recv().await.is_none());
    }

    #[tokio::test]
    async fn test_a_dropped_sender_ends_the_reader_after_what_was_sent() {
        let (sender, mut inputs) = input_channel();
        sender.send(said("a"));
        drop(sender);
        assert_eq!(text(inputs.recv().await).as_deref(), Some("a"));
        assert!(inputs.recv().await.is_none());
        assert!(InputReceiver::default().recv().await.is_none());
    }

    fn task_with(artifacts: Vec<Artifact>) -> Task {
        Task::new("t", "c", TaskStatus::new(TaskState::Working)).with_artifacts(artifacts)
    }

    fn update(id: &str) -> TaskArtifactUpdateEvent {
        TaskArtifactUpdateEvent::new("t", "c", Artifact::new(id, vec![Part::text("x")]))
    }

    // Which artifact updates cross roles: only those to an artifact the agent
    // wrote, one with no role recorded (from before 1.1) included.
    #[test]
    fn test_an_update_crosses_roles_when_the_artifact_is_the_agents() {
        let mut theirs = Artifact::new("theirs", vec![]);
        theirs.role = Some(Role::User);
        let mut mine = Artifact::new("mine", vec![]);
        mine.role = Some(Role::Agent);
        let legacy = Artifact::new("legacy", vec![]);
        let task = task_with(vec![theirs, mine, legacy]);
        let crosses = |id: &str| {
            let update = update(id);
            let view = InputView::of_artifact_update(&task, false, &update);
            (view.existing_role(), view.crosses_roles())
        };
        assert_eq!(crosses("theirs"), (Some(Role::User), false));
        assert_eq!(crosses("mine"), (Some(Role::Agent), true));
        assert_eq!(crosses("legacy"), (Some(Role::Agent), true));
        assert_eq!(crosses("new"), (None, false));

        let message = Message::new(Role::User, vec![Part::text("hi")]);
        let view = InputView::of_message(&task, true, &message);
        assert!(view.turn_running() && view.artifact_update().is_none());
        assert_eq!(view.message(), Some(&message));
        assert!(!view.crosses_roles() && view.existing_artifact().is_none());
    }

    #[test]
    fn test_the_default_decides_as_a_server_without_admit_does() {
        let mut mine = Artifact::new("mine", vec![]);
        mine.role = Some(Role::Agent);
        let task = task_with(vec![mine]);
        let message = Message::new(Role::User, vec![Part::text("hi")]);
        let (own, theirs) = (update("new"), update("mine"));
        let decide = |view: InputView<'_>| default_admission(&view);

        let idle = decide(InputView::of_message(&task, false, &message));
        assert!(
            matches!(idle, Admission::Accept(Delivery::NextTurn)),
            "{idle:?}"
        );
        let busy = decide(InputView::of_message(&task, true, &message));
        let Admission::Decline(busy) = busy else {
            panic!("{busy:?}")
        };
        assert_eq!(busy.code, a2a::error_code::INVALID_REQUEST);
        assert_eq!(busy.message, "task execution is already in progress: t");

        let own = decide(InputView::of_artifact_update(&task, false, &own));
        assert!(
            matches!(own, Admission::Accept(Delivery::NextTurn)),
            "{own:?}"
        );
        let crossing = decide(InputView::of_artifact_update(&task, false, &theirs));
        let Admission::Decline(crossing) = crossing else {
            panic!("{crossing:?}")
        };
        assert_eq!(crossing.code, a2a::error_code::INVALID_PARAMS);
        // A turn that runs is refused first, as before.
        let both = decide(InputView::of_artifact_update(&task, true, &theirs));
        let Admission::Decline(both) = both else {
            panic!("{both:?}")
        };
        assert_eq!(both.code, a2a::error_code::INVALID_REQUEST);
    }

    #[tokio::test]
    async fn test_a_new_context_takes_no_live_input() {
        let mut ctx = ExecutorContext::new("t1", "c1");
        assert_eq!(ctx.version, A2AVersion::V1_0);
        assert!(ctx.inputs.recv().await.is_none());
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
