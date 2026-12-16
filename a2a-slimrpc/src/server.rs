// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

#[cfg(feature = "unstable-1-1")]
use a2a::StreamRequest;
use a2a::{A2AError, Message, StreamResponse};
use a2a_pb::pbconv;
use a2a_pb::proto;
use a2a_server::RequestHandler;
use a2a_server::middleware::{CallContext, negotiate_version};
use futures::StreamExt;
#[cfg(feature = "unstable-1-1")]
use futures::future::FusedFuture;
#[cfg(feature = "unstable-1-1")]
use futures::stream::BoxStream;
#[cfg(feature = "unstable-1-1")]
use tokio::sync::oneshot;

#[cfg(feature = "unstable-1-1")]
use crate::common::METHOD_SEND_LIVE_MESSAGE;
use crate::common::{
    A2A_COLLABORATIVE_CHANNEL_SERVICE, A2A_SLIMRPC_SERVICE, METHOD_CANCEL_TASK, METHOD_COLLABORATE,
    METHOD_CREATE_PUSH_CONFIG, METHOD_DELETE_PUSH_CONFIG, METHOD_GET_EXTENDED_AGENT_CARD,
    METHOD_GET_PUSH_CONFIG, METHOD_GET_TASK, METHOD_LIST_PUSH_CONFIGS, METHOD_LIST_TASKS,
    METHOD_SEND_MESSAGE, METHOD_SEND_STREAMING_MESSAGE, METHOD_SUBSCRIBE_TO_TASK,
    context_to_service_params, decode_proto_request, encode_proto_message,
};
use crate::errors::a2a_error_to_rpc_error;

type HandlerFuture<T> = Pin<Box<dyn Future<Output = Result<T, A2AError>> + Send>>;

/// Registers A2A request handling methods on a `slim_rpc::Server`.
pub struct SlimRpcHandler<H: RequestHandler> {
    handler: Arc<H>,
}

impl<H: RequestHandler> SlimRpcHandler<H> {
    pub fn new(handler: Arc<H>) -> Self {
        Self { handler }
    }

