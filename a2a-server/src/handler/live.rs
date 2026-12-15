// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Live messaging (A2A 1.1, §3.1.12): one exchange, bound to one task.
//!
//! The downlink is a subscription to the task. A request after the first
//! goes in through [`DefaultRequestHandler::live_input`], and one the agent
//! declines comes back as a `StreamError` on the downlink of its caller
//! alone: it is queued in the exchange, never on the task's channel, so no
//! other stream and no webhook sees it, and it changes nothing in the task.
//!
//! Three tasks serve an exchange. The caller reads the downlink. A pump
//! drains the task's events into the outbox, so a reader that is slow does
//! not lag the task's channel. `serve` reads the uplink, and waits for room
//! in the outbox before it applies a request, so a caller that sends faster
//! than it reads is slowed down instead of cut off.

use std::panic::AssertUnwindSafe;

use futures::FutureExt;

use super::*;

/// How many rejections wait for the caller to read them. The next is
/// answered `RESOURCE_EXHAUSTED`, and those after it are dropped.
const REJECTION_CAPACITY: usize = 16;

/// How many events wait for the caller to read them.
const OUTBOX_CAPACITY: usize = 64;

/// The room a request waits for in the outbox before it is applied: what the
/// events it causes need.
const OUTBOX_HEADROOM: usize = 16;

type Item = Result<StreamResponse, A2AError>;
type Uplink = BoxStream<'static, Result<StreamRequest, A2AError>>;
type Downlink = BoxStream<'static, Item>;

/// What the first request of an exchange binds it to.
pub(super) struct Bound {
    pub(super) task_id: TaskId,
    /// The task's events, from the request on.
    pub(super) events: Downlink,
    /// Whether the first of them is the task, as §3.1.12 has the downlink
    /// open. The requests after the first wait for it to be read.
    pub(super) opens_with_task: bool,
}

/// How a first request that cannot open the exchange is answered: a failure
/// of the whole call, which a binding reports as it reports any other
/// (§5.9); or a `StreamError`, after which the call ends. A binding with no
/// stream to put it on, such as one answering a single HTTP request, answers
/// the second with a response of its own.
pub(super) enum Refusal {
    Call(A2AError),
    Stream(Box<StreamError>),
}

/// Classifies the `error` that refused the first request, which names the
/// task `task_id` and carries the message `reference`. Only what is wrong
/// with the call itself fails it: a task that does not exist, an operation or
/// a version the server does not serve. The agent declining the request, or
/// the task refusing it, is the request's own: a `StreamError`.
pub(super) fn refusal(
    task_id: Option<&str>,
    reference: Option<String>,
    error: A2AError,
) -> Refusal {
    use a2a::error_code::*;
    match error.code {
        TASK_NOT_FOUND | UNSUPPORTED_OPERATION | VERSION_NOT_SUPPORTED | METHOD_NOT_FOUND => {
            Refusal::Call(error)
        }
        _ => Refusal::Stream(Box::new(rejection(task_id, reference, error))),
    }
}

/// An exchange: its caller, and the rejections and events the caller has yet
/// to read.
struct LiveExchange {
    ctx: CallContext,
    /// The task, once a first request has bound the exchange.
    task_id: Option<TaskId>,
    rejections: mpsc::Sender<StreamError>,
    /// Whether the queue's overflow was answered: until the caller has read
    /// the queue empty, rejections are dropped.
    answered_overflow: bool,
    /// Where the downlink's events go: to the pump, once bound.
    outbox: Option<mpsc::Sender<Item>>,
    /// The outbox as the pump holds it, which a request waits for room in.
    pace: Option<mpsc::WeakSender<Item>>,
    /// Fires when the downlink has yielded its first event.
    opened: Option<oneshot::Receiver<()>>,
}

