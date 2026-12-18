// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! A live exchange on a binding with no duplex stream (A2A 1.1, §5.9): the
//! downlink is the response to the call that opens it, and each later request
//! is a `SendMessage` of its own, with `returnImmediately`.
//!
//! One task serves a session. It reads the downlink into a bounded outbox the
//! caller reads from, so the downlink is read whether or not the caller is
//! polling it, and it sends the later requests one call at a time, paced by
//! the room the outbox has: a caller that sends faster than it reads is slowed
//! down instead of lagging the task's channel on the server. When the downlink
//! ends, so does the session: the requests that follow are refused.

use std::future::pending;

use a2a::{
    A2AError, SendMessageRequest, SendMessageResponse, StreamError, StreamRequest,
    StreamRequestPayload, StreamResponse,
};
use async_trait::async_trait;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use tokio::sync::mpsc;

use crate::live::LiveSession;
use crate::transport::ServiceParams;

type Item = Result<StreamResponse, A2AError>;
type Downlink = BoxStream<'static, Item>;

/// How many requests wait to be sent.
const REQUESTS: usize = 16;

/// How many events wait for the caller to read them.
const OUTBOX: usize = 64;

/// The room a request waits for in the outbox before it is sent: what the
/// events it causes need.
const HEADROOM: usize = 16;

/// The two kinds of call of a live exchange.
#[async_trait]
pub(crate) trait Calls: Send + Sync + 'static {
    /// The call that opens the downlink: `first` is a `subscribe`, or a
    /// `request` that creates a task or continues the one it names. Its
    /// response is the downlink. A `first` the server refuses opens none, and
    /// fails the call.
    async fn downlink(
        &self,
        params: &ServiceParams,
        first: &StreamRequest,
    ) -> Result<Downlink, A2AError>;

    /// A call that carries input to the session's task: a `SendMessage` with
    /// `returnImmediately`. Its response is the task as the request left it,
    /// and the events the request causes go to the downlink.
    async fn input(
        &self,
        params: &ServiceParams,
        request: &SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError>;
}

/// A task id that names a task: an empty one names none, as on the wire.
fn named(task_id: &str) -> Option<&str> {
    Some(task_id).filter(|task_id| !task_id.is_empty())
}

/// The task a first request is for: the one a `subscribe` names, or a
/// request's message does, and with no message the first of its artifact
/// updates. A request that names none creates one, which the downlink shows.
fn task_of(first: &StreamRequest) -> Option<String> {
    let req = match &first.payload {
        StreamRequestPayload::Subscribe(subscribe) => return Some(subscribe.id.clone()),
        StreamRequestPayload::Request(req) => req,
        _ => return None,
    };
    let named = match &req.message {
        Some(message) => message.task_id.as_deref().and_then(named),
        None => {
            let update = req.artifact_updates.iter().flatten().next();
            update.and_then(|update| named(&update.task_id))
        }
    };
    named.map(str::to_owned)
}

/// Opens a session with `first`: its call opens the downlink, and the
/// requests that follow are calls of their own to the task.
pub(crate) async fn open<C: Calls>(
    calls: C,
    params: &ServiceParams,
    first: &StreamRequest,
) -> Result<LiveSession, A2AError> {
    let downlink = calls.downlink(params, first).await?;
    let (uplink, requests) = mpsc::channel(REQUESTS);
    let (outbox, inbox) = mpsc::channel(OUTBOX);
    let task_id = task_of(first);
    let served = serve(calls, params.clone(), downlink, outbox, requests, task_id);
    tokio::spawn(served);
    let mut inbox = inbox;
    let inbox = futures::stream::poll_fn(move |cx| inbox.poll_recv(cx));
    Ok(LiveSession::new(uplink, inbox.boxed()))
}

