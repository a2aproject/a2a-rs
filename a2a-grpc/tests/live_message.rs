// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! `SendLiveMessage` over gRPC (A2A 1.1, §3.1.12): the client's live session
//! against the default handler, and the call's ends. The exchange's rules are
//! tested in `a2a-server/tests/live_message.rs`.
#![cfg(feature = "unstable-1-1")]

use std::sync::Arc;

use a2a::*;
use a2a_client::A2AClient;
use a2a_grpc::{GrpcHandler, GrpcTransport};
use a2a_pb::proto;
use a2a_pb::proto::a2a_service_client::A2aServiceClient;
use a2a_pb::proto::a2a_service_server::A2aServiceServer;
use a2a_server::{
    Admission, AgentExecutor, DefaultRequestHandler, Delivery, ExecutorContext, InMemoryTaskStore,
    InputView,
};
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use prost::Message as _;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_stream::wrappers::TcpListenerStream;

/// Bounds a wait, so a call that never answers fails the test.
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Works, answers each message after the first with `echo:<n>`, completes on
/// `done`, and declines a message that starts with `reject`.
struct Echo;

/// The tenant each request of a task reached the agent with.
static TENANTS: std::sync::Mutex<Vec<(String, Option<String>)>> = std::sync::Mutex::new(Vec::new());

fn tenants_of(task_id: &str) -> Vec<Option<String>> {
    let seen = TENANTS.lock().unwrap();
    let of_task = seen.iter().filter(|(task, _)| task == task_id);
    of_task.map(|(_, tenant)| tenant.clone()).collect()
}

impl AgentExecutor for Echo {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        TENANTS
            .lock()
            .unwrap()
            .push((ctx.task_id.clone(), ctx.tenant.clone()));
        let ids = (ctx.task_id, ctx.context_id);
        // Working first, then one answer for each input, until `done`.
        let state = (ctx.inputs, ids, 0u32, false);
        stream::unfold(state, |(mut inputs, ids, count, started)| async move {
            let update = |state, text: Option<String>| {
                let mut status = TaskStatus::new(state);
                status.message = text.map(|text| Message::new(Role::Agent, vec![Part::text(text)]));
                let update = TaskStatusUpdateEvent::new(&ids.0, &ids.1, status);
                Ok(StreamResponse::StatusUpdate(update))
            };
            if !started {
                let event = update(TaskState::Working, None);
                return Some((event, (inputs, ids, count, true)));
            }
            let input = inputs.recv().await?;
            let seen = (ids.0.clone(), input.tenant.clone());
            TENANTS.lock().unwrap().push(seen);
            let text = input.message.as_ref().and_then(Message::text);
            if text == Some("done") {
                // Done: the stream ends after the terminal state.
                let event = update(TaskState::Completed, None);
                return Some((event, (inputs, ids, count, true)));
            }
            let event = update(TaskState::Working, Some(format!("echo:{}", count + 1)));
            Some((event, (inputs, ids, count + 1, true)))
        })
        .boxed()
    }

    fn cancel(&self, _: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        stream::empty().boxed()
    }

    fn admit(&self, input: &InputView<'_>) -> Admission {
        let text = input.message().and_then(Message::text).unwrap_or_default();
        if text.starts_with("reject") {
            return Admission::Decline(A2AError::invalid_params("rejected"));
        }
        Admission::Accept(Delivery::Live)
    }
}

/// A gRPC server over the default handler, and its address.
async fn serve() -> String {
    let capabilities = AgentCapabilities::default().with_streaming(true);
    let versions = [A2AVersion::V1_0, A2AVersion::V1_1];
    let handler = DefaultRequestHandler::new(Echo, InMemoryTaskStore::new())
        .with_capabilities(capabilities)
        .with_protocol_versions(versions);
    let service = A2aServiceServer::new(GrpcHandler::new(Arc::new(handler)));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let incoming = TcpListenerStream::new(listener);
    tokio::spawn(async move {
        let server = tonic::transport::Server::builder().add_service(service);
        server.serve_with_incoming(incoming).await.unwrap()
    });
    address
}