impl LiveExchange {
    fn new(ctx: &CallContext) -> (Self, Downlink) {
        // One more than `REJECTION_CAPACITY`, kept for the marker.
        let (rejections, queue) = mpsc::channel(REJECTION_CAPACITY + 1);
        let (outbox, events) = mpsc::channel(OUTBOX_CAPACITY);
        let (opens, opened) = oneshot::channel();
        let exchange = LiveExchange {
            ctx: ctx.clone(),
            task_id: None,
            rejections,
            answered_overflow: false,
            outbox: Some(outbox),
            pace: None,
            opened: Some(opened),
        };
        (exchange, downlink(events, queue, opens))
    }

    /// Binds the exchange to `bound`, whose events the downlink carries
    /// from now on.
    fn bind(&mut self, bound: Bound) {
        let outbox = self.outbox.take().expect("an exchange is bound once");
        self.pace = Some(outbox.downgrade());
        self.task_id = Some(bound.task_id);
        if !bound.opens_with_task {
            self.opened = None;
        }
        tokio::spawn(pump(bound.events, outbox));
    }

    /// Queues `error` for the caller, without waiting for it to read.
    fn reject(&mut self, error: StreamError) {
        if self.rejections.capacity() == self.rejections.max_capacity() {
            self.answered_overflow = false;
        }
        if self.answered_overflow {
            return;
        }
        let error = if self.rejections.capacity() == 1 {
            self.answered_overflow = true;
            let marker = StreamError::new("RESOURCE_EXHAUSTED")
                .with_message("rejections are waiting to be read; the ones after this are dropped");
            match &self.task_id {
                Some(task_id) => marker.with_task_id(task_id.clone()),
                None => marker,
            }
        } else {
            error
        };
        let _ = self.rejections.try_send(error);
    }

    /// Rejects a first request that cannot bind the exchange: one that could
    /// not be read, or of a kind this server does not know.
    fn reject_unbound(&mut self, request: Result<StreamRequest, A2AError>) {
        let error = match request {
            Ok(_) => A2AError::invalid_params("unrecognised stream request kind"),
            Err(error) => error,
        };
        self.reject(rejection(None, None, error));
    }

    /// Serves the exchange, and ends the downlink with an error if it stops
    /// on a panic: the caller would otherwise read on, and none of its
    /// requests would be applied.
    async fn run(mut self, handler: DefaultRequestHandler, uplink: Uplink) {
        let served = AssertUnwindSafe(self.serve(handler, uplink))
            .catch_unwind()
            .await;
        if served.is_err() {
            let error = crate::sanitized_internal_error("a live exchange stopped on a panic");
            let outbox = self.outbox.clone();
            let outbox = outbox.or_else(|| self.pace.as_ref()?.upgrade());
            if let Some(outbox) = outbox {
                let _ = outbox.send(Err(error)).await;
            }
        }
    }

    /// Reads the uplink until it ends or the downlink goes. An exchange not
    /// yet bound waits for a request that binds it, and answers the others
    /// as it goes. A bound one waits for its downlink to open, then applies
    /// each request in turn.
    async fn serve(&mut self, handler: DefaultRequestHandler, mut uplink: Uplink) {
        while self.task_id.is_none() {
            match self.read(&mut uplink).await {
                None => return,
                Some(Ok(request)) if binds(&request) => {
                    match handler.open_live(&self.ctx, request).await {
                        Ok(bound) => self.bind(bound),
                        // The call ends with the error the opening failed with.
                        Err(Refusal::Call(error)) => {
                            if let Some(outbox) = &self.outbox {
                                let _ = outbox.send(Err(error)).await;
                            }
                            return;
                        }
                        // Or with the rejection, which the caller reads first.
                        Err(Refusal::Stream(error)) => {
                            self.reject(*error);
                            return;
                        }
                    }
                }
                Some(other) => self.reject_unbound(other),
            }
        }
        // The task exists once its downlink has opened: a request before
        // that would find none to go to.
        if let Some(opened) = self.opened.take() {
            tokio::select! {
                biased;
                _ = self.rejections.closed() => return,
                opened = opened => if opened.is_err() { return },
            }
        }
        let Some(task_id) = self.task_id.clone() else {
            return;
        };
        while self.room().await {
            match self.read(&mut uplink).await {
                None => return,
                Some(Ok(request)) => {
                    let reference = request_reference(&request);
                    let input = handler.live_input(&self.ctx, &task_id, request).await;
                    if let Err(error) = input {
                        self.reject(rejection(Some(&task_id), reference, error));
                    }
                }
                Some(Err(error)) => self.reject(rejection(Some(&task_id), None, error)),
            }
        }
    }

