// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Live messaging (A2A 1.1, §3.1.12): one exchange, bound to one task.
//!
//! The downlink is a subscription to the task. A request after the first
//! goes in through [`DefaultRequestHandler::exchange_input`], and one the agent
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
/// (§5.9); or a `StreamError`, after which the call ends, or after which the
/// exchange waits for a request that can bind it. A binding with no stream to
/// put it on, such as one answering a single HTTP request, answers the last
/// two with a response of its own.
pub(super) enum Refusal {
    Call(A2AError),
    Stream(Box<StreamError>),
    /// A request that could not be read, or of a kind this server does not
    /// know, so it cannot bind the exchange.
    Unbound(Box<StreamError>),
}

/// What a request of a kind this server does not know is rejected for.
const UNKNOWN_KIND: &str = "unrecognised stream request kind";

/// What a request that cannot carry input is rejected for.
const NOT_INPUT: &str = "only a request that names its task can carry input to it";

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
    /// Asks the pump to move the events published so far to the outbox.
    settle: Option<mpsc::Sender<oneshot::Sender<()>>>,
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
            settle: None,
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
        let (settle, settles) = mpsc::channel(1);
        self.settle = Some(settle);
        tokio::spawn(pump(bound.events, outbox, settles));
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

    /// Ends the call with `error`, once the caller has read what is queued.
    /// Nothing is left to end if the downlink is over.
    async fn fail(&self, error: A2AError) {
        let outbox = self.outbox.clone();
        let outbox = outbox.or_else(|| self.pace.as_ref()?.upgrade());
        if let Some(outbox) = outbox {
            let _ = outbox.send(Err(error)).await;
        }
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
            self.fail(error).await;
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
                Some(first) => match handler.bind_exchange(&self.ctx, first).await {
                    Ok(bound) => self.bind(bound),
                    // The call ends with the error the opening failed with.
                    Err(Refusal::Call(error)) => {
                        self.fail(error).await;
                        return;
                    }
                    // Or with the rejection, which the caller reads first.
                    Err(Refusal::Stream(error)) => {
                        self.reject(*error);
                        return;
                    }
                    Err(Refusal::Unbound(error)) => self.reject(*error),
                },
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
        let task_id = self.task_id.clone().expect("the exchange is bound");
        while self.room().await {
            match self.read(&mut uplink).await {
                None => return,
                Some(Ok(request)) => {
                    let reference = request_reference(&request);
                    let input = handler.exchange_input(&self.ctx, &task_id, request).await;
                    match input {
                        Ok(_) => self.settle().await,
                        Err(error) => self.reject(rejection(Some(&task_id), reference, error)),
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

    /// Waits until the pump has moved the events a request published to the
    /// outbox, so the next request is paced by what the caller has yet to
    /// read. Otherwise a pump that falls behind lets the task's broadcast
    /// buffer overflow, which ends the downlink.
    async fn settle(&self) {
        let Some(settle) = &self.settle else { return };
        let (done, settled) = oneshot::channel();
        if settle.send(done).await.is_ok() {
            tokio::select! {
                biased;
                _ = self.rejections.closed() => {}
                _ = settled => {}
            }
        }
    }
}

/// Moves the task's `events` to the `outbox`, as fast as the caller lets it.
/// On a `settles` request it first moves what is already published.
async fn pump(
    mut events: Downlink,
    outbox: mpsc::Sender<Item>,
    mut settles: mpsc::Receiver<oneshot::Sender<()>>,
) {
    loop {
        tokio::select! {
            biased;
            _ = outbox.closed() => return,
            Some(settled) = settles.recv() => {
                while let Some(item) = events.next().now_or_never() {
                    let Some(item) = item else { return };
                    if outbox.send(item).await.is_err() {
                        return;
                    }
                }
                let _ = settled.send(());
            }
            item = events.next() => {
                let Some(item) = item else { return };
                // A send that fails is a caller that has left, which the next turn sees.
                let _ = outbox.send(item).await;
            }
        }
    }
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
        match self.bind_exchange(ctx, first).await {
            Ok(bound) => exchange.bind(bound),
            Err(Refusal::Call(error)) => return Err(error),
            // The call has the rejection to read, and then ends.
            Err(Refusal::Stream(error)) => {
                exchange.reject(*error);
                return Ok(downlink);
            }
            // The exchange waits for a request that binds it.
            Err(Refusal::Unbound(error)) => exchange.reject(*error),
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
    /// as stored, or, when it resumes, with the events it missed. A `first`
    /// that could not be read, or of a kind this server does not know, binds
    /// nothing.
    ///
    /// The error says what the refusal does to the call: see [`Refusal`].
    pub(super) async fn bind_exchange(
        &self,
        ctx: &CallContext,
        first: Result<StreamRequest, A2AError>,
    ) -> Result<Bound, Refusal> {
        match first {
            Ok(StreamRequest {
                tenant,
                payload: StreamRequestPayload::Request(mut req),
                ..
            }) => {
                req.tenant = req.tenant.or(tenant);
                let named = user_artifacts::task_id(&req).map(str::to_owned);
                let reference = reference_id(&req);
                self.may_open(ctx, named.as_deref())?;
                let opened = self.stream_message(ctx, req, true).await;
                let (task_id, events) =
                    opened.map_err(|error| refusal(named.as_deref(), reference, error))?;
                Ok(Bound {
                    task_id,
                    events,
                    opens_with_task: true,
                })
            }
            Ok(StreamRequest {
                tenant,
                payload: StreamRequestPayload::Subscribe(mut req),
                ..
            }) => {
                req.tenant = req.tenant.or(tenant);
                let task_id = req.id.clone();
                self.may_open(ctx, Some(&task_id))?;
                let opened = self.subscribe_events(ctx, req).await;
                let (events, opens_with_task) =
                    opened.map_err(|error| refusal(Some(&task_id), None, error))?;
                Ok(Bound {
                    task_id,
                    events,
                    opens_with_task,
                })
            }
            // One that could not be read, or of a kind this server does not know.
            other => {
                let error = other
                    .err()
                    .unwrap_or_else(|| A2AError::invalid_params(UNKNOWN_KIND));
                Err(Refusal::Unbound(Box::new(rejection(None, None, error))))
            }
        }
    }

    /// A caller that may not use the task `named`, or the server, fails the
    /// call.
    fn may_open(&self, ctx: &CallContext, named: Option<&str>) -> Result<(), Refusal> {
        self.admit_call(ctx, named).map_err(Refusal::Call)
    }

    fn admit_call(&self, ctx: &CallContext, named: Option<&str>) -> Result<(), A2AError> {
        self.guard_live(ctx)?;
        self.authorize(&ctx.service_params, named)
    }

    /// The downlink of an HTTP call that opens one: see
    /// [`RequestHandler::open_live`]. The events are the task's alone, as on
    /// a gRPC exchange whose caller sends nothing more.
    pub(super) async fn live_downlink(
        &self,
        ctx: &CallContext,
        first: StreamRequest,
    ) -> Result<Downlink, A2AError> {
        match self.bind_exchange(ctx, Ok(first)).await {
            Ok(bound) => Ok(bound.events),
            Err(Refusal::Call(error)) => Err(error),
            // The downlink is the rejection, which ends it.
            Err(Refusal::Stream(declined) | Refusal::Unbound(declined)) => {
                Ok(stream::iter([Ok(StreamResponse::Error(*declined))]).boxed())
            }
        }
    }

    /// The answer to an HTTP call that carries input: see
    /// [`RequestHandler::live_input`]. The task is the one the request names.
    pub(super) async fn live_answer(
        &self,
        ctx: &CallContext,
        request: Result<StreamRequest, A2AError>,
    ) -> Result<StreamResponse, A2AError> {
        let reject = |task_id, reference, error| {
            Ok(StreamResponse::Error(rejection(task_id, reference, error)))
        };
        let StreamRequest {
            tenant, payload, ..
        } = match request {
            Ok(request) => request,
            Err(error) => {
                self.admit_call(ctx, None)?;
                return reject(None, None, error);
            }
        };
        let mut req = match payload {
            StreamRequestPayload::Request(req) => req,
            // A subscribe opens a downlink, and a kind this server does not
            // know opens nothing.
            _ => {
                self.admit_call(ctx, None)?;
                let error = A2AError::invalid_params(NOT_INPUT);
                return reject(None, None, error);
            }
        };
        req.tenant = req.tenant.or(tenant);
        let reference = reference_id(&req);
        let named = user_artifacts::task_id(&req).map(str::to_owned);
        self.admit_call(ctx, named.as_deref())?;
        let Some(task_id) = named else {
            return reject(None, reference, A2AError::invalid_params(NOT_INPUT));
        };
        match self.apply_input(ctx, &task_id, req).await {
            Ok(task) => Ok(StreamResponse::Task(task)),
            Err(error) => match refusal(Some(&task_id), reference, error) {
                Refusal::Call(error) => Err(error),
                Refusal::Stream(declined) | Refusal::Unbound(declined) => {
                    Ok(StreamResponse::Error(*declined))
                }
            },
        }
    }

    /// A request after the first, to the task `task_id` the exchange is bound
    /// to. Accepted, it answers with the task as saved with it, and its
    /// events follow on the downlink. Declined, it changes nothing, and the
    /// error is what the exchange answers its caller with (see
    /// [`rejection`]). Its configuration applies to it alone.
    ///
    /// It guards itself as a call does, with the version, streaming and
    /// authorization checks.
    pub(super) async fn exchange_input(
        &self,
        ctx: &CallContext,
        task_id: &str,
        request: StreamRequest,
    ) -> Result<Task, A2AError> {
        self.admit_call(ctx, Some(task_id))?;
        let StreamRequest {
            tenant, payload, ..
        } = request;
        let mut req = match payload {
            StreamRequestPayload::Request(req) => req,
            // A subscribe, or a kind this server does not know.
            _ => {
                return Err(A2AError::invalid_params(
                    "only a message can follow the first request of a stream",
                ));
            }
        };
        req.tenant = req.tenant.or(tenant);
        self.apply_input(ctx, task_id, req).await
    }

    /// Applies `req` to the task `task_id`, which the call is admitted to.
    async fn apply_input(
        &self,
        ctx: &CallContext,
        task_id: &str,
        mut req: SendMessageRequest,
    ) -> Result<Task, A2AError> {
        bind_to_task(&mut req, task_id)?;
        let history_length = req.configuration.as_ref().and_then(|c| c.history_length);
        let view = req.configuration.as_ref().and_then(|c| c.task_view);
        let view = compat::task_view(view, ctx.version);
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

/// What a call of a live exchange on an HTTP binding is answered with (§5.9).
pub(crate) enum LiveCall {
    /// The call opened a downlink: an event stream.
    Downlink(Downlink),
    /// The call carried input, or could not be read: one `StreamResponse`.
    Answer(Box<StreamResponse>),
}

/// The error of a body that names no kind of request this server knows.
pub(crate) fn unrecognised() -> A2AError {
    A2AError::invalid_params(UNKNOWN_KIND)
}

/// Whether `request` opens a downlink (§5.9): a `subscribe`, or a `request`
/// that names no task.
fn opens_downlink(request: &StreamRequest) -> bool {
    let StreamRequestPayload::Request(req) = &request.payload else {
        return matches!(request.payload, StreamRequestPayload::Subscribe(_));
    };
    let message = req.message.as_ref();
    message.is_some_and(|message| message.task_id.is_none())
}

/// Serves one call of a live exchange on an HTTP binding: the payload alone
/// decides whether it opens a downlink or carries input. `request` is `Err`
/// for a body that is a request of no kind this server knows.
pub(crate) async fn serve_call<H: RequestHandler>(
    handler: &H,
    ctx: &CallContext,
    request: Result<StreamRequest, A2AError>,
) -> Result<LiveCall, A2AError> {
    match request {
        Ok(first) if opens_downlink(&first) => {
            handler.open_live(ctx, first).await.map(LiveCall::Downlink)
        }
        request => handler
            .live_input(ctx, request)
            .await
            .map(|a| LiveCall::Answer(Box::new(a))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_store::InMemoryTaskStore;

    /// What was published before a settle is in the outbox when it returns,
    /// though the pump has not run since.
    #[tokio::test]
    async fn the_pump_moves_what_is_published_before_it_settles() {
        let (source, published) = mpsc::unbounded_channel::<Item>();
        let events = tokio_stream::wrappers::UnboundedReceiverStream::new(published).boxed();
        let (outbox, mut queue) = mpsc::channel(OUTBOX_CAPACITY);
        let (settle, settles) = mpsc::channel(1);
        tokio::spawn(pump(events, outbox, settles));
        for number in 0..10 {
            source
                .send(Err(A2AError::invalid_params(number.to_string())))
                .unwrap();
        }
        let (done, settled) = oneshot::channel();
        settle.send(done).await.unwrap();
        settled.await.unwrap();
        for number in 0..10 {
            let event = queue.try_recv().unwrap();
            assert_eq!(event.unwrap_err().message, number.to_string());
        }
        assert!(queue.try_recv().is_err());
    }

    /// Works, until canceled, and takes every input live.
    struct Idle;

    fn status(ctx: crate::ExecutorContext, state: TaskState) -> Item {
        let update =
            TaskStatusUpdateEvent::new(ctx.task_id, ctx.context_id, TaskStatus::new(state));
        Ok(StreamResponse::StatusUpdate(update))
    }

    impl crate::AgentExecutor for Idle {
        fn execute(&self, ctx: crate::ExecutorContext) -> Downlink {
            let working = status(ctx, TaskState::Working);
            stream::iter([working]).chain(stream::pending()).boxed()
        }

        fn cancel(&self, ctx: crate::ExecutorContext) -> Downlink {
            stream::iter([status(ctx, TaskState::Canceled)]).boxed()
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
        handler.send_message(&v1_1(), request).await.unwrap();
        let listed = handler
            .list_tasks(&v1_1(), ListTasksRequest::default())
            .await;
        (handler, listed.unwrap().tasks.remove(0))
    }

    fn say(text: &str, configuration: SendMessageConfiguration) -> StreamRequest {
        let request = SendMessageRequest::new(user(text)).with_configuration(configuration);
        StreamRequest::new(StreamRequestPayload::Request(request))
    }

    /// `exchange_input` guards itself, as a call does: a 1.0 caller, and an
    /// agent that declares no streaming, are refused, and the task is left as
    /// it was.
    #[tokio::test]
    async fn exchange_input_refuses_what_a_live_exchange_refuses() {
        let (handler, task) = handler_with_task(true).await;
        let request = say("one", SendMessageConfiguration::default());
        let one_point_zero = CallContext::default();
        let refused = handler
            .exchange_input(&one_point_zero, &task.id, request)
            .await;
        let error = refused.unwrap_err();
        assert_eq!(error.code, a2a::error_code::VERSION_NOT_SUPPORTED);

        let (handler, task) = handler_with_task(false).await;
        let request = say("two", SendMessageConfiguration::default());
        let refused = handler.exchange_input(&v1_1(), &task.id, request).await;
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
    async fn exchange_input_shapes_its_answer_by_the_requests_own_configuration() {
        let (handler, task) = handler_with_task(true).await;
        let capped = SendMessageConfiguration::default().with_history_length(1);
        let answer = handler
            .exchange_input(&v1_1(), &task.id, say("one", capped))
            .await;
        assert_eq!(
            answer.unwrap().history.map(|history| history.len()),
            Some(1)
        );

        let summary = SendMessageConfiguration::default().with_task_view(TaskView::Summary);
        let answer = handler
            .exchange_input(&v1_1(), &task.id, say("two", summary))
            .await;
        assert_eq!(answer.unwrap().history, None);

        // What neither names is the task as it is.
        let plain = SendMessageConfiguration::default();
        let answer = handler
            .exchange_input(&v1_1(), &task.id, say("three", plain))
            .await;
        assert_eq!(
            answer.unwrap().history.map(|history| history.len()),
            Some(4)
        );
    }

    /// What cannot carry input to a task is rejected, not served: a request
    /// that names no task, and a payload that is not a request. One that
    /// does is the task.
    #[tokio::test]
    async fn live_input_rejects_what_cannot_carry_input() {
        let (handler, task) = handler_with_task(true).await;
        let unnamed = say("one", SendMessageConfiguration::default());
        let mut named = unnamed.clone();
        if let StreamRequestPayload::Request(req) = &mut named.payload {
            req.message.as_mut().unwrap().task_id = Some(task.id.clone());
        }
        let subscribe = SubscribeToTaskRequest::new(&task.id);
        let subscribe = StreamRequest::new(StreamRequestPayload::Subscribe(subscribe));
        let unreadable = Err(A2AError::invalid_params("unreadable"));
        for request in [Ok(unnamed), Ok(subscribe), unreadable] {
            let answer = handler.live_input(&v1_1(), request).await.unwrap();
            let rejected =
                matches!(&answer, StreamResponse::Error(e) if e.code == "INVALID_ARGUMENT");
            assert!(rejected, "{answer:?}");
        }
        let answer = handler.live_input(&v1_1(), Ok(named)).await.unwrap();
        assert!(matches!(answer, StreamResponse::Task(_)), "{answer:?}");
    }

    /// A request goes to the task of the exchange, and never starts another:
    /// a task that is over refuses it.
    #[tokio::test]
    async fn exchange_input_goes_to_the_task_of_the_exchange_even_when_it_is_over() {
        let (handler, task) = handler_with_task(true).await;
        let cancel = CancelTaskRequest::new(&task.id);
        handler.cancel_task(&v1_1(), cancel).await.unwrap();
        let request = say("late", SendMessageConfiguration::default());
        let refused = handler.exchange_input(&v1_1(), &task.id, request).await;
        assert!(refused.is_err());
        let listed = handler
            .list_tasks(&v1_1(), ListTasksRequest::default())
            .await;
        assert_eq!(listed.unwrap().tasks.len(), 1);
    }

    /// A message with no task is the exchange's, one that names the exchange's
    /// task keeps it, and one that names another is refused.
    #[test]
    fn a_message_is_bound_to_the_task_of_the_exchange() {
        let mut unnamed = SendMessageRequest::new(user("one"));
        bind_to_task(&mut unnamed, "t").unwrap();
        assert_eq!(unnamed.message.unwrap().task_id.as_deref(), Some("t"));

        let mut named = SendMessageRequest::new(user("two").with_task_id("t"));
        bind_to_task(&mut named, "t").unwrap();
        assert_eq!(named.message.unwrap().task_id.as_deref(), Some("t"));

        let mut other = SendMessageRequest::new(user("three").with_task_id("u"));
        let error = bind_to_task(&mut other, "t").unwrap_err();
        assert_eq!(error.code, a2a::error_code::INVALID_PARAMS);
    }

    /// The same holds for each artifact update of a request with no message.
    #[test]
    fn an_artifact_update_is_bound_to_the_task_of_the_exchange() {
        let update = |task_id: &str| {
            let artifact = Artifact::new("a", vec![Part::text("data")]);
            TaskArtifactUpdateEvent::new(task_id, "c", artifact)
        };
        let updates = vec![update(""), update("t")];
        let mut request = SendMessageRequest::from_artifact_updates(updates);
        bind_to_task(&mut request, "t").unwrap();
        let bound = request.artifact_updates.unwrap();
        assert_eq!(bound[0].task_id, "t");
        assert_eq!(bound[1].task_id, "t");

        let mut other = SendMessageRequest::from_artifact_updates(vec![update("u")]);
        let error = bind_to_task(&mut other, "t").unwrap_err();
        assert_eq!(error.code, a2a::error_code::INVALID_PARAMS);
    }

    /// A rejection has the `google.rpc.Code` of the unary error, as the gRPC
    /// binding maps it, and names the task and the message it is for.
    #[test]
    fn a_rejection_has_the_status_code_of_the_unary_error() {
        use a2a::error_code::*;
        let codes = [
            (TASK_NOT_FOUND, "NOT_FOUND"),
            (TASK_NOT_CANCELABLE, "FAILED_PRECONDITION"),
            (PUSH_NOTIFICATION_NOT_SUPPORTED, "FAILED_PRECONDITION"),
            (UNSUPPORTED_OPERATION, "FAILED_PRECONDITION"),
            (EXTENDED_CARD_NOT_CONFIGURED, "FAILED_PRECONDITION"),
            (EXTENSION_SUPPORT_REQUIRED, "FAILED_PRECONDITION"),
            (VERSION_NOT_SUPPORTED, "FAILED_PRECONDITION"),
            (CONTENT_TYPE_NOT_SUPPORTED, "INVALID_ARGUMENT"),
            (PARSE_ERROR, "INVALID_ARGUMENT"),
            (INVALID_REQUEST, "INVALID_ARGUMENT"),
            (INVALID_PARAMS, "INVALID_ARGUMENT"),
            (INVALID_AGENT_RESPONSE, "INTERNAL"),
            (INTERNAL_ERROR, "INTERNAL"),
            (TASK_GENERATION_MISMATCH, "ABORTED"),
            (METHOD_NOT_FOUND, "UNIMPLEMENTED"),
            (-1, "UNKNOWN"),
        ];
        for (code, expected) in codes {
            let rejected = rejection(Some("t"), Some("m".to_owned()), A2AError::new(code, "why"));
            assert_eq!(rejected.code, expected, "error code {code}");
            assert_eq!(rejected.task_id.as_deref(), Some("t"));
            assert_eq!(rejected.reference_id.as_deref(), Some("m"));
            assert_eq!(rejected.message.as_deref(), Some("why"));
        }
    }

    /// An exchange ends its call with an error while its downlink is there to
    /// read it, bound or not, and has nothing to end once it is over.
    #[tokio::test]
    async fn an_exchange_fails_its_call_only_while_its_downlink_is_there() {
        let (exchange, mut downlink) = LiveExchange::new(&v1_1());
        exchange.fail(A2AError::internal("unbound")).await;
        let failed = downlink.next().await.unwrap();
        assert_eq!(failed.unwrap_err().message, "unbound");
        assert!(downlink.next().await.is_none());

        let (mut exchange, mut downlink) = LiveExchange::new(&v1_1());
        let events = stream::empty().boxed();
        let task_id = "t".to_owned();
        exchange.bind(Bound {
            task_id,
            events,
            opens_with_task: false,
        });
        exchange.fail(A2AError::internal("bound")).await;
        assert_eq!(downlink.next().await.unwrap().unwrap_err().message, "bound");

        // The task's events are over, and the downlink with them.
        let (mut exchange, downlink) = LiveExchange::new(&v1_1());
        let events = stream::empty().boxed();
        let task_id = "t".to_owned();
        exchange.bind(Bound {
            task_id,
            events,
            opens_with_task: false,
        });
        let mut downlink = downlink.fuse();
        assert!(downlink.next().await.is_none());
        exchange.fail(A2AError::internal("late")).await;
        assert!(downlink.next().await.is_none());
    }
}