async fn client(address: String) -> A2AClient<GrpcTransport> {
    let transport = GrpcTransport::connect(address).await.unwrap();
    A2AClient::new(transport).with_version(A2AVersion::V1_1)
}

fn say(text: &str) -> StreamRequest {
    let message = Message::new(Role::User, vec![Part::text(text)]);
    StreamRequest::new(StreamRequestPayload::Request(SendMessageRequest::new(
        message,
    )))
}

/// The next event of the downlink, which the test waits for.
async fn next(session: &mut a2a_client::LiveSession) -> StreamResponse {
    let item = timeout(std::time::Duration::from_secs(30), session.next()).await;
    item.expect("timed out")
        .expect("the downlink ended")
        .unwrap()
}

fn echo(event: &StreamResponse) -> Option<&str> {
    match event {
        StreamResponse::StatusUpdate(update) => update.status.message.as_ref()?.text(),
        _ => None,
    }
}

/// A session sends requests after the first and reads the downlink; the
/// server ends the call at the terminal state; a declined request is a
/// `StreamError` and the session goes on.
#[tokio::test]
async fn a_session_exchanges_requests_until_the_task_is_terminal() {
    let client = client(serve().await).await;
    let mut session = client.send_live_message(&say("hello")).await.unwrap();
    let StreamResponse::Task(task) = next(&mut session).await else {
        panic!("the downlink does not open with the task");
    };
    assert_eq!(task.history.as_ref().map(Vec::len), Some(1));

    session.send(say("one")).await.unwrap();
    let mut texts = Vec::new();
    while texts.is_empty() {
        texts.extend(echo(&next(&mut session).await).map(str::to_owned));
    }
    assert_eq!(texts, ["echo:1"]);

    // A declined request is in-band: the next request is still served.
    session.send(say("reject this")).await.unwrap();
    let StreamResponse::Error(error) = next(&mut session).await else {
        panic!("not a stream error");
    };
    assert_eq!(error.code, "INVALID_ARGUMENT");
    assert_eq!(error.task_id.as_deref(), Some(task.id.as_str()));
    session.send(say("two")).await.unwrap();
    while echo(&next(&mut session).await) != Some("echo:2") {}

    session.send(say("done")).await.unwrap();
    let rest: Vec<_> = session.collect().await;
    let last = rest.last().unwrap().as_ref().unwrap();
    assert!(
        matches!(last, StreamResponse::StatusUpdate(u) if u.status.state == TaskState::Completed),
        "{rest:?}"
    );
}

/// A half-close ends the uplink only: the server goes on until the task is
/// terminal, and the session sends nothing more.
#[tokio::test]
async fn a_half_close_leaves_the_downlink_open() {
    let address = serve().await;
    let client = client(address.clone()).await;
    let mut session = client.send_live_message(&say("hello")).await.unwrap();
    let StreamResponse::Task(task) = next(&mut session).await else {
        panic!("the downlink does not open with the task");
    };
    session.send(say("one")).await.unwrap();
    session.close_uplink();
    let error = session.send(say("two")).await.unwrap_err();
    assert_eq!(error.code, error_code::INVALID_REQUEST);
    while echo(&next(&mut session).await) != Some("echo:1") {}

    // The call is still open: the task's cancellation reaches the session,
    // which then ends.
    let cancel = client.cancel_task(&CancelTaskRequest::new(&task.id)).await;
    assert_eq!(cancel.unwrap().status.state, TaskState::Canceled);
    let rest: Vec<_> = session.collect().await;
    let last = rest.last().unwrap().as_ref().unwrap();
    assert!(
        matches!(last, StreamResponse::StatusUpdate(u) if u.status.state == TaskState::Canceled),
        "{rest:?}"
    );
}