/// Serves a session until its downlink ends or the caller leaves: reads the
/// downlink into the `outbox`, and sends each request of the session as a
/// call, one at a time, so they reach the task in order. What the downlink
/// does not carry goes to the outbox in its place: the error of a request's
/// call, as a `StreamError`. `task_id` is the task the session is bound to,
/// which a session whose first request names none learns from the first task
/// on the downlink.
async fn serve<C: Calls>(
    calls: C,
    params: ServiceParams,
    mut downlink: Downlink,
    outbox: mpsc::Sender<Item>,
    mut requests: mpsc::Receiver<StreamRequest>,
    mut task_id: Option<String>,
) {
    let mut call: Option<BoxFuture<'_, Option<Item>>> = None;
    let mut ended = false;
    let mut uplink_open = true;
    while !(ended && call.is_none()) {
        tokio::select! {
            biased;
            // The caller left: nothing more is sent, and the call in flight
            // and the downlink are dropped, which ends them.
            _ = outbox.closed() => break,
            outcome = finished(&mut call) => {
                call = None;
                // An accepted request is answered by the events it causes. A
                // send that fails is a caller that has left, which the next
                // turn sees.
                if let Some(outcome) = outcome {
                    let _ = outbox.send(outcome).await;
                }
            }
            request = next_request(&outbox, &mut requests),
                if call.is_none() && uplink_open && !ended && task_id.is_some() =>
            {
                let Some(request) = request else {
                    uplink_open = false;
                    continue;
                };
                let task_id = task_id.clone().unwrap_or_default();
                call = Some(Box::pin(post(&calls, &params, task_id, request)));
            }
            item = downlink.next(), if !ended => match item {
                Some(item) => {
                    if let Ok(StreamResponse::Task(task)) = &item {
                        task_id.get_or_insert_with(|| task.id.clone());
                    }
                    let _ = outbox.send(item).await;
                }
                // No request follows, and a call in flight is answered first.
                None => {
                    ended = true;
                    requests.close();
                }
            },
        }
    }
}

/// The outcome of the call in flight, once it has one: `None` for a request
/// the task accepted.
async fn finished(call: &mut Option<BoxFuture<'_, Option<Item>>>) -> Option<Item> {
    match call {
        Some(call) => call.await,
        None => pending().await,
    }
}

/// The next request, once the outbox has room for the events it causes. It is
/// `None` when the caller has half-closed the session.
async fn next_request(
    outbox: &mpsc::Sender<Item>,
    requests: &mut mpsc::Receiver<StreamRequest>,
) -> Option<StreamRequest> {
    let _room = outbox.reserve_many(HEADROOM).await.ok()?;
    requests.recv().await
}

/// The call for a request to the task `task_id`, and what it leaves for the
/// caller to read: nothing if the task accepted it, else the rejection (the
/// one `bind` made, or the server's) or the failure of the call.
async fn post<C: Calls>(
    calls: &C,
    params: &ServiceParams,
    task_id: String,
    request: StreamRequest,
) -> Option<Item> {
    let request = match bind(request, &task_id) {
        Ok(request) => request,
        Err(declined) => return Some(Ok(StreamResponse::Error(*declined))),
    };
    let reference = reference_id(&request);
    match calls.input(params, &request).await {
        // Any answer that is not an error is the task, or a message, that
        // the request was applied to.
        Ok(_) => None,
        Err(error) => Some(Ok(refused(&task_id, reference, error))),
    }
}