    pub fn register(&self, server: &slim_rpc::Server) {
        register_unary_unary::<H, proto::SendMessageRequest, _, _, _, _>(
            server,
            self.handler.clone(),
            METHOD_SEND_MESSAGE,
            "SendMessageRequest",
            pbconv::from_proto_send_message_request,
            |handler, ctx, request| {
                Box::pin(async move {
                    // A request that fails conversion is the caller's.
                    let request = request.map_err(pbconv::invalid_request)?;
                    handler.send_message(&ctx, request).await
                })
            },
            |response| encode_proto_message(&pbconv::to_proto_send_message_response(response)),
        );

        register_unary_stream_send_message(server, self.handler.clone());

        #[cfg(feature = "unstable-1-1")]
        register_stream_stream_send_live_message(server, self.handler.clone());

        register_unary_unary::<H, proto::GetTaskRequest, _, _, _, _>(
            server,
            self.handler.clone(),
            METHOD_GET_TASK,
            "GetTaskRequest",
            pbconv::from_proto_get_task_request,
            |handler, ctx, request| Box::pin(async move { handler.get_task(&ctx, request).await }),
            |response| encode_proto_message(&pbconv::to_proto_task(response)),
        );

        register_unary_unary::<H, proto::ListTasksRequest, _, _, _, _>(
            server,
            self.handler.clone(),
            METHOD_LIST_TASKS,
            "ListTasksRequest",
            pbconv::from_proto_list_tasks_request,
            |handler, ctx, request| {
                Box::pin(async move { handler.list_tasks(&ctx, request).await })
            },
            |response| encode_proto_message(&pbconv::to_proto_list_tasks_response(response)),
        );

        register_unary_unary::<H, proto::CancelTaskRequest, _, _, _, _>(
            server,
            self.handler.clone(),
            METHOD_CANCEL_TASK,
            "CancelTaskRequest",
            pbconv::from_proto_cancel_task_request,
            |handler, ctx, request| {
                Box::pin(async move { handler.cancel_task(&ctx, request).await })
            },
            |response| encode_proto_message(&pbconv::to_proto_task(response)),
        );

        register_unary_stream_subscribe_to_task(server, self.handler.clone());

        register_unary_unary::<H, proto::TaskPushNotificationConfig, _, _, _, _>(
            server,
            self.handler.clone(),
            METHOD_CREATE_PUSH_CONFIG,
            "TaskPushNotificationConfig",
            pbconv::from_proto_create_task_push_notification_config_request,
            |handler, ctx, request| {
                Box::pin(async move { handler.create_push_config(&ctx, request).await })
            },
            |response| {
                encode_proto_message(&pbconv::to_proto_task_push_notification_config(response))
            },
        );

        register_unary_unary::<H, proto::GetTaskPushNotificationConfigRequest, _, _, _, _>(
            server,
            self.handler.clone(),
            METHOD_GET_PUSH_CONFIG,
            "GetTaskPushNotificationConfigRequest",
            pbconv::from_proto_get_task_push_notification_config_request,
            |handler, ctx, request| {
                Box::pin(async move { handler.get_push_config(&ctx, request).await })
            },
            |response| {
                encode_proto_message(&pbconv::to_proto_task_push_notification_config(response))
            },
        );

        register_unary_unary::<H, proto::ListTaskPushNotificationConfigsRequest, _, _, _, _>(
            server,
            self.handler.clone(),
            METHOD_LIST_PUSH_CONFIGS,
            "ListTaskPushNotificationConfigsRequest",
            pbconv::from_proto_list_task_push_notification_configs_request,
            |handler, ctx, request| {
                Box::pin(async move { handler.list_push_configs(&ctx, request).await })
            },
            |response| {
                encode_proto_message(
                    &pbconv::to_proto_list_task_push_notification_configs_response(response),
                )
            },
        );

        register_unary_unary::<H, proto::GetExtendedAgentCardRequest, _, _, _, _>(
            server,
            self.handler.clone(),
            METHOD_GET_EXTENDED_AGENT_CARD,
            "GetExtendedAgentCardRequest",
            pbconv::from_proto_get_extended_agent_card_request,
            |handler, ctx, request| {
                Box::pin(async move { handler.get_extended_agent_card(&ctx, request).await })
            },
            |response| encode_proto_message(&pbconv::to_proto_agent_card(response)),
        );

        register_unary_unary::<H, proto::DeleteTaskPushNotificationConfigRequest, _, _, _, _>(
            server,
            self.handler.clone(),
            METHOD_DELETE_PUSH_CONFIG,
            "DeleteTaskPushNotificationConfigRequest",
            pbconv::from_proto_delete_task_push_notification_config_request,
            |handler, ctx, request| {
                Box::pin(async move {
                    handler.delete_push_config(&ctx, request).await?;
                    Ok(())
                })
            },
            |_| vec![0],
        );
    }
}

/// Register `server` as a **listen-only** `Collaborate` participant (see the
/// SLIMRPC collaborative channel extension spec): `on_message` is invoked for
/// every inbound `Message` on any `Collaborate` session this app is a member of.
/// This participant sends nothing of its own — its reply stream is empty, which
/// per the spec signals non-participation on the send side without affecting its
/// ability to receive.
///
/// Independent of [`SlimRpcHandler`]/`RequestHandler` — `Collaborate` is a
/// broadcast channel rather than a request/response operation, so this takes a
/// plain callback instead.
pub fn register_collaborate<F>(server: &slim_rpc::Server, on_message: F)
where
    F: Fn(Message) + Send + Sync + 'static,
{
    let on_message = Arc::new(on_message);
    server.register_stream_stream::<_, Vec<u8>, Vec<u8>, _, _>(
        A2A_COLLABORATIVE_CHANNEL_SERVICE,
        METHOD_COLLABORATE,
        move |mut stream: slim_rpc::DecodedStream<Vec<u8>>, _context: slim_rpc::Context| {
            let on_message = on_message.clone();
            async move {
                // Drain the broadcast concurrently with returning the (empty)
                // reply stream below, so this member's non-participation is
                // visible immediately rather than only after the session ends.
                tokio::spawn(async move {
                    while let Some(item) = stream.next().await {
                        match collaborate_message(item) {
                            Ok(message) => on_message(message),
                            Err(error) => {
                                // The reason carries text the peer chose: `?`
                                // escapes control characters, the cap bounds
                                // the line.
                                let reason = error.to_string();
                                let reason = capped(&reason);
                                tracing::warn!(?reason, "dropping a Collaborate message");
                            }
                        }
                    }
                });
                Ok(futures::stream::empty::<Result<Vec<u8>, slim_rpc::RpcError>>())
            }
        },
    );
}

