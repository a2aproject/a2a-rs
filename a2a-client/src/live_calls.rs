// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! A live exchange on a binding with no duplex stream (A2A 1.1, §5.9): the
//! downlink is the response to a call that opens one, and each later request
//! is a call of its own.
//!
//! One task serves a session. It reads the downlink into a bounded outbox the
//! caller reads from, so the downlink is read whether or not the caller is
//! polling it, and it sends the later requests one call at a time, paced by
//! the room the outbox has: a caller that sends faster than it reads is slowed
//! down instead of lagging the task's channel on the server. When the downlink
//! ends, so does the session: the requests that follow are refused.

use std::future::pending;

use a2a::{
    A2AError, SendMessageRequest, StreamError, StreamRequest, StreamRequestPayload, StreamResponse,
    SubscribeToTaskRequest,
};
use async_trait::async_trait;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::{self, BoxStream};
use tokio::sync::mpsc;

use crate::live::{LiveSession, for_tenant};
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
    /// A call that opens a downlink: `first` is a `subscribe`, or a `request`
    /// that names no task. Its response is the downlink.
    async fn downlink(
        &self,
        params: &ServiceParams,
        first: &StreamRequest,
    ) -> Result<Downlink, A2AError>;

    /// A call that carries input: a `request` that names its task. Its
    /// response is the task, or the `StreamError` that rejects the request.
    async fn uplink(
        &self,
        params: &ServiceParams,
        request: &StreamRequest,
    ) -> Result<StreamResponse, A2AError>;
}

/// What a first request does, which its payload alone decides, as it does on
/// the server (§5.9).
#[derive(Debug, PartialEq)]
enum Opening<'a> {
    /// A `subscribe`, or a `request` with a message that names no task: its
    /// response is the downlink.
    Downlink,
    /// Any other request is input, to the task it names, if it names one. A
    /// request that is input and names none is rejected.
    Input {
        task_id: Option<&'a str>,
        tenant: Option<&'a str>,
    },
}

/// A task id that names a task: an empty one names none, as on the wire.
fn named(task_id: &str) -> Option<&str> {
    Some(task_id).filter(|task_id| !task_id.is_empty())
}

fn opening(first: &StreamRequest) -> Opening<'_> {
    let StreamRequestPayload::Request(req) = &first.payload else {
        return Opening::Downlink;
    };
    // A message names its task, and a request with none, by its first
    // artifact update.
    let task_id = match &req.message {
        Some(message) => {
            let Some(task_id) = message.task_id.as_deref().and_then(named) else {
                return Opening::Downlink;
            };
            Some(task_id)
        }
        None => {
            let update = req.artifact_updates.iter().flatten().next();
            update.and_then(|update| named(&update.task_id))
        }
    };
    let tenant = first.tenant.as_deref().or(req.tenant.as_deref());
    Opening::Input { task_id, tenant }
}

/// The `subscribe` that attaches a downlink to `task_id`.
fn attach(task_id: &str, tenant: Option<&str>) -> StreamRequest {
    let subscribe = SubscribeToTaskRequest::new(task_id);
    let attach = StreamRequest::new(StreamRequestPayload::Subscribe(subscribe));
    match tenant {
        Some(tenant) => for_tenant(attach, tenant),
        None => attach,
    }
}

/// The session of a first request the agent declined, as on gRPC: the
/// rejection, then the end.
fn declined_session(declined: StreamError) -> LiveSession {
    let (uplink, _) = mpsc::channel(1);
    let declined = stream::iter([Ok(StreamResponse::Error(declined))]);
    LiveSession::new(uplink, declined.boxed())
}

