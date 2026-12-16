// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use a2a::jsonrpc::methods;
use a2a::{A2AError, StreamResponse};
use a2a_pb::pbconv;
use a2a_pb::proto;
use a2a_pb::proto::a2a_service_server::A2aService;
use a2a_server::RequestHandler;
use a2a_server::middleware::{CallContext, negotiate_version};
use futures::StreamExt;
use tokio_stream::Stream;

use crate::errors::a2a_error_to_status;

type BoxStreamResult<T> = Pin<Box<dyn Stream<Item = Result<T, tonic::Status>> + Send + 'static>>;

/// gRPC server handler — wraps a `RequestHandler` as a tonic gRPC service.
///
/// This bridges the transport-agnostic `RequestHandler` interface to the
/// tonic-generated `A2AService` server trait. Proto ↔ native type conversions
/// are handled through `a2a_pb::pbconv`.
pub struct GrpcHandler<H: RequestHandler> {
    handler: Arc<H>,
}

impl<H: RequestHandler> GrpcHandler<H> {
    pub fn new(handler: Arc<H>) -> Self {
        GrpcHandler { handler }
    }
}

/// Extract service params from gRPC request metadata.
fn extract_service_params(
    metadata: &tonic::metadata::MetadataMap,
) -> a2a_server::middleware::ServiceParams {
    let mut params = std::collections::HashMap::new();
    for kv in metadata.iter() {
        match kv {
            tonic::metadata::KeyAndValueRef::Ascii(key, value) => {
                if let Ok(v) = value.to_str() {
                    params
                        .entry(key.as_str().to_string())
                        .or_insert_with(Vec::new)
                        .push(v.to_string());
                }
            }
            tonic::metadata::KeyAndValueRef::Binary(_, _) => {}
        }
    }
    params
}

/// The `grpc-timeout` a call carries: up to 8 digits and a unit (gRPC over
/// HTTP/2). A malformed one is ignored.
fn grpc_timeout(metadata: &tonic::metadata::MetadataMap) -> Option<Duration> {
    let value = metadata.get("grpc-timeout")?.to_str().ok()?;
    let (amount, unit) = value.split_at(value.len().checked_sub(1)?);
    if amount.is_empty() || amount.len() > 8 || !amount.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let amount: u64 = amount.parse().ok()?;
    Some(match unit {
        "H" => Duration::from_secs(amount * 60 * 60),
        "M" => Duration::from_secs(amount * 60),
        "S" => Duration::from_secs(amount),
        "m" => Duration::from_millis(amount),
        "u" => Duration::from_micros(amount),
        "n" => Duration::from_nanos(amount),
        _ => return None,
    })
}

impl<H: RequestHandler> GrpcHandler<H> {
    /// The request's [`CallContext`], after §3.6.2 version negotiation on
    /// the `A2A-Version` read from metadata (§10.2), as the HTTP bindings do.
    /// Its deadline is the call's `grpc-timeout` from now.
    #[allow(clippy::result_large_err)]
    fn call_context(
        &self,
        metadata: &tonic::metadata::MetadataMap,
        method: &str,
    ) -> Result<CallContext, tonic::Status> {
        let params = extract_service_params(metadata);
        let version = negotiate_version(&params, self.handler.supported_versions())
            .map_err(|error| a2a_error_to_status(&error))?;
        let ctx = CallContext::new(method, params).with_version(version);
        let deadline = grpc_timeout(metadata)
            .and_then(|timeout| tokio::time::Instant::now().checked_add(timeout));
        Ok(match deadline {
            Some(deadline) => ctx.with_deadline(deadline),
            None => ctx,
        })
    }
}

#[allow(clippy::result_large_err)]
fn map_proto_stream_item(
    item: Result<StreamResponse, A2AError>,
) -> Result<proto::StreamResponse, tonic::Status> {
    match item {
        Ok(response) => Ok(pbconv::to_proto_stream_response(&response)),
        Err(error) => Err(a2a_error_to_status(&error)),
    }
}