/// The most characters of a dropped message's reason that reach the log.
const MAX_LOGGED_REASON_CHARS: usize = 256;

/// One broadcast item as a `Message`, or why it cannot be delivered: the
/// stream failed, the bytes do not decode, or the message fails conversion.
fn collaborate_message(
    item: Result<Vec<u8>, slim_rpc::RpcError>,
) -> Result<Message, slim_rpc::RpcError> {
    let proto_message = decode_proto_request::<proto::Message>(item?, "Message")?;
    pbconv::from_proto_message(&proto_message).map_err(|violation| {
        slim_rpc::RpcError::invalid_argument(format!(
            "{} (message {})",
            pbconv::invalid_request(violation).message,
            proto_message.message_id
        ))
    })
}

fn capped(text: &str) -> &str {
    text.char_indices()
        .nth(MAX_LOGGED_REASON_CHARS)
        .map_or(text, |(end, _)| &text[..end])
}

/// The request's [`CallContext`], after the §3.6.2 version negotiation the
/// other bindings apply.
fn call_context<H: RequestHandler>(
    handler: &H,
    context: &slim_rpc::Context,
    method: &str,
) -> Result<CallContext, slim_rpc::RpcError> {
    let params = context_to_service_params(context);
    let version = negotiate_version(&params, handler.supported_versions())
        .map_err(|error| a2a_error_to_rpc_error(&error))?;
    Ok(CallContext::new(method, params).with_version(version))
}

fn register_unary_unary<H, ReqProto, ReqNative, ResNative, DecodeReq, EncodeRes>(
    server: &slim_rpc::Server,
    handler: Arc<H>,
    method_name: &'static str,
    request_name: &'static str,
    decode_req: DecodeReq,
    call: impl Fn(Arc<H>, CallContext, ReqNative) -> HandlerFuture<ResNative> + Send + Sync + 'static,
    encode_res: EncodeRes,
) where
    H: RequestHandler,
    ReqProto: prost::Message + Default + Send + 'static,
    ReqNative: Send + 'static,
    ResNative: Send + 'static,
    DecodeReq: Fn(&ReqProto) -> ReqNative + Send + Sync + 'static,
    EncodeRes: Fn(&ResNative) -> Vec<u8> + Send + Sync + 'static,
{
    let decode_req = Arc::new(decode_req);
    let call = Arc::new(call);
    let encode_res = Arc::new(encode_res);

    server.register_unary_unary(
        A2A_SLIMRPC_SERVICE,
        method_name,
        move |request: Vec<u8>, context: slim_rpc::Context| {
            let handler = handler.clone();
            let decode_req = decode_req.clone();
            let call = call.clone();
            let encode_res = encode_res.clone();

            async move {
                let ctx = call_context(handler.as_ref(), &context, method_name)?;
                let proto_request = decode_proto_request::<ReqProto>(request, request_name)?;
                let request = decode_req(&proto_request);
                let response = call(handler, ctx, request)
                    .await
                    .map_err(|error| a2a_error_to_rpc_error(&error))?;
                Ok(encode_res(&response))
            }
        },
    );
}