/// Opens a session with `first`. A first request that is input is a call with
/// no downlink of its own, so a `subscribe` attaches one before the request
/// goes in: none of the events it causes is missed.
pub(crate) async fn open<C: Calls>(
    calls: C,
    params: &ServiceParams,
    first: &StreamRequest,
) -> Result<LiveSession, A2AError> {
    let (downlink, task_id) = match opening(first) {
        Opening::Downlink => {
            // A `subscribe` is of its task, and another request learns it.
            let task_id = match &first.payload {
                StreamRequestPayload::Subscribe(subscribe) => Some(subscribe.id.as_str()),
                _ => None,
            };
            (calls.downlink(params, first).await?, task_id)
        }
        Opening::Input { task_id, tenant } => {
            let attached = match task_id {
                Some(task_id) => Some(calls.downlink(params, &attach(task_id, tenant)).await?),
                None => None,
            };
            match (calls.uplink(params, first).await?, attached) {
                (StreamResponse::Task(_), Some(downlink)) => (downlink, task_id),
                (StreamResponse::Error(rejected), _) => return Ok(declined_session(rejected)),
                _ => {
                    return Err(A2AError::new(
                        a2a::error_code::INVALID_AGENT_RESPONSE,
                        "an uplink call was answered with neither its task nor an error",
                    ));
                }
            }
        }
    };
    let (uplink, requests) = mpsc::channel(REQUESTS);
    let (outbox, inbox) = mpsc::channel(OUTBOX);
    let task_id = task_id.map(str::to_owned);
    let served = serve(calls, params.clone(), downlink, outbox, requests, task_id);
    tokio::spawn(served);
    let mut inbox = inbox;
    let inbox = stream::poll_fn(move |cx| inbox.poll_recv(cx));
    Ok(LiveSession::new(uplink, inbox.boxed()))
}