/// One request of a live exchange. One that does not convert is an error of
/// its own, which the exchange rejects without ending.
fn read_stream_request(request: &proto::StreamRequest) -> Result<a2a::StreamRequest, A2AError> {
    match pbconv::from_proto_stream_request(request) {
        Ok(Some(request)) => Ok(request),
        Ok(None) => Err(A2AError::invalid_params(
            "unrecognised stream request payload",
        )),
        Err(violation) => Err(pbconv::invalid_request(violation)),
    }
}

/// `events`, until `failure` brings a status: the call ends with it.
fn until_failure(
    events: BoxStreamResult<proto::StreamResponse>,
    failure: tokio::sync::oneshot::Receiver<tonic::Status>,
) -> BoxStreamResult<proto::StreamResponse> {
    let state = (events, Some(failure), false);
    Box::pin(futures::stream::unfold(
        state,
        |(mut events, failure, ended)| async move {
            if ended {
                return None;
            }
            let Some(mut waiting) = failure else {
                let item = events.next().await?;
                return Some((item, (events, None, false)));
            };
            tokio::select! {
                biased;
                status = &mut waiting => match status {
                    Ok(status) => Some((Err(status), (events, None, true))),
                    // The uplink ended without failing.
                    Err(_) => {
                        let item = events.next().await?;
                        Some((item, (events, None, false)))
                    }
                },
                item = events.next() => item.map(|item| (item, (events, Some(waiting), false))),
            }
        },
    ))
}

/// A request that fails conversion is the caller's: `INVALID_ARGUMENT`.
fn send_message_request(
    request: &proto::SendMessageRequest,
) -> Result<a2a::SendMessageRequest, tonic::Status> {
    pbconv::from_proto_send_message_request(request)
        .map_err(|violation| a2a_error_to_status(&pbconv::invalid_request(violation)))
}

#[tonic::async_trait]
impl<H: RequestHandler> A2aService for GrpcHandler<H> {
    async fn send_message(
        &self,
        request: tonic::Request<proto::SendMessageRequest>,
    ) -> Result<tonic::Response<proto::SendMessageResponse>, tonic::Status> {
        let ctx = self.call_context(request.metadata(), methods::SEND_MESSAGE)?;
        let native_req = send_message_request(request.get_ref())?;
        let result = self
            .handler
            .send_message(&ctx, native_req)
            .await
            .map_err(|e| a2a_error_to_status(&e))?;
        Ok(tonic::Response::new(
            pbconv::to_proto_send_message_response(&result),
        ))
    }

    type SendStreamingMessageStream = BoxStreamResult<proto::StreamResponse>;

    async fn send_streaming_message(
        &self,
        request: tonic::Request<proto::SendMessageRequest>,
    ) -> Result<tonic::Response<Self::SendStreamingMessageStream>, tonic::Status> {
        let ctx = self.call_context(request.metadata(), methods::SEND_STREAMING_MESSAGE)?;
        let native_req = send_message_request(request.get_ref())?;
        let stream = self
            .handler
            .send_streaming_message(&ctx, native_req)
            .await
            .map_err(|e| a2a_error_to_status(&e))?;
        let proto_stream = stream.map(map_proto_stream_item);
        Ok(tonic::Response::new(Box::pin(proto_stream)))
    }

    async fn get_task(
        &self,
        request: tonic::Request<proto::GetTaskRequest>,
    ) -> Result<tonic::Response<proto::Task>, tonic::Status> {
        let ctx = self.call_context(request.metadata(), methods::GET_TASK)?;
        let native_req = pbconv::from_proto_get_task_request(request.get_ref());
        let result = self
            .handler
            .get_task(&ctx, native_req)
            .await
            .map_err(|e| a2a_error_to_status(&e))?;
        Ok(tonic::Response::new(pbconv::to_proto_task(&result)))
    }

    async fn list_tasks(
        &self,
        request: tonic::Request<proto::ListTasksRequest>,
    ) -> Result<tonic::Response<proto::ListTasksResponse>, tonic::Status> {
        let ctx = self.call_context(request.metadata(), methods::LIST_TASKS)?;
        let native_req = pbconv::from_proto_list_tasks_request(request.get_ref());
        let result = self
            .handler
            .list_tasks(&ctx, native_req)
            .await
            .map_err(|e| a2a_error_to_status(&e))?;
        Ok(tonic::Response::new(pbconv::to_proto_list_tasks_response(
            &result,
        )))
    }