fn register_unary_stream_send_message<H>(server: &slim_rpc::Server, handler: Arc<H>)
where
    H: RequestHandler,
{
    server.register_unary_stream(
        A2A_SLIMRPC_SERVICE,
        METHOD_SEND_STREAMING_MESSAGE,
        move |request: Vec<u8>, context: slim_rpc::Context| {
            let handler = handler.clone();

            async move {
                let ctx = call_context(handler.as_ref(), &context, METHOD_SEND_STREAMING_MESSAGE)?;
                let proto_request = decode_proto_request::<proto::SendMessageRequest>(
                    request,
                    "SendMessageRequest",
                )?;
                let request = pbconv::from_proto_send_message_request(&proto_request).map_err(
                    |violation| a2a_error_to_rpc_error(&pbconv::invalid_request(violation)),
                )?;
                let stream = handler
                    .send_streaming_message(&ctx, request)
                    .await
                    .map_err(|error| a2a_error_to_rpc_error(&error))?;

                Ok(stream.map(map_stream_response))
            }
        },
    );
}

fn register_unary_stream_subscribe_to_task<H>(server: &slim_rpc::Server, handler: Arc<H>)
where
    H: RequestHandler,
{
    server.register_unary_stream(
        A2A_SLIMRPC_SERVICE,
        METHOD_SUBSCRIBE_TO_TASK,
        move |request: Vec<u8>, context: slim_rpc::Context| {
            let handler = handler.clone();

            async move {
                let ctx = call_context(handler.as_ref(), &context, METHOD_SUBSCRIBE_TO_TASK)?;
                let proto_request = decode_proto_request::<proto::SubscribeToTaskRequest>(
                    request,
                    "SubscribeToTaskRequest",
                )?;
                let request = pbconv::from_proto_subscribe_to_task_request(&proto_request);
                let stream = handler
                    .subscribe_to_task(&ctx, request)
                    .await
                    .map_err(|error| a2a_error_to_rpc_error(&error))?;

                Ok(stream.map(map_stream_response))
            }
        },
    );
}

/// `SendLiveMessage` (A2A 1.1), served by [`RequestHandler::send_live`]. The
/// call ends with status OK when the downlink does, at a terminal state; the
/// client's half-close ends the uplink only (A2A#2592).
#[cfg(feature = "unstable-1-1")]
fn register_stream_stream_send_live_message<H>(server: &slim_rpc::Server, handler: Arc<H>)
where
    H: RequestHandler,
{
    server.register_stream_stream::<_, Vec<u8>, Vec<u8>, _, _>(
        A2A_SLIMRPC_SERVICE,
        METHOD_SEND_LIVE_MESSAGE,
        move |requests: slim_rpc::DecodedStream<Vec<u8>>, context: slim_rpc::Context| {
            let handler = handler.clone();

            async move {
                let ctx = call_context(handler.as_ref(), &context, METHOD_SEND_LIVE_MESSAGE)?;
                // A request that does not decode leaves the stream out of
                // step, so the call ends with its status; the requests that
                // follow would only be misread.
                let (broken, failure) = oneshot::channel();
                let uplink = requests
                    .scan(Some(broken), |broken, item| {
                        let item = item.and_then(|bytes| {
                            decode_proto_request::<proto::StreamRequest>(bytes, "StreamRequest")
                        });
                        futures::future::ready(match item {
                            Ok(request) => Some(read_stream_request(&request)),
                            Err(status) => {
                                if let Some(broken) = broken.take() {
                                    let _ = broken.send(status);
                                }
                                None
                            }
                        })
                    })
                    .boxed();
                let downlink = handler
                    .send_live(&ctx, uplink)
                    .await
                    .map_err(|error| a2a_error_to_rpc_error(&error))?;
                Ok(until_failure(
                    downlink.map(map_stream_response).boxed(),
                    failure,
                ))
            }
        },
    );
}