    /// The next request, or `None` when the uplink ends or the downlink is
    /// gone: a caller that left has no more work started for it.
    async fn read(&self, uplink: &mut Uplink) -> Option<Result<StreamRequest, A2AError>> {
        tokio::select! {
            biased;
            _ = self.rejections.closed() => None,
            request = uplink.next() => request,
        }
    }

    /// Waits for room in the outbox for what a request brings. False if the
    /// downlink is gone or has ended.
    async fn room(&self) -> bool {
        let Some(outbox) = self.pace.as_ref().and_then(mpsc::WeakSender::upgrade) else {
            return false;
        };
        tokio::select! {
            biased;
            _ = self.rejections.closed() => false,
            room = outbox.reserve_many(OUTBOX_HEADROOM) => room.is_ok(),
        }
    }
}

/// Moves the task's `events` to the `outbox`, as fast as the caller lets it.
async fn pump(mut events: Downlink, outbox: mpsc::Sender<Item>) {
    loop {
        let item = tokio::select! {
            _ = outbox.closed() => return,
            item = events.next() => item,
        };
        let Some(item) = item else { return };
        if outbox.send(item).await.is_err() {
            return;
        }
    }
}

/// Whether a request can bind an exchange to a task.
fn binds(request: &StreamRequest) -> bool {
    matches!(
        request.payload,
        StreamRequestPayload::Request(_) | StreamRequestPayload::Subscribe(_)
    )
}

impl DefaultRequestHandler {
    /// The exchange of a `SendLiveMessage` call: see
    /// [`RequestHandler::send_live`].
    pub(super) async fn live(
        &self,
        ctx: &CallContext,
        mut uplink: Uplink,
    ) -> Result<Downlink, A2AError> {
        // Refuse once the caller has written: a status that comes first
        // reaches a gRPC peer as a reset stream.
        let first = uplink.next().await;
        self.guard_live(ctx)?;
        // An uplink that ends before any request leaves nothing to serve.
        let Some(first) = first else {
            return Ok(stream::empty().boxed());
        };
        let (mut exchange, downlink) = LiveExchange::new(ctx);
        match first {
            Ok(request) if binds(&request) => match self.open_live(ctx, request).await {
                Ok(bound) => exchange.bind(bound),
                Err(Refusal::Call(error)) => return Err(error),
                // The call has the rejection to read, and then ends.
                Err(Refusal::Stream(error)) => {
                    exchange.reject(*error);
                    return Ok(downlink);
                }
            },
            other => exchange.reject_unbound(other),
        }
        tokio::spawn(exchange.run(self.clone(), uplink));
        Ok(downlink)
    }

    /// What every request of a live exchange needs of the call: a caller at
    /// 1.1, and an agent that streams. A 1.0 caller is refused before
    /// anything happens: a live exchange has no 1.0 form.
    fn guard_live(&self, ctx: &CallContext) -> Result<(), A2AError> {
        if !compat::serves_live_messages(ctx.version) {
            let called = ctx.version.as_str();
            return Err(A2AError::new(
                a2a::error_code::VERSION_NOT_SUPPORTED,
                format!("SendLiveMessage needs A2A 1.1, but this call is {called}"),
            ));
        }
        self.require_streaming()
    }