    async fn cancel_task(
        &self,
        request: tonic::Request<proto::CancelTaskRequest>,
    ) -> Result<tonic::Response<proto::Task>, tonic::Status> {
        let ctx = self.call_context(request.metadata(), methods::CANCEL_TASK)?;
        let native_req = pbconv::from_proto_cancel_task_request(request.get_ref());
        let result = self
            .handler
            .cancel_task(&ctx, native_req)
            .await
            .map_err(|e| a2a_error_to_status(&e))?;
        Ok(tonic::Response::new(pbconv::to_proto_task(&result)))
    }

    type SubscribeToTaskStream = BoxStreamResult<proto::StreamResponse>;

    async fn subscribe_to_task(
        &self,
        request: tonic::Request<proto::SubscribeToTaskRequest>,
    ) -> Result<tonic::Response<Self::SubscribeToTaskStream>, tonic::Status> {
        let ctx = self.call_context(request.metadata(), methods::SUBSCRIBE_TO_TASK)?;
        let native_req = pbconv::from_proto_subscribe_to_task_request(request.get_ref());
        let stream = self
            .handler
            .subscribe_to_task(&ctx, native_req)
            .await
            .map_err(|e| a2a_error_to_status(&e))?;
        let proto_stream = stream.map(map_proto_stream_item);
        Ok(tonic::Response::new(Box::pin(proto_stream)))
    }

    type SendLiveMessageStream = BoxStreamResult<proto::StreamResponse>;