/// One request of a live exchange. One that does not convert is an error of
/// its own, which the exchange rejects without ending.
#[cfg(feature = "unstable-1-1")]
fn read_stream_request(request: &proto::StreamRequest) -> Result<StreamRequest, A2AError> {
    match pbconv::from_proto_stream_request(request) {
        Ok(Some(request)) => Ok(request),
        Ok(None) => Err(A2AError::invalid_params(
            "unrecognised stream request payload",
        )),
        Err(violation) => Err(pbconv::invalid_request(violation)),
    }
}

/// `events`, until `failure` brings a status: the call ends with it. A
/// `failure` that is dropped, the uplink having ended without failing, leaves
/// the events to go on alone.
#[cfg(feature = "unstable-1-1")]
fn until_failure(
    events: BoxStream<'static, Result<Vec<u8>, slim_rpc::RpcError>>,
    failure: oneshot::Receiver<slim_rpc::RpcError>,
) -> BoxStream<'static, Result<Vec<u8>, slim_rpc::RpcError>> {
    let state = (events, futures::FutureExt::fuse(failure), false);
    futures::stream::unfold(state, |(mut events, mut failure, ended)| async move {
        if ended {
            return None;
        }
        loop {
            tokio::select! {
                biased;
                status = &mut failure, if !failure.is_terminated() => {
                    if let Ok(status) = status {
                        return Some((Err(status), (events, failure, true)));
                    }
                }
                item = events.next() => {
                    return item.map(|item| (item, (events, failure, false)));
                }
            }
        }
    })
    .boxed()
}

fn map_stream_response(
    response: Result<StreamResponse, A2AError>,
) -> Result<Vec<u8>, slim_rpc::RpcError> {
    response
        .map(|response| encode_proto_message(&pbconv::to_proto_stream_response(&response)))
        .map_err(|error| a2a_error_to_rpc_error(&error))
}

#[cfg(test)]
mod tests {
    use a2a::{A2AVersion, StreamResponse};
    use a2a_server::handler::DefaultRequestHandler;
    use a2a_server::task_store::InMemoryTaskStore;

    use super::*;

    #[test]
    fn collaborate_message_says_why_an_item_is_dropped() {
        let reason = |item| collaborate_message(item).unwrap_err().to_string();

        let stream_error = slim_rpc::RpcError::internal("stream broke");
        assert_eq!(reason(Err(stream_error)), "stream broke");

        let undecodable = reason(Ok(vec![0xff]));
        assert!(
            undecodable.contains("invalid Message payload"),
            "{undecodable}"
        );

        let empty_part = proto::Message {
            message_id: "m1".to_string(),
            parts: vec![proto::Part::default()],
            ..Default::default()
        };
        assert_eq!(
            reason(Ok(encode_proto_message(&empty_part))),
            "parts[0]: must have one of: text, raw, url, data (message m1)"
        );
    }

    #[test]
    fn capped_cuts_on_a_character_boundary() {
        let long = "\u{e9}".repeat(MAX_LOGGED_REASON_CHARS + 1);
        assert_eq!(capped(&long).chars().count(), MAX_LOGGED_REASON_CHARS);
        assert_eq!(capped("short"), "short");
    }