/// Serves a session until its downlink ends or the caller leaves: reads the
/// downlink into the `outbox`, and sends each request of the session as a
/// call, one at a time, so they reach the task in order. What the downlink
/// does not carry goes to the outbox in its place: the rejection of a request,
/// and the failure of a call. `task_id` is the task the session is bound to,
/// which a session that opened a downlink learns from the first task on it.
async fn serve<C: Calls>(
    calls: C,
    params: ServiceParams,
    mut downlink: Downlink,
    outbox: mpsc::Sender<Item>,
    mut requests: mpsc::Receiver<StreamRequest>,
    mut task_id: Option<String>,
) {
    let mut call: Option<BoxFuture<'_, Item>> = None;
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
                if !matches!(outcome, Ok(StreamResponse::Task(_))) {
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
                let request = bind(request, task_id.as_deref().unwrap_or_default());
                call = Some(Box::pin(post(&calls, &params, request)));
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

/// The outcome of the call in flight, once it has one.
async fn finished(call: &mut Option<BoxFuture<'_, Item>>) -> Item {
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

/// The call for a request: its answer, or the rejection that stands in for one
/// that `bind` declined.
async fn post<C: Calls>(
    calls: &C,
    params: &ServiceParams,
    request: Result<StreamRequest, Box<StreamError>>,
) -> Item {
    match request {
        Ok(request) => calls.uplink(params, &request).await,
        Err(declined) => Ok(StreamResponse::Error(*declined)),
    }
}

/// `request` as input to the task `task_id` the session is bound to: ids it
/// leaves out, or leaves empty, are the task's, and a request for another
/// task, or one that is not a message, is rejected as it is on a duplex stream.
fn bind(mut request: StreamRequest, task_id: &str) -> Result<StreamRequest, Box<StreamError>> {
    let declined = |why: String, reference: Option<String>| {
        let error = StreamError::new("INVALID_ARGUMENT")
            .with_task_id(task_id)
            .with_message(why);
        Box::new(match reference {
            Some(reference) => error.with_reference_id(reference),
            None => error,
        })
    };
    let StreamRequestPayload::Request(req) = &mut request.payload else {
        let why = "only a message can follow the first request of a stream";
        return Err(declined(why.to_owned(), None));
    };
    let reference = reference_id(req);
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
    Ok(request)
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
        Artifact, Message, Part, Role, Task, TaskArtifactUpdateEvent, TaskState, TaskStatus,
    };
    use tokio::sync::Notify;
    use tokio::time::{sleep, timeout};

    use super::*;

    /// A binding that records its calls. The test feeds the downlink, and the
    /// uplink calls are answered from a script: what is left over is accepted.
    #[derive(Clone)]
    struct Script {
        log: Arc<Mutex<Vec<(&'static str, StreamRequest)>>>,
        downlink: Arc<Mutex<Option<mpsc::UnboundedReceiver<Item>>>>,
        answers: Arc<Mutex<VecDeque<Item>>>,
        delays: Arc<Mutex<VecDeque<Duration>>>,
        started: Arc<Notify>,
        abandoned: Arc<Notify>,
        done: Arc<Mutex<Vec<StreamRequest>>>,
    }

    /// Notes that an uplink call was dropped before it was answered.
    struct Abandon<'a>(&'a Notify);

    impl Drop for Abandon<'_> {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    impl Script {
        fn new(answers: Vec<Item>) -> (Self, mpsc::UnboundedSender<Item>) {
            let (events, downlink) = mpsc::unbounded_channel();
            let script = Script {
                log: Arc::default(),
                downlink: Arc::new(Mutex::new(Some(downlink))),
                answers: Arc::new(Mutex::new(answers.into())),
                delays: Arc::default(),
                started: Arc::default(),
                abandoned: Arc::default(),
                done: Arc::default(),
            };
            (script, events)
        }

        /// How long the first uplink calls take, in order.
        fn delays<const N: usize>(&self, delays: [Duration; N]) {
            *self.delays.lock().unwrap() = delays.into();
        }

        fn log(&self) -> Vec<(&'static str, StreamRequest)> {
            self.log.lock().unwrap().clone()
        }

        /// The requests of the uplink calls, in the order the calls ended.
        fn finished(&self) -> Vec<StreamRequest> {
            self.done.lock().unwrap().clone()
        }

        /// The requests of the uplink calls, in order.
        fn sent(&self) -> Vec<StreamRequest> {
            let uplinks = self.log().into_iter().filter(|(kind, _)| *kind == "uplink");
            uplinks.map(|(_, sent)| sent).collect()
        }
    }

    #[async_trait]
    impl Calls for Script {
        async fn downlink(
            &self,
            _: &ServiceParams,
            first: &StreamRequest,
        ) -> Result<Downlink, A2AError> {
            self.log.lock().unwrap().push(("downlink", first.clone()));
            let mut events = self.downlink.lock().unwrap().take().expect("one downlink");
            Ok(stream::poll_fn(move |cx| events.poll_recv(cx)).boxed())
        }

        async fn uplink(
            &self,
            _: &ServiceParams,
            request: &StreamRequest,
        ) -> Result<StreamResponse, A2AError> {
            self.log.lock().unwrap().push(("uplink", request.clone()));
            self.started.notify_one();
            let delay = self.delays.lock().unwrap().pop_front();
            let abandon = Abandon(&self.abandoned);
            sleep(delay.unwrap_or_default()).await;
            std::mem::forget(abandon);
            self.done.lock().unwrap().push(request.clone());
            let answer = self.answers.lock().unwrap().pop_front();
            answer.unwrap_or_else(|| Ok(task("t")))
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

    fn task(id: &str) -> StreamResponse {
        let task = Task::new(id, "c", TaskStatus::new(TaskState::Working));
        StreamResponse::Task(task)
    }

    fn declined() -> StreamResponse {
        StreamResponse::Error(StreamError::new("FAILED_PRECONDITION"))
    }

    fn failure(message: &str) -> A2AError {
        A2AError::new(a2a::error_code::INTERNAL_ERROR, message)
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
        let answers = vec![Ok(task("t")), Err(failure("down")), Ok(declined())];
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
        assert_eq!(session.next().await.unwrap().unwrap_err().message, "down");
        assert_eq!(session.next().await.unwrap().unwrap(), declined());
        let log = script.log();
        assert_eq!(log[0], ("downlink", request(None)));
        assert_eq!(log.len(), 4);
        for (kind, sent) in &log[1..] {
            assert_eq!((*kind, sent), ("uplink", &request(Some("t"))));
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
        let expected: Vec<_> = ids.iter().map(|id| say(id, Some("t"))).collect();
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
        assert_eq!(script.sent(), [say("a", Some("t"))]);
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
        assert_eq!(error.code, a2a::error_code::INVALID_REQUEST);

        let (script, events) = Script::new(vec![]);
        let mut session = open_with(&script, &request(None)).await.unwrap();
        drop(events);
        assert!(session.next().await.is_none());
        let error = session.send(say("late", None)).await.unwrap_err();
        assert_eq!(error.code, a2a::error_code::INVALID_REQUEST);
        assert!(script.sent().is_empty());
    }

    /// What a call in flight answers when the downlink ends is the caller's
    /// to read before the end, and the requests behind it are refused at once.
    #[tokio::test(start_paused = true)]
    async fn the_outcome_of_a_call_in_flight_is_read_before_the_end() {
        let (script, events) = Script::new(vec![Err(failure("late failure"))]);
        script.delays([Duration::from_secs(1)]);
        let mut session = open_with(&script, &subscribe("t")).await.unwrap();
        session.send(say("a", None)).await.unwrap();
        sleep(Duration::from_millis(100)).await;
        drop(events);
        sleep(Duration::from_millis(100)).await;

        let error = session.send(say("b", None)).await.unwrap_err();
        assert_eq!(error.code, a2a::error_code::INVALID_REQUEST);
        let outcome = session.next().await.unwrap();
        assert_eq!(outcome.unwrap_err().message, "late failure");
        assert!(session.next().await.is_none());
        assert_eq!(script.sent(), [say("a", Some("t"))]);
    }

    /// Half-closing the session stops the requests, not the downlink, nor the
    /// outcome of what was sent.
    #[tokio::test(start_paused = true)]
    async fn a_half_closed_session_goes_on_delivering() {
        let (script, events) = Script::new(vec![Err(failure("down"))]);
        script.delays([Duration::from_millis(100)]);
        let mut session = open_with(&script, &subscribe("t")).await.unwrap();
        session.send(say("a", None)).await.unwrap();
        session.close_uplink();
        events.send(Ok(task("t"))).unwrap();
        assert!(matches!(
            session.next().await,
            Some(Ok(StreamResponse::Task(_)))
        ));
        assert_eq!(session.next().await.unwrap().unwrap_err().message, "down");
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
        assert_eq!(script.sent(), [say("m0", Some("t"))]);
    }

    /// A first request that names a task is attached to a downlink before it
    /// goes in, so that none of its events is missed, and the downlink is that
    /// of the tenant the request is for.
    #[tokio::test]
    async fn a_first_request_for_a_task_is_attached_before_it_is_sent() {
        for tenant in [None, Some("acme")] {
            let (script, _events) = Script::new(vec![Ok(task("t")), Ok(declined())]);
            let first = match tenant {
                None => request(Some("t")),
                Some(tenant) => {
                    let inner = message("m", Some("t")).with_tenant(tenant);
                    StreamRequest::new(StreamRequestPayload::Request(inner))
                }
            };
            let mut session = open_with(&script, &first).await.unwrap();
            let log = script.log();
            assert_eq!(log.len(), 2);
            assert_eq!(log[1], ("uplink", first));
            let (kind, attach) = &log[0];
            assert_eq!(*kind, "downlink");
            let StreamRequestPayload::Subscribe(subscribe) = &attach.payload else {
                panic!("{attach:?}");
            };
            assert_eq!(subscribe.id, "t");
            assert_eq!(subscribe.tenant.as_deref(), tenant);
            assert_eq!(attach.tenant.as_deref(), tenant);

            // The task is known, so a request that names none is for it.
            session.send(request(None)).await.unwrap();
            assert_eq!(session.next().await.unwrap().unwrap(), declined());
            assert_eq!(script.log()[2], ("uplink", request(Some("t"))));
        }
    }

    /// A first request opens a downlink only if it is a `subscribe`, or a
    /// message that names no task, as on the server. Any other is input, to
    /// the task its message names, or with no message the first of its artifact
    /// updates, and an empty id names none.
    #[test]
    fn a_first_request_opens_a_downlink_only_if_it_names_no_task() {
        let input = |task_id| Opening::Input {
            task_id,
            tenant: None,
        };
        assert_eq!(opening(&subscribe("t")), Opening::Downlink);
        assert_eq!(opening(&request(None)), Opening::Downlink);
        assert_eq!(opening(&request(Some(""))), Opening::Downlink);
        assert_eq!(opening(&request(Some("t"))), input(Some("t")));
        assert_eq!(opening(&updates(vec![])), input(None));
        assert_eq!(opening(&updates(vec![update("")])), input(None));
        assert_eq!(opening(&updates(vec![update("t")])), input(Some("t")));
        let both = updates(vec![update("t"), update("")]);
        assert_eq!(opening(&both), input(Some("t")));
        let both = updates(vec![update(""), update("t")]);
        assert_eq!(opening(&both), input(None));

        let inner = message("m", Some("t")).with_tenant("acme");
        let tenant = StreamRequest::new(StreamRequestPayload::Request(inner));
        let acme = Opening::Input {
            task_id: Some("t"),
            tenant: Some("acme"),
        };
        assert_eq!(opening(&tenant), acme);
        assert_eq!(opening(&tenant.clone().with_tenant("other")), {
            Opening::Input {
                task_id: Some("t"),
                tenant: Some("other"),
            }
        });
    }

    /// A first request with no message is input, so a server answers it with
    /// the rejection it is, whether or not its updates name a task.
    #[tokio::test]
    async fn a_first_request_of_artifact_updates_is_input_to_the_task_it_names() {
        let first = updates(vec![update("t"), update("")]);
        let (script, _events) = Script::new(vec![Ok(task("t"))]);
        open_with(&script, &first).await.unwrap();
        assert_eq!(script.log().len(), 2);
        assert_eq!(script.log()[0], ("downlink", subscribe("t")));

        let first = updates(vec![update("")]);
        let (script, _events) = Script::new(vec![Ok(declined())]);
        let mut session = open_with(&script, &first).await.unwrap();
        assert_eq!(script.log(), [("uplink", first.clone())]);
        assert_eq!(session.next().await.unwrap().unwrap(), declined());
        assert!(session.next().await.is_none());

        // Accepted, it would have no task to be input to.
        let (script, _events) = Script::new(vec![Ok(task("t"))]);
        let error = open_with(&script, &first).await.err().unwrap();
        assert_eq!(error.code, a2a::error_code::INVALID_AGENT_RESPONSE);
    }

    /// A first request the agent declines is the whole session, as on gRPC:
    /// its rejection, then the end.
    #[tokio::test]
    async fn a_first_request_that_is_declined_ends_the_session() {
        let (script, _events) = Script::new(vec![Ok(declined())]);
        let mut session = open_with(&script, &request(Some("t"))).await.unwrap();
        assert_eq!(session.next().await.unwrap().unwrap(), declined());
        assert!(session.next().await.is_none());
        assert!(session.send(request(None)).await.is_err());
    }

    /// A call that fails, or is answered with something that is neither a task
    /// nor a rejection, fails the opening.
    #[tokio::test]
    async fn an_uplink_that_cannot_be_answered_fails_the_opening() {
        let (script, _events) = Script::new(vec![Err(failure("down"))]);
        let error = open_with(&script, &request(Some("t"))).await.err().unwrap();
        assert_eq!(error.message, "down");

        let message = StreamResponse::Message(Message::new(Role::Agent, vec![]));
        let (script, _events) = Script::new(vec![Ok(message)]);
        let error = open_with(&script, &request(Some("t"))).await.err().unwrap();
        assert_eq!(error.code, a2a::error_code::INVALID_AGENT_RESPONSE);
    }

    /// A subscription is a session of its task: a request that names none is
    /// for it.
    #[tokio::test]
    async fn a_subscription_binds_its_session_to_its_task() {
        let (script, _events) = Script::new(vec![Ok(declined())]);
        let mut session = open_with(&script, &subscribe("t")).await.unwrap();
        session.send(request(None)).await.unwrap();
        assert_eq!(session.next().await.unwrap().unwrap(), declined());
        assert_eq!(script.log()[1], ("uplink", request(Some("t"))));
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
            let Some(Ok(StreamResponse::Error(error))) = session.next().await else {
                panic!("not rejected");
            };
            assert_eq!(error.code, "INVALID_ARGUMENT");
            assert_eq!(error.task_id.as_deref(), Some("t"));
            assert_eq!(error.reference_id.as_deref(), reference);
        }
        assert_eq!(script.log().len(), 1);
    }

    /// Ids that a request leaves out, or leaves empty, are the task's, in its
    /// message and in each of its artifact updates.
    #[test]
    fn a_request_is_given_the_id_of_the_task_it_leaves_out() {
        assert_eq!(bind(request(None), "t").unwrap(), request(Some("t")));
        assert_eq!(bind(request(Some("")), "t").unwrap(), request(Some("t")));
        assert_eq!(bind(request(Some("t")), "t").unwrap(), request(Some("t")));

        let bound = bind(updates(vec![update(""), update("t")]), "t");
        assert_eq!(bound.unwrap(), updates(vec![update("t"), update("t")]));
    }
}