    /// Opens an exchange with its first request: the task it binds, and the
    /// downlink. A `request` is committed first, so the downlink opens with
    /// a snapshot that covers it (§3.1.12); a `subscribe` opens with the task
    /// as stored, or, when it resumes, with the events it missed.
    ///
    /// The error says what the refusal does to the call: see [`Refusal`].
    pub(super) async fn open_live(
        &self,
        ctx: &CallContext,
        first: StreamRequest,
    ) -> Result<Bound, Refusal> {
        let StreamRequest {
            tenant, payload, ..
        } = first;
        let named = match &payload {
            StreamRequestPayload::Request(req) => user_artifacts::task_id(req).map(str::to_owned),
            StreamRequestPayload::Subscribe(req) => Some(req.id.clone()),
            _ => None,
        };
        let reference = payload_reference(&payload);
        let refused = |error| refusal(named.as_deref(), reference.clone(), error);
        // A caller that may not use the task, or the server, fails the call.
        self.guard_live(ctx).map_err(Refusal::Call)?;
        self.authorize(&ctx.service_params, named.as_deref())
            .map_err(Refusal::Call)?;
        match payload {
            StreamRequestPayload::Request(mut req) => {
                req.tenant = req.tenant.or(tenant);
                let (task_id, events) =
                    self.stream_message(ctx, req, true).await.map_err(refused)?;
                Ok(Bound {
                    task_id,
                    events,
                    opens_with_task: true,
                })
            }
            StreamRequestPayload::Subscribe(mut req) => {
                req.tenant = req.tenant.or(tenant);
                let task_id = req.id.clone();
                let (events, opens_with_task) =
                    self.subscribe_events(ctx, req).await.map_err(refused)?;
                Ok(Bound {
                    task_id,
                    events,
                    opens_with_task,
                })
            }
            _ => {
                let error = A2AError::invalid_params(
                    "the first request of a stream is of a kind this server does not know",
                );
                Err(refused(error))
            }
        }
    }

    /// A request after the first, to the task `task_id` the exchange is bound
    /// to. Accepted, it answers with the task as saved with it, and its
    /// events follow on the downlink. Declined, it changes nothing, and the
    /// error is what the exchange answers its caller with (see
    /// [`rejection`]). Its configuration applies to it alone.
    ///
    /// It guards itself as a call does, with the version, streaming and
    /// authorization checks, so a binding that carries its requests one by
    /// one, as #660 does, may call it as it is. It then becomes a
    /// `RequestHandler` method, which a handler that wraps another forwards
    /// as it forwards `send_live`.
    pub(super) async fn live_input(
        &self,
        ctx: &CallContext,
        task_id: &str,
        request: StreamRequest,
    ) -> Result<Task, A2AError> {
        self.guard_live(ctx)?;
        let StreamRequest {
            tenant, payload, ..
        } = request;
        let mut req = match payload {
            StreamRequestPayload::Request(req) => req,
            StreamRequestPayload::Subscribe(_) => {
                return Err(A2AError::invalid_params(
                    "subscribe is only valid as the first request of a stream",
                ));
            }
            _ => return Err(A2AError::invalid_params("unrecognised stream request kind")),
        };
        req.tenant = req.tenant.or(tenant);
        bind_to_task(&mut req, task_id)?;
        let history_length = req.configuration.as_ref().and_then(|c| c.history_length);
        let view = req.configuration.as_ref().and_then(|c| c.task_view);
        let view = compat::task_view(view, ctx.version);
        self.authorize(&ctx.service_params, Some(task_id))?;
        // The events reach the caller on the downlink, which follows the task.
        let (_, mut task, _) = self
            .start_execution(ctx, req, false, ClosePolicy::Terminal, false)
            .await?;
        apply_history_length(&mut task, history_length);
        compat::apply_view(&mut task, view);
        Ok(task)
    }
}