/// A session opens with `subscribe`, which a client at 1.0 cannot send.
#[tokio::test]
async fn a_session_can_open_with_subscribe_at_1_1_only() {
    let address = serve().await;
    let client = client(address.clone()).await;
    let started = client.send_live_message(&say("hello")).await.unwrap();
    let mut started = started;
    let StreamResponse::Task(task) = next(&mut started).await else {
        panic!("the downlink does not open with the task");
    };

    let subscribe = SubscribeToTaskRequest::new(&task.id);
    let attach = StreamRequest::new(StreamRequestPayload::Subscribe(subscribe));
    let mut attached = client.send_live_message(&attach).await.unwrap();
    let StreamResponse::Task(snapshot) = next(&mut attached).await else {
        panic!("the downlink does not open with the task");
    };
    assert_eq!(snapshot.id, task.id);
    // A later subscribe is rejected, and the exchange stays open.
    attached.send(attach.clone()).await.unwrap();
    assert!(matches!(
        next(&mut attached).await,
        StreamResponse::Error(_)
    ));

    let transport = GrpcTransport::connect(address).await.unwrap();
    let old = A2AClient::new(transport);
    let error = old.send_live_message(&attach).await.err().unwrap();
    assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
}

/// What the raw service does with a call: a request of an unknown kind is
/// rejected and the call stays open; a half-close before any request ends the
/// call; a 1.0 caller is refused.
#[tokio::test]
async fn the_service_ends_and_refuses_calls_as_specified() {
    let address = serve().await;
    let mut raw = A2aServiceClient::connect(address).await.unwrap();
    let call = |version: &str, requests: BoxStream<'static, proto::StreamRequest>| {
        let mut request = tonic::Request::new(requests);
        request
            .metadata_mut()
            .insert("a2a-version", version.parse().unwrap());
        request
    };

    let nothing = stream::empty().boxed();
    let mut downlink = raw
        .send_live_message(call("1.1", nothing))
        .await
        .unwrap()
        .into_inner();
    assert!(downlink.next().await.is_none());

    let refused = raw
        .send_live_message(call("1.0", stream::empty().boxed()))
        .await;
    assert_eq!(
        refused.err().unwrap().code(),
        tonic::Code::FailedPrecondition
    );

    // The first request opens the call; a payload of an unknown kind follows.
    let first = pbconv_request(&say("hello"));
    let unknown = proto::StreamRequest::default();
    let requests = stream::iter([first, unknown])
        .chain(stream::pending())
        .boxed();
    let mut downlink = raw
        .send_live_message(call("1.1", requests))
        .await
        .unwrap()
        .into_inner();
    let first = downlink.next().await.unwrap().unwrap();
    assert!(matches!(
        first.payload,
        Some(proto::stream_response::Payload::Task(_))
    ));
    let rejected = loop {
        let event = downlink.next().await.unwrap().unwrap();
        if let Some(proto::stream_response::Payload::Error(error)) = event.payload {
            break error;
        }
    };
    assert_eq!(rejected.code, "INVALID_ARGUMENT");
}

/// The tenant of the selected interface is the tenant of every request of
/// the session, whatever the caller put on the request itself (§8.3.2).
#[tokio::test]
async fn the_interfaces_tenant_replaces_the_callers_on_every_request() {
    let client = client(serve().await).await.with_tenant("iface");
    let chosen = |text: &str| {
        let message = Message::new(Role::User, vec![Part::text(text)]);
        let request = SendMessageRequest::new(message).with_tenant("caller-chosen");
        StreamRequest::new(StreamRequestPayload::Request(request)).with_tenant("caller-chosen")
    };
    let mut session = client.send_live_message(&chosen("hello")).await.unwrap();
    let StreamResponse::Task(task) = next(&mut session).await else {
        panic!("the downlink does not open with the task");
    };
    session.send(chosen("one")).await.unwrap();
    while echo(&next(&mut session).await) != Some("echo:1") {}
    let iface = Some("iface".to_owned());
    assert_eq!(tenants_of(&task.id), [iface.clone(), iface]);
}