    /// A 1.1 method, served by [`RequestHandler::send_live`]. The call ends
    /// with status OK when the downlink does, at a terminal state; the
    /// client's half-close ends the uplink only (A2A#2592).
    async fn send_live_message(
        &self,
        request: tonic::Request<tonic::Streaming<proto::StreamRequest>>,
    ) -> Result<tonic::Response<Self::SendLiveMessageStream>, tonic::Status> {
        let ctx = self.call_context(request.metadata(), methods::SEND_LIVE_MESSAGE)?;
        // A request that does not decode leaves the stream out of step, so
        // the call ends with its status; the requests that follow would
        // only be misread.
        let (broken, failure) = tokio::sync::oneshot::channel();
        let uplink = request
            .into_inner()
            .scan(Some(broken), |broken, item| {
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
        let downlink = self
            .handler
            .send_live(&ctx, uplink)
            .await
            .map_err(|e| a2a_error_to_status(&e))?;
        let downlink = Box::pin(downlink.map(map_proto_stream_item));
        Ok(tonic::Response::new(until_failure(downlink, failure)))
    }

    async fn create_task_push_notification_config(
        &self,
        request: tonic::Request<proto::TaskPushNotificationConfig>,
    ) -> Result<tonic::Response<proto::TaskPushNotificationConfig>, tonic::Status> {
        let ctx = self.call_context(request.metadata(), methods::CREATE_PUSH_CONFIG)?;
        let native_req =
            pbconv::from_proto_create_task_push_notification_config_request(request.get_ref());
        let result = self
            .handler
            .create_push_config(&ctx, native_req)
            .await
            .map_err(|e| a2a_error_to_status(&e))?;
        Ok(tonic::Response::new(
            pbconv::to_proto_task_push_notification_config(&result),
        ))
    }

    async fn get_task_push_notification_config(
        &self,
        request: tonic::Request<proto::GetTaskPushNotificationConfigRequest>,
    ) -> Result<tonic::Response<proto::TaskPushNotificationConfig>, tonic::Status> {
        let ctx = self.call_context(request.metadata(), methods::GET_PUSH_CONFIG)?;
        let native_req =
            pbconv::from_proto_get_task_push_notification_config_request(request.get_ref());
        let result = self
            .handler
            .get_push_config(&ctx, native_req)
            .await
            .map_err(|e| a2a_error_to_status(&e))?;
        Ok(tonic::Response::new(
            pbconv::to_proto_task_push_notification_config(&result),
        ))
    }

    async fn list_task_push_notification_configs(
        &self,
        request: tonic::Request<proto::ListTaskPushNotificationConfigsRequest>,
    ) -> Result<tonic::Response<proto::ListTaskPushNotificationConfigsResponse>, tonic::Status>
    {
        let ctx = self.call_context(request.metadata(), methods::LIST_PUSH_CONFIGS)?;
        let native_req =
            pbconv::from_proto_list_task_push_notification_configs_request(request.get_ref());
        let result = self
            .handler
            .list_push_configs(&ctx, native_req)
            .await
            .map_err(|e| a2a_error_to_status(&e))?;
        Ok(tonic::Response::new(
            pbconv::to_proto_list_task_push_notification_configs_response(&result),
        ))
    }

    async fn get_extended_agent_card(
        &self,
        request: tonic::Request<proto::GetExtendedAgentCardRequest>,
    ) -> Result<tonic::Response<proto::AgentCard>, tonic::Status> {
        let ctx = self.call_context(request.metadata(), methods::GET_EXTENDED_AGENT_CARD)?;
        let native_req = pbconv::from_proto_get_extended_agent_card_request(request.get_ref());
        let result = self
            .handler
            .get_extended_agent_card(&ctx, native_req)
            .await
            .map_err(|e| a2a_error_to_status(&e))?;
        Ok(tonic::Response::new(pbconv::to_proto_agent_card(&result)))
    }

    async fn delete_task_push_notification_config(
        &self,
        request: tonic::Request<proto::DeleteTaskPushNotificationConfigRequest>,
    ) -> Result<tonic::Response<()>, tonic::Status> {
        let ctx = self.call_context(request.metadata(), methods::DELETE_PUSH_CONFIG)?;
        let native_req =
            pbconv::from_proto_delete_task_push_notification_config_request(request.get_ref());
        self.handler
            .delete_push_config(&ctx, native_req)
            .await
            .map_err(|e| a2a_error_to_status(&e))?;
        Ok(tonic::Response::new(()))
    }
}

#[cfg(test)]
mod tests {
    use a2a::A2AVersion;
    use a2a_server::handler::DefaultRequestHandler;
    use a2a_server::task_store::InMemoryTaskStore;

    use super::*;

    #[test]
    fn test_extract_service_params_empty() {
        let metadata = tonic::metadata::MetadataMap::new();
        let params = extract_service_params(&metadata);
        assert!(params.is_empty());
    }

    #[test]
    fn test_extract_service_params_ascii() {
        let mut metadata = tonic::metadata::MetadataMap::new();
        metadata.insert("x-custom", "value1".parse().unwrap());
        metadata.insert("x-another", "value2".parse().unwrap());
        let params = extract_service_params(&metadata);
        assert_eq!(params.get("x-custom").unwrap(), &vec!["value1".to_string()]);
        assert_eq!(
            params.get("x-another").unwrap(),
            &vec!["value2".to_string()]
        );
    }

    /// A client that sends one entry per value, as the Go client does.
    #[test]
    fn test_extract_service_params_repeated_entries() {
        let mut metadata = tonic::metadata::MetadataMap::new();
        metadata.append("a2a-extensions", "urn:a".parse().unwrap());
        metadata.append("a2a-extensions", "urn:b".parse().unwrap());
        let params = extract_service_params(&metadata);
        assert_eq!(
            params.get("a2a-extensions").unwrap(),
            &vec!["urn:a".to_string(), "urn:b".to_string()]
        );
    }

    /// A call that a status breaks ends with it, and with nothing after.
    #[tokio::test]
    async fn a_call_ends_with_the_status_that_broke_it() {
        let (broken, failure) = tokio::sync::oneshot::channel();
        let events = Box::pin(futures::stream::pending());
        let mut call = until_failure(events, failure);
        broken.send(tonic::Status::out_of_range("too big")).unwrap();
        let ended = call.next().await.unwrap();
        assert_eq!(ended.unwrap_err().code(), tonic::Code::OutOfRange);
        let after = futures::FutureExt::now_or_never(call.next());
        assert!(
            matches!(after, Some(None)),
            "the call goes on after its end"
        );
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

    fn grpc_handler(versions: &[A2AVersion]) -> GrpcHandler<DefaultRequestHandler> {
        let handler = DefaultRequestHandler::new(WorkingExecutor, InMemoryTaskStore::new());
        // Serving another version than 1.0 needs the unstable-1-1 feature.
        #[cfg(feature = "unstable-1-1")]
        let handler = handler.with_protocol_versions(versions.iter().copied());
        assert_eq!(handler.supported_versions(), versions);
        GrpcHandler::new(Arc::new(handler))
    }

    fn metadata_with_version(version: &str) -> tonic::metadata::MetadataMap {
        let mut metadata = tonic::metadata::MetadataMap::new();
        metadata.insert("a2a-version", version.parse().unwrap());
        metadata
    }

    #[test]
    fn test_call_context_negotiates_against_the_handler() {
        let v1_1 = metadata_with_version("1.1");
        let status = grpc_handler(&[A2AVersion::V1_0])
            .call_context(&v1_1, methods::GET_TASK)
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);

        let v1_0 = grpc_handler(&[A2AVersion::V1_0]);
        let ctx = v1_0
            .call_context(&metadata_with_version("1.0"), methods::GET_TASK)
            .unwrap();
        assert_eq!(ctx.version, A2AVersion::V1_0);
        assert_eq!(ctx.method, methods::GET_TASK);
        let empty = v1_0.call_context(&tonic::metadata::MetadataMap::new(), methods::GET_TASK);
        assert!(empty.is_err(), "an absent version is 0.3");
    }

    #[cfg(feature = "unstable-1-1")]
    #[test]
    fn test_call_context_negotiates_1_1_when_served() {
        let both = grpc_handler(&[A2AVersion::V1_0, A2AVersion::V1_1]);
        let ctx = both
            .call_context(&metadata_with_version("1.1"), methods::GET_TASK)
            .unwrap();
        assert_eq!(ctx.version, A2AVersion::V1_1);
        let ctx = both
            .call_context(&metadata_with_version("1.0"), methods::GET_TASK)
            .unwrap();
        assert_eq!(ctx.version, A2AVersion::V1_0);
    }

    #[tokio::test]
    async fn test_rpc_rejects_a_version_the_handler_does_not_serve() {
        let mut request = tonic::Request::new(proto::GetTaskRequest {
            id: "missing".to_string(),
            ..Default::default()
        });
        *request.metadata_mut() = metadata_with_version("1.1");
        let status = grpc_handler(&[A2AVersion::V1_0])
            .get_task(request)
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    }

    fn req<T>(message: T, version: Option<&str>) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        if let Some(version) = version {
            *request.metadata_mut() = metadata_with_version(version);
        }
        request
    }

    /// A negotiated version gets past the gate to the executor.
    #[tokio::test]
    async fn test_a_supported_version_reaches_the_executor() {
        let handler = grpc_handler(&[A2AVersion::V1_0]);
        let send = pbconv::to_proto_send_message_request(&a2a::SendMessageRequest::new(
            a2a::Message::new(a2a::Role::User, vec![a2a::Part::text("hi")]),
        ));
        let response = handler.send_message(req(send, Some("1.0"))).await;
        let Some(proto::send_message_response::Payload::Task(task)) =
            response.unwrap().into_inner().payload
        else {
            panic!("expected a task");
        };
        let cancel = proto::CancelTaskRequest {
            id: task.id,
            ..Default::default()
        };
        let canceled = handler.cancel_task(req(cancel, Some("1.0"))).await;
        let state = canceled.unwrap().into_inner().status.unwrap().state;
        assert_eq!(state, proto::TaskState::Canceled as i32);
    }

    /// Sends a message for a WORKING task with history and a timeline, and
    /// returns it as the send's `task_view` shapes it.
    async fn send_with_view(
        handler: &GrpcHandler<DefaultRequestHandler>,
        version: &str,
        view: proto::TaskView,
    ) -> proto::Task {
        let mut send = pbconv::to_proto_send_message_request(&a2a::SendMessageRequest::new(
            a2a::Message::new(a2a::Role::User, vec![a2a::Part::text("hi")]),
        ));
        send.configuration = Some(proto::SendMessageConfiguration {
            task_view: view as i32,
            ..Default::default()
        });
        let response = handler.send_message(req(send, Some(version))).await;
        match response.unwrap().into_inner().payload {
            Some(proto::send_message_response::Payload::Task(task)) => task,
            other => panic!("expected a task, got {other:?}"),
        }
    }

    /// Whether `task` has history and a timeline.
    #[allow(deprecated)]
    fn has_history_and_timeline(task: &proto::Task) -> (bool, bool) {
        (!task.history.is_empty(), !task.timeline.is_empty())
    }

    /// A 1.0 caller has no views: a summary still has the history.
    #[tokio::test]
    async fn test_a_view_from_a_1_0_caller_is_ignored() {
        let handler = grpc_handler(&[A2AVersion::V1_0]);
        let task = send_with_view(&handler, "1.0", proto::TaskView::Summary).await;
        assert_eq!(has_history_and_timeline(&task), (true, false));
        let get = proto::GetTaskRequest {
            id: task.id,
            view: proto::TaskView::Summary as i32,
            ..Default::default()
        };
        let task = handler.get_task(req(get, Some("1.0"))).await.unwrap();
        assert_eq!(has_history_and_timeline(task.get_ref()), (true, false));
    }

    /// The views of SendMessage, GetTask and ListTasks reach the handler.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn test_the_views_shape_what_a_1_1_caller_gets() {
        let handler = grpc_handler(&[A2AVersion::V1_0, A2AVersion::V1_1]);
        let summary = send_with_view(&handler, "1.1", proto::TaskView::Summary).await;
        assert_eq!(has_history_and_timeline(&summary), (false, false));
        let full = send_with_view(&handler, "1.1", proto::TaskView::Unspecified).await;
        assert_eq!(has_history_and_timeline(&full), (true, true));

        for (view, expected) in [
            (proto::TaskView::Unspecified, (true, true)),
            (proto::TaskView::Summary, (false, false)),
        ] {
            let get = proto::GetTaskRequest {
                id: full.id.clone(),
                view: view as i32,
                ..Default::default()
            };
            let task = handler.get_task(req(get, Some("1.1"))).await.unwrap();
            assert_eq!(
                has_history_and_timeline(task.get_ref()),
                expected,
                "{view:?}"
            );
        }

        // No view lists no timeline; a full view does.
        for (view, expected) in [
            (proto::TaskView::Unspecified, (true, false)),
            (proto::TaskView::Full, (true, true)),
        ] {
            let list = proto::ListTasksRequest {
                view: view as i32,
                ..Default::default()
            };
            let page = handler.list_tasks(req(list, Some("1.1"))).await.unwrap();
            let tasks = &page.get_ref().tasks;
            assert_eq!(tasks.len(), 2);
            for task in tasks {
                assert_eq!(has_history_and_timeline(task), expected, "{view:?}");
            }
        }
    }