/// The downlink: the exchange's `rejections`, which go first, and the task's
/// events from the `outbox`. It ends with the events, and after an error. The
/// first event tells the exchange that it has opened, which is when the task
/// exists for the requests after the first.
fn downlink(
    events: mpsc::Receiver<Item>,
    rejections: mpsc::Receiver<StreamError>,
    opens: oneshot::Sender<()>,
) -> Downlink {
    let state = (events, rejections, Some(opens), false);
    stream::unfold(
        state,
        |(mut events, mut rejections, mut opens, ended)| async move {
            if ended {
                return None;
            }
            let item = tokio::select! {
                biased;
                Some(error) = rejections.recv() => Ok(StreamResponse::Error(error)),
                item = events.recv() => {
                    let item = item?;
                    if let Some(opens) = opens.take() {
                        let _ = opens.send(());
                    }
                    item
                }
            };
            let ended = item.is_err();
            Some((item, (events, rejections, opens, ended)))
        },
    )
    .boxed()
}

/// Binds `req` to the exchange's task: ids it leaves out are the task's, and
/// ids of another task are refused.
fn bind_to_task(req: &mut SendMessageRequest, task_id: &str) -> Result<(), A2AError> {
    let other = |named: &str| {
        A2AError::invalid_params(format!(
            "the stream is bound to task {task_id}, not {named}"
        ))
    };
    if let Some(message) = &mut req.message {
        match message.task_id.as_deref() {
            None | Some("") => message.task_id = Some(task_id.to_owned()),
            Some(named) if named != task_id => return Err(other(named)),
            Some(_) => {}
        }
    }
    for update in req.artifact_updates.iter_mut().flatten() {
        if update.task_id.is_empty() {
            update.task_id = task_id.to_owned();
        } else if update.task_id != task_id {
            return Err(other(&update.task_id));
        }
    }
    Ok(())
}

/// What a `StreamError` names of `request`.
fn request_reference(request: &StreamRequest) -> Option<String> {
    payload_reference(&request.payload)
}

fn payload_reference(payload: &StreamRequestPayload) -> Option<String> {
    match payload {
        StreamRequestPayload::Request(req) => reference_id(req),
        _ => None,
    }
}

/// What a `StreamError` names of its request: the message's id, else the
/// first artifact update's artifact.
fn reference_id(req: &SendMessageRequest) -> Option<String> {
    let message = req.message.as_ref().map(|message| &message.message_id);
    let artifact = req
        .artifact_updates
        .iter()
        .flatten()
        .map(|update| &update.artifact.artifact_id)
        .next();
    message.or(artifact).filter(|id| !id.is_empty()).cloned()
}