/// `request` as the input of the task `task_id` the session is bound to: ids
/// it leaves out, or leaves empty, are the task's, and a request for another
/// task, or one that is not a message, is rejected as it is on a duplex
/// stream. The call returns once the task has decided on the input.
fn bind(request: StreamRequest, task_id: &str) -> Result<SendMessageRequest, Box<StreamError>> {
    let declined = |why: String, reference: Option<String>| {
        let error = StreamError::new("INVALID_ARGUMENT")
            .with_task_id(task_id)
            .with_message(why);
        Box::new(match reference {
            Some(reference) => error.with_reference_id(reference),
            None => error,
        })
    };
    let StreamRequest {
        tenant, payload, ..
    } = request;
    let StreamRequestPayload::Request(mut req) = payload else {
        let why = "only a message can follow the first request of a stream";
        return Err(declined(why.to_owned(), None));
    };
    let reference = reference_id(&req);
    let other = |named: &str| format!("the stream is bound to task {task_id}, not {named}");
    if let Some(message) = &mut req.message {
        match message.task_id.as_deref() {
            None | Some("") => message.task_id = Some(task_id.to_owned()),
            Some(named) if named != task_id => return Err(declined(other(named), reference)),
            Some(_) => {}
        }
    }
    for update in req.artifact_updates.iter_mut().flatten() {
        if update.task_id.is_empty() {
            update.task_id = task_id.to_owned();
        } else if update.task_id != task_id {
            return Err(declined(other(&update.task_id), reference));
        }
    }
    req.tenant = req.tenant.or(tenant);
    let configuration = req.configuration.get_or_insert_with(Default::default);
    configuration.return_immediately = Some(true);
    Ok(req)
}

/// What the session shows of an error of a call that carries input: a
/// `StreamError` with the `google.rpc.Code` of the error, as the server writes
/// it on a duplex stream, whatever the error is. The caller reads the same on
/// every binding, a task that ended before the request arrived included.
fn refused(task_id: &str, reference: Option<String>, error: A2AError) -> StreamResponse {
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
    let rejection = StreamError::new(code)
        .with_task_id(task_id)
        .with_message(error.message);
    StreamResponse::Error(match reference {
        Some(reference) => rejection.with_reference_id(reference),
        None => rejection,
    })
}