    #[test]
    fn test_grpc_timeout_is_read_in_every_unit() {
        for (value, expected) in [
            ("3S", Some(Duration::from_secs(3))),
            ("2M", Some(Duration::from_secs(120))),
            ("1H", Some(Duration::from_secs(3600))),
            ("1500m", Some(Duration::from_millis(1500))),
            ("7u", Some(Duration::from_micros(7))),
            ("9n", Some(Duration::from_nanos(9))),
            ("99999999H", Some(Duration::from_secs(99_999_999 * 3600))),
            ("123456789S", None),
            ("+5S", None),
            ("5s", None),
            ("5", None),
            ("S", None),
            ("", None),
        ] {
            let mut metadata = tonic::metadata::MetadataMap::new();
            metadata.insert("grpc-timeout", value.parse().unwrap());
            assert_eq!(grpc_timeout(&metadata), expected, "{value:?}");
        }
        assert_eq!(grpc_timeout(&tonic::metadata::MetadataMap::new()), None);
    }

    /// A call's deadline is its `grpc-timeout` from when it arrives.
    #[tokio::test(start_paused = true)]
    async fn test_the_call_deadline_is_its_grpc_timeout_from_now() {
        let handler = grpc_handler(&[A2AVersion::V1_0]);
        let mut request = req(proto::GetTaskRequest::default(), Some("1.0"));
        let ctx = handler.call_context(request.metadata(), methods::GET_TASK);
        assert_eq!(ctx.unwrap().deadline, None);
        request.set_timeout(Duration::from_secs(3));
        let ctx = handler.call_context(request.metadata(), methods::GET_TASK);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        assert_eq!(ctx.unwrap().deadline, Some(deadline));
    }