/// `error` as a `StreamError` for the request `reference` names, on the task
/// `task_id` if the exchange is bound to one. Its code is the
/// `google.rpc.Code` of the unary error, as the gRPC binding maps it.
pub(super) fn rejection(
    task_id: Option<&str>,
    reference: Option<String>,
    error: A2AError,
) -> StreamError {
    use a2a::error_code::*;
    let code = match error.code {
        TASK_NOT_FOUND => "NOT_FOUND",
        TASK_NOT_CANCELABLE
        | PUSH_NOTIFICATION_NOT_SUPPORTED
        | UNSUPPORTED_OPERATION
        | EXTENDED_CARD_NOT_CONFIGURED
        | EXTENSION_SUPPORT_REQUIRED
        | VERSION_NOT_SUPPORTED => "FAILED_PRECONDITION",
        CONTENT_TYPE_NOT_SUPPORTED | PARSE_ERROR | INVALID_REQUEST | INVALID_PARAMS => {
            "INVALID_ARGUMENT"
        }
        INVALID_AGENT_RESPONSE | INTERNAL_ERROR => "INTERNAL",
        TASK_GENERATION_MISMATCH => "ABORTED",
        METHOD_NOT_FOUND => "UNIMPLEMENTED",
        _ => "UNKNOWN",
    };
    let mut rejection = StreamError::new(code).with_message(error.message);
    if let Some(task_id) = task_id {
        rejection = rejection.with_task_id(task_id);
    }
    if let Some(reference) = reference {
        rejection = rejection.with_reference_id(reference);
    }
    rejection
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_store::InMemoryTaskStore;

    /// Works, and takes every input live.
    struct Idle;

    impl crate::AgentExecutor for Idle {
        fn execute(&self, ctx: crate::ExecutorContext) -> Downlink {
            let status = TaskStatus::new(TaskState::Working);
            let update = TaskStatusUpdateEvent::new(ctx.task_id, ctx.context_id, status);
            let working = Ok(StreamResponse::StatusUpdate(update));
            stream::iter([working]).chain(stream::pending()).boxed()
        }

        fn cancel(&self, _: crate::ExecutorContext) -> Downlink {
            stream::empty().boxed()
        }

        fn admit(&self, _: &InputView<'_>) -> Admission {
            Admission::Accept(Delivery::Live)
        }
    }

    fn v1_1() -> CallContext {
        CallContext::default().with_version(A2AVersion::V1_1)
    }

    fn user(text: &str) -> Message {
        Message::new(Role::User, vec![Part::text(text)])
    }

    /// A handler whose agent declares `streaming`, and a task it works on.
    async fn handler_with_task(streaming: bool) -> (DefaultRequestHandler, Task) {
        let mut capabilities = AgentCapabilities::default();
        capabilities.streaming = Some(streaming);
        let handler = DefaultRequestHandler::new(Idle, InMemoryTaskStore::new())
            .with_capabilities(capabilities);
        let started = SendMessageConfiguration::default().with_return_immediately(true);
        let request = SendMessageRequest::new(user("start")).with_configuration(started);
        let answer = handler.send_message(&v1_1(), request).await.unwrap();
        let SendMessageResponse::Task(task) = answer else {
            panic!("not a task");
        };
        (handler, task)
    }

    fn say(text: &str, configuration: SendMessageConfiguration) -> StreamRequest {
        let request = SendMessageRequest::new(user(text)).with_configuration(configuration);
        StreamRequest::new(StreamRequestPayload::Request(request))
    }

    /// `live_input` guards itself, so a binding that calls it request by
    /// request needs no guards of its own: a 1.0 caller, and an agent that
    /// declares no streaming, are refused, and the task is left as it was.
    #[tokio::test]
    async fn live_input_refuses_what_a_live_exchange_refuses() {
        let (handler, task) = handler_with_task(true).await;
        let request = say("one", SendMessageConfiguration::default());
        let one_point_zero = CallContext::default();
        let refused = handler.live_input(&one_point_zero, &task.id, request).await;
        let error = refused.unwrap_err();
        assert_eq!(error.code, a2a::error_code::VERSION_NOT_SUPPORTED);

        let (handler, task) = handler_with_task(false).await;
        let request = say("two", SendMessageConfiguration::default());
        let refused = handler.live_input(&v1_1(), &task.id, request).await;
        assert_eq!(
            refused.unwrap_err().code,
            a2a::error_code::UNSUPPORTED_OPERATION
        );
        let saved = handler.task_store.get(&task.id).await.unwrap().unwrap();
        assert_eq!(saved.task.history.map(|history| history.len()), Some(1));
    }

    /// A request's own `historyLength` and `taskView` shape the task its
    /// answer carries.
    #[tokio::test]
    async fn live_input_shapes_its_answer_by_the_requests_own_configuration() {
        let (handler, task) = handler_with_task(true).await;
        let capped = SendMessageConfiguration::default().with_history_length(1);
        let answer = handler
            .live_input(&v1_1(), &task.id, say("one", capped))
            .await;
        assert_eq!(
            answer.unwrap().history.map(|history| history.len()),
            Some(1)
        );

        let summary = SendMessageConfiguration::default().with_task_view(TaskView::Summary);
        let answer = handler
            .live_input(&v1_1(), &task.id, say("two", summary))
            .await;
        assert_eq!(answer.unwrap().history, None);

        // What neither names is the task as it is.
        let plain = SendMessageConfiguration::default();
        let answer = handler
            .live_input(&v1_1(), &task.id, say("three", plain))
            .await;
        assert_eq!(
            answer.unwrap().history.map(|history| history.len()),
            Some(4)
        );
    }
}