/// A first request that the agent declines, or whose generation guard
/// fails, is one `StreamError`: the call itself is fine, and it then ends
/// with status OK (A2A#2592).
#[tokio::test]
async fn a_declined_opening_is_a_stream_error_and_the_call_ends_ok() {
    let client = client(serve().await).await;
    let mut started = client.send_live_message(&say("hello")).await.unwrap();
    let StreamResponse::Task(task) = next(&mut started).await else {
        panic!("the downlink does not open with the task");
    };
    let to_task = |text: &str, configuration: SendMessageConfiguration| {
        let message = Message::new(Role::User, vec![Part::text(text)]).with_task_id(&task.id);
        let request = SendMessageRequest::new(message).with_configuration(configuration);
        StreamRequest::new(StreamRequestPayload::Request(request))
    };

    let declined = to_task("reject me", SendMessageConfiguration::default());
    let mut session = client.send_live_message(&declined).await.unwrap();
    let StreamResponse::Error(error) = next(&mut session).await else {
        panic!("not a stream error");
    };
    assert_eq!(error.code, "INVALID_ARGUMENT");
    assert_eq!(error.task_id.as_deref(), Some(task.id.as_str()));
    assert!(session.next().await.is_none());

    let stale = SendMessageConfiguration::default().with_if_generation_match(0);
    let mut session = client
        .send_live_message(&to_task("hi", stale))
        .await
        .unwrap();
    let StreamResponse::Error(error) = next(&mut session).await else {
        panic!("not a stream error");
    };
    assert_eq!(error.code, "ABORTED");
    assert!(session.next().await.is_none());

    // A task that does not exist is a failure of the call.
    let missing = SubscribeToTaskRequest::new("missing");
    let missing = StreamRequest::new(StreamRequestPayload::Subscribe(missing));
    let error = client.send_live_message(&missing).await.err().unwrap();
    assert_eq!(error.code, error_code::TASK_NOT_FOUND);
}