    /// A 1.1 long-poll returns a second before the call's deadline.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test(start_paused = true)]
    async fn test_a_long_poll_returns_before_the_calls_deadline() {
        let handler = grpc_handler(&[A2AVersion::V1_0, A2AVersion::V1_1]);
        let task = send_with_view(&handler, "1.1", proto::TaskView::Unspecified).await;
        let get = proto::GetTaskRequest {
            id: task.id.clone(),
            current_generation: Some(task.generation),
            ..Default::default()
        };
        let mut request = req(get, Some("1.1"));
        request.set_timeout(Duration::from_secs(3));
        let start = tokio::time::Instant::now();
        let polled = handler.get_task(request).await.unwrap();
        assert_eq!(polled.get_ref().generation, task.generation);
        let waited = start.elapsed();
        let expected = Duration::from_secs(2);
        assert!(
            waited >= expected && waited < expected + Duration::from_millis(100),
            "{waited:?}"
        );
    }

    /// Every RPC negotiates before it reads the request.
    #[tokio::test]
    async fn test_every_rpc_rejects_an_unsupported_or_missing_version() {
        fn check<T: std::fmt::Debug>(rpc: &str, result: Result<T, tonic::Status>) {
            let status = result.expect_err(rpc);
            assert_eq!(status.code(), tonic::Code::FailedPrecondition, "{rpc}");
            let error = crate::errors::status_to_a2a_error(&status);
            assert_eq!(error.code, a2a::error_code::VERSION_NOT_SUPPORTED, "{rpc}");
        }
        let handler = grpc_handler(&[A2AVersion::V1_0]);
        for version in [Some("9.9"), None] {
            check(
                "SendMessage",
                handler.send_message(req(Default::default(), version)).await,
            );
            check(
                "SendStreamingMessage",
                handler
                    .send_streaming_message(req(Default::default(), version))
                    .await
                    .map(|_| ()),
            );
            check(
                "GetTask",
                handler.get_task(req(Default::default(), version)).await,
            );
            check(
                "ListTasks",
                handler.list_tasks(req(Default::default(), version)).await,
            );
            check(
                "CancelTask",
                handler.cancel_task(req(Default::default(), version)).await,
            );
            check(
                "SubscribeToTask",
                handler
                    .subscribe_to_task(req(Default::default(), version))
                    .await
                    .map(|_| ()),
            );
            check(
                "CreateTaskPushNotificationConfig",
                handler
                    .create_task_push_notification_config(req(Default::default(), version))
                    .await,
            );
            check(
                "GetTaskPushNotificationConfig",
                handler
                    .get_task_push_notification_config(req(Default::default(), version))
                    .await,
            );
            check(
                "ListTaskPushNotificationConfigs",
                handler
                    .list_task_push_notification_configs(req(Default::default(), version))
                    .await,
            );
            check(
                "GetExtendedAgentCard",
                handler
                    .get_extended_agent_card(req(Default::default(), version))
                    .await,
            );
            check(
                "DeleteTaskPushNotificationConfig",
                handler
                    .delete_task_push_notification_config(req(Default::default(), version))
                    .await,
            );
        }
    }
}