    /// A call that a status breaks ends with it, and with nothing after.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn a_call_ends_with_the_status_that_broke_it() {
        let (broken, failure) = oneshot::channel();
        let events = futures::stream::pending().boxed();
        let mut call = until_failure(events, failure);
        broken
            .send(slim_rpc::RpcError::out_of_range("too big"))
            .unwrap();
        let ended = call.next().await.unwrap();
        assert_eq!(ended.unwrap_err().code(), slim_rpc::RpcCode::OutOfRange);
        let after = futures::FutureExt::now_or_never(call.next());
        assert!(
            matches!(after, Some(None)),
            "the call goes on after its end"
        );
    }

    /// An uplink that ends without failing leaves the events to go on.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn a_call_goes_on_when_the_uplink_ends_without_failing() {
        let (broken, failure) = oneshot::channel();
        drop(broken);
        let events = futures::stream::iter([Ok(vec![1]), Ok(vec![2])]).boxed();
        let items: Vec<_> = until_failure(events, failure).collect().await;
        assert_eq!(items.len(), 2);
    }

    /// Leaves each task WORKING, so it exists and can be canceled.
    struct WorkingExecutor;

    impl a2a_server::AgentExecutor for WorkingExecutor {
        fn execute(
            &self,
            ctx: a2a_server::executor::ExecutorContext,
        ) -> futures::stream::BoxStream<'static, Result<StreamResponse, A2AError>> {
            let working = StreamResponse::StatusUpdate(a2a::TaskStatusUpdateEvent::new(
                ctx.task_id,
                ctx.context_id,
                a2a::TaskStatus::new(a2a::TaskState::Working),
            ));
            Box::pin(futures::stream::once(async move { Ok(working) }))
        }

        fn cancel(
            &self,
            _ctx: a2a_server::executor::ExecutorContext,
        ) -> futures::stream::BoxStream<'static, Result<StreamResponse, A2AError>> {
            Box::pin(futures::stream::empty())
        }
    }

    fn handler(versions: &[A2AVersion]) -> DefaultRequestHandler {
        let handler = DefaultRequestHandler::new(WorkingExecutor, InMemoryTaskStore::new());
        // Serving another version than 1.0 needs the unstable-1-1 feature.
        #[cfg(feature = "unstable-1-1")]
        let handler = handler.with_protocol_versions(versions.iter().copied());
        assert_eq!(handler.supported_versions(), versions);
        handler
    }

    fn context(metadata: &[(&str, &str)]) -> slim_rpc::Context {
        let metadata = metadata
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        slim_rpc::Context::for_rpc(None, None).with_message_metadata(metadata)
    }

    #[test]
    fn test_call_context_negotiates_against_the_handler() {
        let method = METHOD_SEND_STREAMING_MESSAGE;
        let v1_0 = handler(&[A2AVersion::V1_0]);
        for metadata in [
            &[][..],
            &[("a2a-version", "1.1")],
            &[("a2a-version", "99.0")],
        ] {
            let error = call_context(&v1_0, &context(metadata), method).unwrap_err();
            assert_eq!(
                error.code(),
                slim_rpc::RpcCode::FailedPrecondition,
                "{metadata:?}"
            );
            assert!(
                error.to_string().contains("version not supported"),
                "{error}"
            );
        }

        let ctx = call_context(&v1_0, &context(&[("A2A-Version", "1.0")]), method).unwrap();
        assert_eq!(ctx.version, A2AVersion::V1_0);
        assert_eq!(ctx.method, method);
    }

    #[cfg(feature = "unstable-1-1")]
    #[test]
    fn test_call_context_negotiates_1_1_when_served() {
        let both = handler(&[A2AVersion::V1_0, A2AVersion::V1_1]);
        let metadata = context(&[("a2a-version", "1.1")]);
        let ctx = call_context(&both, &metadata, METHOD_SEND_STREAMING_MESSAGE).unwrap();
        assert_eq!(ctx.version, A2AVersion::V1_1);
    }

    /// A negotiated context carries a request through to the executor.
    #[tokio::test]
    async fn test_a_negotiated_context_reaches_the_executor() {
        let v1_0 = handler(&[A2AVersion::V1_0]);
        let metadata = context(&[("a2a-version", "1.0")]);
        let ctx = call_context(&v1_0, &metadata, METHOD_SEND_MESSAGE).unwrap();
        let request = a2a::SendMessageRequest::new(Message::new(
            a2a::Role::User,
            vec![a2a::Part::text("hi")],
        ));
        let a2a::SendMessageResponse::Task(task) = v1_0.send_message(&ctx, request).await.unwrap()
        else {
            panic!("expected a task");
        };
        let cancel = a2a::CancelTaskRequest::new(task.id);
        let canceled = v1_0.cancel_task(&ctx, cancel).await.unwrap();
        assert_eq!(canceled.status.state, a2a::TaskState::Canceled);
    }

    #[test]
    fn test_slimrpc_handler_new() {
        let _ = SlimRpcHandler::new(Arc::new(handler(&[A2AVersion::V1_0])));
    }
}