/// Once the server has ended the call, a request is refused instead of
/// waiting for a call that is gone.
#[tokio::test]
async fn a_request_after_the_call_ended_is_refused() {
    let client = client(serve().await).await;
    let mut session = client.send_live_message(&say("hello")).await.unwrap();
    let StreamResponse::Task(_) = next(&mut session).await else {
        panic!("the downlink does not open with the task");
    };
    session.send(say("done")).await.unwrap();
    while timeout(TIMEOUT, session.next()).await.unwrap().is_some() {}
    let refused = timeout(TIMEOUT, async {
        loop {
            if let Err(error) = session.send(say("late")).await {
                break error;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(refused.code, error_code::INVALID_REQUEST);
}

/// A first request of a kind the server does not know is rejected, in-band
/// and with no task to name, and the call waits for one that binds it
/// (§3.2.3).
#[tokio::test]
async fn an_unknown_first_request_is_rejected_and_the_call_goes_on() {
    let mut raw = A2aServiceClient::connect(serve().await).await.unwrap();
    let (uplink, requests) = tokio::sync::mpsc::channel(4);
    uplink.send(proto::StreamRequest::default()).await.unwrap();
    let mut request = tonic::Request::new(tokio_stream::wrappers::ReceiverStream::new(requests));
    request
        .metadata_mut()
        .insert("a2a-version", "1.1".parse().unwrap());
    let mut downlink = raw.send_live_message(request).await.unwrap().into_inner();

    let first = timeout(TIMEOUT, downlink.next()).await.unwrap();
    let Some(proto::stream_response::Payload::Error(error)) = first.unwrap().unwrap().payload
    else {
        panic!("the call does not open with the rejection");
    };
    assert_eq!(error.code, "INVALID_ARGUMENT");
    assert!(error.task_id.is_empty());

    // One that does not convert, here a message request with no message, is
    // rejected the same way.
    let no_message = proto::stream_request::Payload::Request(proto::SendMessageRequest::default());
    let violating = proto::StreamRequest {
        payload: Some(no_message),
        ..Default::default()
    };
    uplink.send(violating).await.unwrap();
    let second = timeout(TIMEOUT, downlink.next()).await.unwrap();
    let Some(proto::stream_response::Payload::Error(error)) = second.unwrap().unwrap().payload
    else {
        panic!("the call does not answer the request that does not convert");
    };
    assert_eq!(error.code, "INVALID_ARGUMENT");
    assert!(error.message.contains("message"), "{}", error.message);

    uplink.send(pbconv_request(&say("hello"))).await.unwrap();
    let bound = timeout(TIMEOUT, downlink.next()).await.unwrap();
    assert!(matches!(
        bound.unwrap().unwrap().payload,
        Some(proto::stream_response::Payload::Task(_))
    ));
}

/// A request that does not decode, or that is over the size the server
/// reads, leaves the stream out of step: the call ends with that status, and
/// the requests after it are not read as requests of their own.
#[tokio::test]
async fn a_request_that_does_not_decode_ends_the_call() {
    let not_utf8 = vec![0x0a, 0x02, 0xff, 0xfe];
    ends_with_status(not_utf8, tonic::Code::Internal).await;
    let over_the_limit = vec![0; 5 * 1024 * 1024];
    ends_with_status(over_the_limit, tonic::Code::OutOfRange).await;
}

async fn ends_with_status(bad: Vec<u8>, code: tonic::Code) {
    let channel = tonic::transport::Endpoint::from_shared(serve().await).unwrap();
    let mut grpc = tonic::client::Grpc::new(channel.connect().await.unwrap());
    grpc.ready().await.unwrap();
    let (uplink, requests) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
    let first = pbconv_request(&say("hello")).encode_to_vec();
    uplink.send(first).await.unwrap();
    let mut request = tonic::Request::new(tokio_stream::wrappers::ReceiverStream::new(requests));
    request
        .metadata_mut()
        .insert("a2a-version", "1.1".parse().unwrap());
    let path = "/lf.a2a.v1.A2AService/SendLiveMessage".parse().unwrap();
    let mut downlink = grpc
        .streaming(request, path, RawCodec)
        .await
        .unwrap()
        .into_inner();
    let first = timeout(TIMEOUT, downlink.message()).await.unwrap();
    assert!(first.unwrap().is_some());

    uplink.send(bad).await.unwrap();
    for number in 0..4 {
        let later = pbconv_request(&say(&format!("later {number}"))).encode_to_vec();
        let _ = uplink.send(later).await;
    }
    let ended = loop {
        match timeout(TIMEOUT, downlink.message()).await.unwrap() {
            Ok(Some(event)) => assert!(
                !matches!(
                    event.payload,
                    Some(proto::stream_response::Payload::Error(_))
                ),
                "{event:?}"
            ),
            Ok(None) => panic!("the call ended without a status"),
            Err(status) => break status,
        }
    };
    assert_eq!(ended.code(), code, "{ended:?}");
}

/// Sends bytes as they are, and reads the service's answers.
struct RawCodec;
struct RawEncoder;
struct ResponseDecoder;

impl tonic::codec::Encoder for RawEncoder {
    type Item = Vec<u8>;
    type Error = tonic::Status;

    fn encode(
        &mut self,
        item: Vec<u8>,
        dst: &mut tonic::codec::EncodeBuf<'_>,
    ) -> Result<(), tonic::Status> {
        prost::bytes::BufMut::put_slice(dst, &item);
        Ok(())
    }
}

impl tonic::codec::Decoder for ResponseDecoder {
    type Item = proto::StreamResponse;
    type Error = tonic::Status;

    fn decode(
        &mut self,
        src: &mut tonic::codec::DecodeBuf<'_>,
    ) -> Result<Option<proto::StreamResponse>, tonic::Status> {
        let response = prost::Message::decode(src);
        response
            .map(Some)
            .map_err(|error| tonic::Status::internal(error.to_string()))
    }
}

impl tonic::codec::Codec for RawCodec {
    type Encode = Vec<u8>;
    type Decode = proto::StreamResponse;
    type Encoder = RawEncoder;
    type Decoder = ResponseDecoder;

    fn encoder(&mut self) -> RawEncoder {
        RawEncoder
    }

    fn decoder(&mut self) -> ResponseDecoder {
        ResponseDecoder
    }
}

fn pbconv_request(request: &StreamRequest) -> proto::StreamRequest {
    a2a_pb::pbconv::to_proto_stream_request(request)
}
