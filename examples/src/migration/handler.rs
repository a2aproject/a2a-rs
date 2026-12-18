// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! A handler that wraps another, as a 1.0 deployment might to count calls,
//! ported to the call context of 1.1.

// --8<-- [start:imports]
use std::sync::atomic::{AtomicUsize, Ordering};

use a2a::event::{StreamRequest, StreamResponse};
use a2a::*;
use a2a_server::middleware::negotiate_version;
use a2a_server::{CallContext, RequestHandler, ServiceParams};
use async_trait::async_trait;
use futures::stream::BoxStream;
// --8<-- [end:imports]

/// Counts the calls to the handler it wraps.
pub struct Counted<H> {
    inner: H,
    calls: AtomicUsize,
}

impl<H> Counted<H> {
    pub fn new(inner: H) -> Self {
        Counted {
            inner,
            calls: AtomicUsize::new(0),
        }
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl<H: RequestHandler> RequestHandler for Counted<H> {
    // --8<-- [start:forward]
    fn supported_versions(&self) -> &[A2AVersion] {
        self.inner.supported_versions()
    }

    async fn send_live(
        &self,
        ctx: &CallContext,
        uplink: BoxStream<'static, Result<StreamRequest, A2AError>>,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.send_live(ctx, uplink).await
    }

    async fn open_live(
        &self,
        ctx: &CallContext,
        first: StreamRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.open_live(ctx, first).await
    }

    async fn live_input(
        &self,
        ctx: &CallContext,
        request: Result<StreamRequest, A2AError>,
    ) -> Result<StreamResponse, A2AError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.live_input(ctx, request).await
    }
    // --8<-- [end:forward]

    // --8<-- [start:method]
    async fn send_message(
        &self,
        ctx: &CallContext,
        req: SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.send_message(ctx, req).await
    }
    // --8<-- [end:method]

    async fn send_streaming_message(
        &self,
        ctx: &CallContext,
        req: SendMessageRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.send_streaming_message(ctx, req).await
    }

    async fn get_task(&self, ctx: &CallContext, req: GetTaskRequest) -> Result<Task, A2AError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.get_task(ctx, req).await
    }

    async fn list_tasks(
        &self,
        ctx: &CallContext,
        req: ListTasksRequest,
    ) -> Result<ListTasksResponse, A2AError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.list_tasks(ctx, req).await
    }

    async fn cancel_task(
        &self,
        ctx: &CallContext,
        req: CancelTaskRequest,
    ) -> Result<Task, A2AError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.cancel_task(ctx, req).await
    }

    async fn subscribe_to_task(
        &self,
        ctx: &CallContext,
        req: SubscribeToTaskRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.subscribe_to_task(ctx, req).await
    }

    async fn create_push_config(
        &self,
        ctx: &CallContext,
        req: TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.create_push_config(ctx, req).await
    }

    async fn get_push_config(
        &self,
        ctx: &CallContext,
        req: GetTaskPushNotificationConfigRequest,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.get_push_config(ctx, req).await
    }

    async fn list_push_configs(
        &self,
        ctx: &CallContext,
        req: ListTaskPushNotificationConfigsRequest,
    ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.list_push_configs(ctx, req).await
    }

    async fn delete_push_config(
        &self,
        ctx: &CallContext,
        req: DeleteTaskPushNotificationConfigRequest,
    ) -> Result<(), A2AError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.delete_push_config(ctx, req).await
    }

    async fn get_extended_agent_card(
        &self,
        ctx: &CallContext,
        req: GetExtendedAgentCardRequest,
    ) -> Result<AgentCard, A2AError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.get_extended_agent_card(ctx, req).await
    }
}

// --8<-- [start:context]
/// What a transport does before it calls a handler: take the version the
/// request asks for from `A2A-Version`, and build the context.
pub fn context_for(
    method: &str,
    params: ServiceParams,
    handler: &impl RequestHandler,
) -> Result<CallContext, A2AError> {
    let version = negotiate_version(&params, handler.supported_versions())?;
    Ok(CallContext::new(method, params).with_version(version))
}
// --8<-- [end:context]

#[cfg(test)]
mod tests {
    use a2a::error_code;
    use a2a::event::StreamRequestPayload;
    use a2a_server::{DefaultRequestHandler, InMemoryTaskStore};

    use super::*;
    use crate::EchoExecutor;

    fn params(version: Option<&str>) -> ServiceParams {
        let mut params = ServiceParams::new();
        if let Some(version) = version {
            params.insert("A2A-Version".to_string(), vec![version.to_string()]);
        }
        params
    }

    fn default_handler() -> Counted<DefaultRequestHandler> {
        Counted::new(DefaultRequestHandler::new(
            EchoExecutor,
            InMemoryTaskStore::new(),
        ))
    }

    #[tokio::test]
    async fn the_default_handler_serves_1_0_and_refuses_every_other_version() {
        let handler = default_handler();
        for ok in ["1.0", "1", "1.0.1"] {
            let ctx = context_for("GetTask", params(Some(ok)), &handler).unwrap();
            assert_eq!(ctx.version, A2AVersion::V1_0, "{ok}");
        }
        // 1.0 servers took any 1.x as 1.0; 1.1 asks for an exact version.
        for refused in [Some("1.1"), Some("1.2"), Some("0.3"), Some("2.0"), None] {
            let error = context_for("GetTask", params(refused), &handler).unwrap_err();
            assert_eq!(error.code, error_code::VERSION_NOT_SUPPORTED, "{refused:?}");
        }
    }

    #[tokio::test]
    async fn a_wrapper_hands_calls_to_the_handler_it_wraps() {
        let handler = default_handler();
        let ctx = CallContext::default();
        let request = SendMessageRequest::new(Message::new(Role::User, vec![Part::text("hi")]));
        let answer = handler.send_message(&ctx, request).await.unwrap();
        assert!(matches!(answer, SendMessageResponse::Task(_)));
        assert_eq!(handler.calls(), 1);
    }

    #[tokio::test]
    async fn a_wrapper_hands_the_live_calls_to_the_handler_it_wraps() {
        // The handler inside refuses a caller below 1.1; a wrapper that left
        // these methods to their defaults would answer METHOD_NOT_FOUND.
        let handler = default_handler();
        let ctx = CallContext::default();
        let message = Message::new(Role::User, vec![Part::text("hi")]);
        let first = StreamRequest::new(StreamRequestPayload::Request(SendMessageRequest::new(
            message,
        )));
        let opened = handler.open_live(&ctx, first.clone()).await.err().unwrap();
        let answered = handler.live_input(&ctx, Ok(first)).await.unwrap_err();
        for error in [opened, answered] {
            assert_eq!(error.code, error_code::VERSION_NOT_SUPPORTED);
        }
        assert_eq!(handler.calls(), 2);
    }

    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn a_wrapper_that_forwards_supported_versions_serves_what_the_inner_handler_serves() {
        let both = [A2AVersion::V1_0, A2AVersion::V1_1];
        let inner = DefaultRequestHandler::new(EchoExecutor, InMemoryTaskStore::new())
            .with_protocol_versions(both);
        let handler = Counted::new(inner);
        assert_eq!(handler.supported_versions(), both);
        let ctx = context_for("GetTask", params(Some("1.1")), &handler).unwrap();
        assert_eq!(ctx.version, A2AVersion::V1_1);
    }
}