/// What a `StreamError` names of its request, as the server does: the
/// message's id, else the first artifact update's artifact.
fn reference_id(req: &SendMessageRequest) -> Option<String> {
    let message = req.message.as_ref().map(|message| &message.message_id);
    let artifact = (req.artifact_updates.iter().flatten())
        .map(|update| &update.artifact.artifact_id)
        .next();
    message.or(artifact).filter(|id| !id.is_empty()).cloned()
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use a2a::{
        Artifact, Message, Part, Role, SendMessageConfiguration, SubscribeToTaskRequest, Task,
        TaskArtifactUpdateEvent, TaskState, TaskStatus, error_code,
    };
    use futures::stream;
    use tokio::sync::Notify;
    use tokio::time::{sleep, timeout};

    use super::*;

    /// A call of a session, as a binding received it.
    #[derive(Clone, Debug, PartialEq)]
    enum Call {
        Downlink(StreamRequest),
        Input(SendMessageRequest),
    }

    /// A binding that records its calls. The test feeds the downlink, and the
    /// calls that carry input are answered from a script: what is left over is
    /// accepted.
    #[derive(Clone)]
    struct Script {
        log: Arc<Mutex<Vec<Call>>>,
        downlink: Arc<Mutex<Option<mpsc::UnboundedReceiver<Item>>>>,
        refusal: Arc<Mutex<Option<A2AError>>>,
        answers: Arc<Mutex<VecDeque<Result<SendMessageResponse, A2AError>>>>,
        delays: Arc<Mutex<VecDeque<Duration>>>,
        started: Arc<Notify>,
        abandoned: Arc<Notify>,
        done: Arc<Mutex<Vec<SendMessageRequest>>>,
    }

    /// Notes that a call was dropped before it was answered.
    struct Abandon<'a>(&'a Notify);

    impl Drop for Abandon<'_> {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    impl Script {
        fn new(
            answers: Vec<Result<SendMessageResponse, A2AError>>,
        ) -> (Self, mpsc::UnboundedSender<Item>) {
            let (events, downlink) = mpsc::unbounded_channel();
            let script = Script {
                log: Arc::default(),
                downlink: Arc::new(Mutex::new(Some(downlink))),
                refusal: Arc::default(),
                answers: Arc::new(Mutex::new(answers.into())),
                delays: Arc::default(),
                started: Arc::default(),
                abandoned: Arc::default(),
                done: Arc::default(),
            };
            (script, events)
        }

        /// How long the first calls that carry input take, in order.
        fn delays<const N: usize>(&self, delays: [Duration; N]) {
            *self.delays.lock().unwrap() = delays.into();
        }

        /// The call that opens the downlink fails with `error`.
        fn refuse(&self, error: A2AError) {
            *self.refusal.lock().unwrap() = Some(error);
        }

        fn log(&self) -> Vec<Call> {
            self.log.lock().unwrap().clone()
        }

        /// The requests of the calls that carry input, in the order the calls
        /// ended.
        fn finished(&self) -> Vec<SendMessageRequest> {
            self.done.lock().unwrap().clone()
        }

        /// The requests of the calls that carry input, in order.
        fn sent(&self) -> Vec<SendMessageRequest> {
            let inputs = self.log().into_iter();
            inputs
                .filter_map(|call| match call {
                    Call::Input(request) => Some(request),
                    Call::Downlink(_) => None,
                })
                .collect()
        }
    }

    #[async_trait]
    impl Calls for Script {
        async fn downlink(
            &self,
            _: &ServiceParams,
            first: &StreamRequest,
        ) -> Result<Downlink, A2AError> {
            self.log.lock().unwrap().push(Call::Downlink(first.clone()));
            if let Some(error) = self.refusal.lock().unwrap().take() {
                return Err(error);
            }
            let mut events = self.downlink.lock().unwrap().take().expect("one downlink");
            Ok(stream::poll_fn(move |cx| events.poll_recv(cx)).boxed())
        }

        async fn input(
            &self,
            _: &ServiceParams,
            request: &SendMessageRequest,
        ) -> Result<SendMessageResponse, A2AError> {
            self.log.lock().unwrap().push(Call::Input(request.clone()));
            self.started.notify_one();
            let delay = self.delays.lock().unwrap().pop_front();
            let abandon = Abandon(&self.abandoned);
            sleep(delay.unwrap_or_default()).await;
            std::mem::forget(abandon);
            self.done.lock().unwrap().push(request.clone());
            let answer = self.answers.lock().unwrap().pop_front();
            answer.unwrap_or_else(|| Ok(SendMessageResponse::Task(working("t"))))
        }
    }

    fn message(id: &str, task_id: Option<&str>) -> SendMessageRequest {
        let message = Message::new(Role::User, vec![Part::text("hi")]).with_message_id(id);
        match task_id {
            Some(id) => SendMessageRequest::new(message.with_task_id(id)),
            None => SendMessageRequest::new(message),
        }
    }

    fn say(id: &str, task_id: Option<&str>) -> StreamRequest {
        StreamRequest::new(StreamRequestPayload::Request(message(id, task_id)))
    }

    fn request(task_id: Option<&str>) -> StreamRequest {
        say("m", task_id)
    }

    /// What the session sends for `say(id, None)`: a `SendMessage` of the task
    /// that returns at once.
    fn input(id: &str, task_id: &str) -> SendMessageRequest {
        let mut sent = message(id, Some(task_id));
        sent.configuration =
            Some(SendMessageConfiguration::default().with_return_immediately(true));
        sent
    }

    fn subscribe(task_id: &str) -> StreamRequest {
        let subscribe = SubscribeToTaskRequest::new(task_id);
        StreamRequest::new(StreamRequestPayload::Subscribe(subscribe))
    }

    fn update(task_id: &str) -> TaskArtifactUpdateEvent {
        TaskArtifactUpdateEvent::new(task_id, "c", Artifact::new("a", vec![]))
    }

    fn updates(updates: Vec<TaskArtifactUpdateEvent>) -> StreamRequest {
        let updates = SendMessageRequest::from_artifact_updates(updates);
        StreamRequest::new(StreamRequestPayload::Request(updates))
    }

    fn working(id: &str) -> Task {
        Task::new(id, "c", TaskStatus::new(TaskState::Working))
    }

    fn task(id: &str) -> StreamResponse {
        StreamResponse::Task(working(id))
    }

    /// What the agent answers a request it declines.
    fn declined() -> A2AError {
        A2AError::invalid_request("task execution is already in progress: t")
    }

    /// What the session shows for it.
    fn rejection() -> StreamResponse {
        let message = "task execution is already in progress: t";
        rejected("INVALID_ARGUMENT", message, Some("m"))
    }

    /// What the session shows for an error of a call that carries input to
    /// task `t`.
    fn rejected(code: &str, message: &str, reference: Option<&str>) -> StreamResponse {
        let error = StreamError::new(code)
            .with_task_id("t")
            .with_message(message);
        let error = reference
            .into_iter()
            .fold(error, |error, id| error.with_reference_id(id));
        StreamResponse::Error(error)
    }

    fn gone(message: &str) -> A2AError {
        A2AError::new(error_code::TASK_NOT_FOUND, message)
    }

    async fn open_with(script: &Script, first: &StreamRequest) -> Result<LiveSession, A2AError> {
        open(script.clone(), &ServiceParams::default(), first).await
    }

    /// A request that names no task opens the downlink, and the requests
    /// after it are bound to the task the downlink then shows. Only a
    /// rejection or a failure is delivered: an accepted request is answered by
    /// the events it causes.
    #[tokio::test]
    async fn a_session_that_opens_a_downlink_learns_its_task_from_it() {
        let answers = vec![
            Ok(SendMessageResponse::Task(working("t"))),
            Err(gone("gone")),
            Err(declined()),
        ];
        let (script, events) = Script::new(answers);
        let mut session = open_with(&script, &request(None)).await.unwrap();
        events.send(Ok(task("t"))).unwrap();
        assert!(matches!(
            session.next().await,
            Some(Ok(StreamResponse::Task(_)))
        ));

        for _ in 0..3 {
            session.send(request(None)).await.unwrap();
        }
        let gone = session.next().await.unwrap().unwrap();
        assert_eq!(gone, rejected("NOT_FOUND", "gone", Some("m")));
        assert_eq!(session.next().await.unwrap().unwrap(), rejection());
        let log = script.log();
        assert_eq!(log[0], Call::Downlink(request(None)));
        assert_eq!(log.len(), 4);
        for sent in &log[1..] {
            assert_eq!(sent, &Call::Input(input("m", "t")));
        }

        drop(events);
        assert!(session.next().await.is_none());
    }

    /// The session reads the downlink itself, so the task is known, and the
    /// requests go out, with nobody reading it: a caller that sends first and
    /// reads later is not left waiting.
    #[tokio::test(start_paused = true)]
    async fn the_task_is_known_before_the_caller_reads_it() {
        let (script, events) = Script::new(vec![]);
        let mut session = open_with(&script, &request(None)).await.unwrap();
        events.send(Ok(task("t"))).unwrap();
        for i in 0..24 {
            let sent = session.send(say(&format!("m{i}"), None));
            timeout(Duration::from_secs(5), sent)
                .await
                .expect("send did not return")
                .unwrap();
        }
        sleep(Duration::from_secs(1)).await;
        assert_eq!(script.sent().len(), 24);
        assert!(session.next().await.unwrap().is_ok());
    }

    /// Later requests are calls that reach the task in the order they were
    /// sent, whatever one takes.
    #[tokio::test(start_paused = true)]
    async fn requests_reach_the_task_in_the_order_they_were_sent() {
        let (script, _events) = Script::new(vec![]);
        script.delays([Duration::from_millis(50)]);
        let session = open_with(&script, &subscribe("t")).await.unwrap();
        let ids: Vec<String> = (0..10).map(|i| format!("m{i}")).collect();
        for id in &ids {
            session.send(say(id, None)).await.unwrap();
        }
        sleep(Duration::from_secs(1)).await;
        let expected: Vec<_> = ids.iter().map(|id| input(id, "t")).collect();
        assert_eq!(script.sent(), expected);
        // The first call is the slow one: calls that overlapped would end after it.
        assert_eq!(script.finished(), expected);
    }

    /// A caller that sends faster than it reads is slowed: a request is sent
    /// once the outbox has room for the events it causes, and not before.
    #[tokio::test(start_paused = true)]
    async fn a_request_waits_for_room_in_the_outbox() {
        let (script, events) = Script::new(vec![]);
        let mut session = open_with(&script, &subscribe("t")).await.unwrap();
        for _ in 0..OUTBOX - 4 {
            events.send(Ok(task("t"))).unwrap();
        }
        sleep(Duration::from_secs(1)).await;
        session.send(say("a", None)).await.unwrap();
        sleep(Duration::from_secs(1)).await;
        assert!(script.sent().is_empty());

        // The request goes once the caller has read enough for HEADROOM.
        for _ in 0..HEADROOM - 5 {
            session.next().await.unwrap().unwrap();
        }
        sleep(Duration::from_secs(1)).await;
        assert!(script.sent().is_empty());
        session.next().await.unwrap().unwrap();
        sleep(Duration::from_secs(1)).await;
        assert_eq!(script.sent(), [input("a", "t")]);
    }

    /// A session whose downlink has ended takes no more requests, and one that
    /// never had a task has nowhere to send them.
    #[tokio::test(start_paused = true)]
    async fn a_request_after_the_downlink_ended_is_refused_at_once() {
        let (script, events) = Script::new(vec![]);
        let mut session = open_with(&script, &subscribe("t")).await.unwrap();
        events.send(Ok(task("t"))).unwrap();
        drop(events);
        assert!(session.next().await.unwrap().is_ok());
        assert!(session.next().await.is_none());
        let error = session.send(say("late", None)).await.unwrap_err();
        assert_eq!(error.code, error_code::INVALID_REQUEST);

        let (script, events) = Script::new(vec![]);
        let mut session = open_with(&script, &request(None)).await.unwrap();
        drop(events);
        assert!(session.next().await.is_none());
        let error = session.send(say("late", None)).await.unwrap_err();
        assert_eq!(error.code, error_code::INVALID_REQUEST);
        assert!(script.sent().is_empty());
    }

    /// What a call in flight answers when the downlink ends is the caller's
    /// to read before the end, and the requests behind it are refused at once.
    #[tokio::test(start_paused = true)]
    async fn the_outcome_of_a_call_in_flight_is_read_before_the_end() {
        let (script, events) = Script::new(vec![Err(gone("late failure"))]);
        script.delays([Duration::from_secs(1)]);
        let mut session = open_with(&script, &subscribe("t")).await.unwrap();
        session.send(say("a", None)).await.unwrap();
        sleep(Duration::from_millis(100)).await;
        drop(events);
        sleep(Duration::from_millis(100)).await;

        let error = session.send(say("b", None)).await.unwrap_err();
        assert_eq!(error.code, error_code::INVALID_REQUEST);
        let outcome = session.next().await.unwrap().unwrap();
        assert_eq!(outcome, rejected("NOT_FOUND", "late failure", Some("a")));
        assert!(session.next().await.is_none());
        assert_eq!(script.sent(), [input("a", "t")]);
    }

    /// Half-closing the session stops the requests, not the downlink, nor the
    /// outcome of what was sent.
    #[tokio::test(start_paused = true)]
    async fn a_half_closed_session_goes_on_delivering() {
        let (script, events) = Script::new(vec![Err(gone("down"))]);
        script.delays([Duration::from_millis(100)]);
        let mut session = open_with(&script, &subscribe("t")).await.unwrap();
        session.send(say("a", None)).await.unwrap();
        session.close_uplink();
        events.send(Ok(task("t"))).unwrap();
        assert!(matches!(
            session.next().await,
            Some(Ok(StreamResponse::Task(_)))
        ));
        let outcome = session.next().await.unwrap().unwrap();
        assert_eq!(outcome, rejected("NOT_FOUND", "down", Some("a")));
        drop(events);
        assert!(session.next().await.is_none());
    }

    /// Dropping the session cancels the call in flight, and the requests
    /// behind it are never sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_the_session_cancels_the_call_in_flight() {
        let (script, _events) = Script::new(vec![]);
        script.delays([Duration::from_secs(3600)]);
        let session = open_with(&script, &subscribe("t")).await.unwrap();
        for i in 0..8 {
            session.send(say(&format!("m{i}"), None)).await.unwrap();
        }
        script.started.notified().await;
        drop(session);
        timeout(Duration::from_secs(30), script.abandoned.notified())
            .await
            .expect("the call in flight was not cancelled");
        sleep(Duration::from_millis(100)).await;
        assert_eq!(script.sent(), [input("m0", "t")]);
    }

    /// A first request that names a task opens a downlink like any other, in
    /// one call and with no `subscribe` ahead of it: the call that continues
    /// the task is the one that streams its events, so none is missed. The
    /// session is the task's from then on, so a request that names none is for
    /// it.
    #[tokio::test]
    async fn a_first_request_for_a_task_opens_its_downlink() {
        let (script, _events) = Script::new(vec![Err(declined())]);
        let first = request(Some("t"));
        let mut session = open_with(&script, &first).await.unwrap();
        assert_eq!(script.log(), [Call::Downlink(first)]);

        session.send(request(None)).await.unwrap();
        assert_eq!(session.next().await.unwrap().unwrap(), rejection());
        assert_eq!(script.log()[1], Call::Input(input("m", "t")));
    }

    /// A first request the server refuses opens no session: its call fails
    /// with the error, as the unary call of the request would have.
    #[tokio::test]
    async fn a_first_request_the_server_refuses_fails_the_opening() {
        let (script, _events) = Script::new(vec![]);
        script.refuse(declined());
        let error = open_with(&script, &request(Some("t"))).await.err().unwrap();
        assert_eq!(error.code, error_code::INVALID_REQUEST);
        assert_eq!(script.log(), [Call::Downlink(request(Some("t")))]);
    }

    /// A first request is for the task a `subscribe` names, or its message
    /// does, or with no message the first of its artifact updates. An empty
    /// id names none.
    #[test]
    fn a_first_request_is_for_the_task_it_names() {
        let named = |first: StreamRequest| task_of(&first);
        assert_eq!(named(subscribe("t")).as_deref(), Some("t"));
        assert_eq!(named(request(None)), None);
        assert_eq!(named(request(Some(""))), None);
        assert_eq!(named(request(Some("t"))).as_deref(), Some("t"));
        assert_eq!(named(updates(vec![])), None);
        assert_eq!(named(updates(vec![update("")])), None);
        assert_eq!(named(updates(vec![update("t")])).as_deref(), Some("t"));
        let both = updates(vec![update("t"), update("")]);
        assert_eq!(named(both).as_deref(), Some("t"));
        let both = updates(vec![update(""), update("t")]);
        assert_eq!(named(both), None);
    }

    /// A subscription is a session of its task: a request that names none is
    /// for it.
    #[tokio::test]
    async fn a_subscription_binds_its_session_to_its_task() {
        let (script, _events) = Script::new(vec![Err(declined())]);
        let mut session = open_with(&script, &subscribe("t")).await.unwrap();
        session.send(request(None)).await.unwrap();
        assert_eq!(session.next().await.unwrap().unwrap(), rejection());
        assert_eq!(script.log()[1], Call::Input(input("m", "t")));
    }

    /// A request that is not for the session's task, or is not a message, is
    /// rejected on the session without a call, as on a duplex stream.
    #[tokio::test]
    async fn a_request_that_is_not_for_the_task_is_rejected_without_a_call() {
        let (script, _events) = Script::new(vec![]);
        let mut session = open_with(&script, &subscribe("t")).await.unwrap();
        let others = [
            (request(Some("u")), Some("m")),
            (subscribe("t"), None),
            (updates(vec![update("u")]), Some("a")),
        ];
        for (other, reference) in others {
            session.send(other).await.unwrap();
            let event = session.next().await.unwrap().unwrap();
            assert!(
                matches!(
                    &event,
                    StreamResponse::Error(e)
                        if e.code == "INVALID_ARGUMENT"
                            && e.task_id.as_deref() == Some("t")
                            && e.reference_id.as_deref() == reference
                ),
                "{event:?}"
            );
        }
        assert_eq!(script.log().len(), 1);
    }

    /// A task that answers the call with a message, not its task, has still
    /// accepted the request: its events are on the downlink.
    #[tokio::test(start_paused = true)]
    async fn an_answer_that_is_not_an_error_is_an_accepted_request() {
        let reply = Message::new(Role::Agent, vec![Part::text("ok")]);
        let (script, events) = Script::new(vec![Ok(SendMessageResponse::Message(reply))]);
        let mut session = open_with(&script, &subscribe("t")).await.unwrap();
        session.send(say("a", None)).await.unwrap();
        sleep(Duration::from_secs(1)).await;
        assert_eq!(script.finished(), [input("a", "t")]);
        events.send(Ok(task("t"))).unwrap();
        assert!(matches!(
            session.next().await,
            Some(Ok(StreamResponse::Task(_)))
        ));
    }

    /// Ids that a request leaves out, or leaves empty, are the task's, in its
    /// message and in each of its artifact updates, and the call it becomes
    /// asks to return at once and keeps the rest of its configuration and its
    /// tenant.
    #[test]
    fn a_request_is_given_the_id_of_the_task_it_leaves_out() {
        let bound = |first: StreamRequest| bind(first, "t").unwrap();
        assert_eq!(bound(request(None)), input("m", "t"));
        assert_eq!(bound(request(Some(""))), input("m", "t"));
        assert_eq!(bound(request(Some("t"))), input("m", "t"));

        let bound = bound(updates(vec![update(""), update("t")]));
        let both = [update("t"), update("t")];
        assert_eq!(bound.artifact_updates.unwrap(), both);
        assert_eq!(bound.configuration.unwrap().return_immediately, Some(true));

        let mut configured = message("m", None);
        let configuration = SendMessageConfiguration::default().with_history_length(3);
        configured.configuration = Some(configuration.with_return_immediately(false));
        let first = StreamRequest::new(StreamRequestPayload::Request(configured));
        let configuration = bind(first.with_tenant("acme"), "t")
            .map(|bound| (bound.tenant, bound.configuration.unwrap()))
            .unwrap();
        assert_eq!(configuration.0.as_deref(), Some("acme"));
        assert_eq!(configuration.1.history_length, Some(3));
        assert_eq!(configuration.1.return_immediately, Some(true));
    }

    /// What an error of a call that carries input is shown as: the same
    /// `StreamError` the server writes on a duplex stream for it.
    #[test]
    fn a_refusal_is_a_stream_error_of_the_code_of_the_error() {
        let cases = [
            (error_code::INVALID_REQUEST, "INVALID_ARGUMENT"),
            (error_code::INVALID_PARAMS, "INVALID_ARGUMENT"),
            (error_code::TASK_NOT_CANCELABLE, "FAILED_PRECONDITION"),
            (error_code::TASK_GENERATION_MISMATCH, "ABORTED"),
            (error_code::INTERNAL_ERROR, "INTERNAL"),
            (-32099, "UNKNOWN"),
            (error_code::TASK_NOT_FOUND, "NOT_FOUND"),
            (error_code::UNSUPPORTED_OPERATION, "FAILED_PRECONDITION"),
            (error_code::VERSION_NOT_SUPPORTED, "FAILED_PRECONDITION"),
            (error_code::METHOD_NOT_FOUND, "UNIMPLEMENTED"),
        ];
        for (code, expected) in cases {
            let event = refused("t", Some("m".into()), A2AError::new(code, "why"));
            assert_eq!(event, rejected(expected, "why", Some("m")), "{code}");
        }
    }

    /// A request that names no message and no artifact has no reference to give.
    #[test]
    fn a_refusal_of_a_request_with_no_reference_names_none() {
        let event = refused("t", None, A2AError::invalid_request("why"));
        assert_eq!(event, rejected("INVALID_ARGUMENT", "why", None));
    }
}
