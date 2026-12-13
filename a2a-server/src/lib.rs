// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Server framework for implementing A2A v1 agents.
//!
//! Published as `a2a-server-lf` and imported as `a2a_server`. The protocol
//! types come from the [`a2a`] crate.
//!
//! # How a request flows
//!
//! A protocol binding turns a wire request into a call on a
//! [`RequestHandler`]. [`DefaultRequestHandler`] is the implementation most
//! agents use: it manages the task lifecycle, saves tasks in a [`TaskStore`],
//! and hands the work to your [`AgentExecutor`], which returns a stream of
//! events.
//!
//! # Where to start
//!
//! 1. Implement [`AgentExecutor`] with the agent's logic. [`ExecutorContext`]
//!    describes the request being served.
//! 2. Build a [`DefaultRequestHandler`] from the executor and a
//!    [`TaskStore`]. [`InMemoryTaskStore`] is provided.
//! 3. Mount a binding on an axum router with [`jsonrpc::jsonrpc_router`] or
//!    [`rest::rest_router`]. The gRPC and SLIMRPC bindings are in the
//!    `a2a-grpc` and `a2a-slimrpc` crates.
//! 4. Serve the agent card at [`WELL_KNOWN_AGENT_CARD_PATH`] with
//!    [`agent_card::agent_card_router`], from a [`StaticAgentCard`] or your
//!    own [`AgentCardProducer`]. [`agent_card::agent_card_root_router`] also
//!    serves it at each HTTP binding's own URL.
//!
//! # Also in this crate
//!
//! - [`compat`]: what a caller's protocol version changes in the answers,
//!   such as the 1.1 fields a 1.0 caller never sees.
//! - [`sse`]: streaming responses as server-sent events.
//! - [`push`]: push notification configs ([`PushConfigStore`]) and their
//!   delivery ([`HttpPushSender`]).
//! - [`middleware`]: [`CallInterceptor`]s around a handler, applied with
//!   [`InterceptedHandler`].
//! - [`RequestAuthorizer`]: decides whether a request may proceed; set it
//!   with [`DefaultRequestHandler::with_authorizer`].
//! - [`pagination`]: the page limits the list endpoints share.
//!
//! # Feature flags
//!
//! - `rustls-tls` (default): rustls, with its default crypto provider, for
//!   push notification delivery and for serving over HTTPS through the `tls`
//!   module.
//! - `rustls-no-provider`: the same, with the crypto provider installed by
//!   the application.
//! - `native-tls`: the platform's native TLS stack for push notification
//!   delivery. The `tls` module is not available with this flag alone.
//!
//! - `unstable-1-1`: adds `DefaultRequestHandler::with_protocol_versions`,
//!   which can serve A2A 1.1. The 1.1 support is unstable until it is
//!   declared; without the flag the default handler serves 1.0 alone.
//!
//! `fuzzing` is for the fuzz targets in this repository, not for dependents.

pub mod agent_card;
pub mod compat;
pub mod executor;
pub mod handler;
pub mod jsonrpc;
pub mod middleware;
pub mod pagination;
pub mod push;
pub mod rest;
pub mod sse;
pub mod task_store;
mod user_artifacts;
mod writer;

// Push-URL validation internals reached by the fuzz target in fuzz/ — see
// #238. Thin wrappers, not re-exports: the originals stay crate-private.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzz_support {
    use a2a::A2AError;

    pub fn validate_push_url(url: &str) -> Result<(), A2AError> {
        crate::push::sender::validate_push_url(url)
    }

    pub fn is_blocked_ip(ip: std::net::IpAddr) -> bool {
        crate::push::sender::is_blocked_ip(ip)
    }
}

#[cfg(any(feature = "rustls-tls", feature = "rustls-no-provider"))]
pub mod tls;

pub use agent_card::{AgentCardProducer, StaticAgentCard, WELL_KNOWN_AGENT_CARD_PATH};
pub use executor::{
    Admission, AgentExecutor, Delivery, ExecutorContext, Input, InputReceiver, InputSender,
    InputView,
};
pub use handler::{
    DefaultRequestHandler, ExtendedAgentCardResolver, RequestAuthorizer, RequestHandler,
};
pub use middleware::{CallContext, CallInterceptor, InterceptedHandler, ServiceParams, User};
pub use push::{HttpPushSender, HttpPushSenderConfig, InMemoryPushConfigStore, PushConfigStore};
pub use task_store::{InMemoryTaskStore, TaskStore};
/// The type of [`ExecutorContext::cancel`].
pub use tokio_util::sync::CancellationToken;

/// Build an `INTERNAL_ERROR` whose client-visible message is generic, while
/// the real cause is logged server-side (BUG-12 / CWE-209).
///
/// Call this where the **server itself** failed — a serialization fault, a
/// broken invariant — and never at a response boundary. A2A gives an
/// `AgentExecutor` no code other than `INTERNAL_ERROR` to report its own
/// failure with (`error_code` has nothing between `INVALID_AGENT_RESPONSE`
/// and the JSON-RPC generics), and `A2AError` carries no marker for where an
/// error came from. Sanitizing by code at the boundary therefore cannot tell
/// a serialization fault from an agent saying why it failed, and would
/// replace both with "Internal error".
pub(crate) fn sanitized_internal_error(detail: impl std::fmt::Display) -> a2a::A2AError {
    tracing::error!(error = %detail, "internal error; returning a generic message to the client");
    a2a::A2AError::internal("Internal error")
}

#[cfg(test)]
pub(crate) mod test_util {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use a2a::*;
    use async_trait::async_trait;
    use futures::stream::BoxStream;

    use crate::handler::RequestHandler;
    use crate::middleware::{CallContext, ServiceParams};

    pub fn install_crypto_provider() {
        #[cfg(feature = "rustls-tls")]
        {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        }
    }

    pub(crate) type CapturedParams = Arc<Mutex<HashMap<&'static str, ServiceParams>>>;

    /// A generation and a view, as `take_generation_and_view` returns them.
    pub(crate) type GenerationAndView = (Option<i64>, Option<TaskView>);

    /// `RequestHandler` stub that records the `ServiceParams` it sees per method.
    ///
    /// Used by transport-layer tests to assert that incoming request headers
    /// are surfaced through to the `RequestHandler` boundary — which is exactly
    /// what the HTTP / JSON-RPC transports are responsible for. Returns minimal
    /// stub responses so tests don't depend on `DefaultRequestHandler` behavior.
    pub(crate) struct CapturingHandler {
        captured: CapturedParams,
        tenants: Mutex<HashMap<&'static str, Option<String>>>,
        ids: Mutex<HashMap<&'static str, String>>,
        contexts: Mutex<HashMap<&'static str, (String, A2AVersion)>>,
        generations: Mutex<HashMap<&'static str, GenerationAndView>>,
        versions: Vec<A2AVersion>,
    }

    impl CapturingHandler {
        pub fn new() -> (Arc<Self>, CapturedParams) {
            Self::supporting(&[A2AVersion::V1_0])
        }

        /// A stub that serves `versions`.
        pub fn supporting(versions: &[A2AVersion]) -> (Arc<Self>, CapturedParams) {
            let captured = Arc::new(Mutex::new(HashMap::new()));
            let handler = Arc::new(CapturingHandler {
                captured: captured.clone(),
                tenants: Mutex::new(HashMap::new()),
                ids: Mutex::new(HashMap::new()),
                contexts: Mutex::new(HashMap::new()),
                generations: Mutex::new(HashMap::new()),
                versions: versions.to_vec(),
            });
            (handler, captured)
        }

        fn record(&self, method: &'static str, ctx: &CallContext, tenant: Option<&str>) {
            let params = &ctx.service_params;
            self.contexts
                .lock()
                .unwrap()
                .insert(method, (ctx.method.clone(), ctx.version));
            self.captured.lock().unwrap().insert(method, params.clone());
            self.tenants
                .lock()
                .unwrap()
                .insert(method, tenant.map(str::to_owned));
        }

        /// The tenant of `method`'s last call; `None` if it was not called since.
        pub fn take_tenant(&self, method: &str) -> Option<Option<String>> {
            self.tenants.lock().unwrap().remove(method)
        }

        pub fn take_id(&self, method: &str) -> Option<String> {
            self.ids.lock().unwrap().remove(method)
        }

        /// The generation and view of `method`'s last call: the current
        /// generation of `get_task`, the last seen one of `subscribe_to_task`,
        /// the `ifGenerationMatch` and `taskView` of a send.
        pub fn take_generation_and_view(&self, method: &str) -> Option<GenerationAndView> {
            self.generations.lock().unwrap().remove(method)
        }

        fn record_generation(
            &self,
            method: &'static str,
            generation: Option<i64>,
            view: Option<TaskView>,
        ) {
            let mut generations = self.generations.lock().unwrap();
            generations.insert(method, (generation, view));
        }

        fn record_send(&self, method: &'static str, req: &SendMessageRequest) {
            let configuration = req.configuration.as_ref();
            let generation = configuration.and_then(|c| c.if_generation_match);
            let view = configuration.and_then(|c| c.task_view);
            self.record_generation(method, generation, view);
        }

        /// The operation name and version the transport put on `method`'s
        /// last call.
        pub fn take_context(&self, method: &str) -> Option<(String, A2AVersion)> {
            self.contexts.lock().unwrap().remove(method)
        }
    }

    #[async_trait]
    impl RequestHandler for CapturingHandler {
        fn supported_versions(&self) -> &[A2AVersion] {
            &self.versions
        }

        async fn send_message(
            &self,
            ctx: &CallContext,
            req: SendMessageRequest,
        ) -> Result<SendMessageResponse, A2AError> {
            self.record("send_message", ctx, req.tenant.as_deref());
            self.record_send("send_message", &req);
            Err(A2AError::internal("stub"))
        }

        async fn send_streaming_message(
            &self,
            ctx: &CallContext,
            req: SendMessageRequest,
        ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
            self.record("send_streaming_message", ctx, req.tenant.as_deref());
            self.record_send("send_streaming_message", &req);
            Ok(Box::pin(futures::stream::empty()))
        }

        async fn get_task(&self, ctx: &CallContext, req: GetTaskRequest) -> Result<Task, A2AError> {
            self.ids.lock().unwrap().insert("get_task", req.id.clone());
            self.record_generation("get_task", req.current_generation, req.view);
            self.record("get_task", ctx, req.tenant.as_deref());
            Err(A2AError::task_not_found("stub"))
        }

        async fn list_tasks(
            &self,
            ctx: &CallContext,
            req: ListTasksRequest,
        ) -> Result<ListTasksResponse, A2AError> {
            self.record("list_tasks", ctx, req.tenant.as_deref());
            self.record_generation("list_tasks", None, req.view);
            Ok(ListTasksResponse::new(Vec::new(), String::new(), 0, 0))
        }

        async fn cancel_task(
            &self,
            ctx: &CallContext,
            req: CancelTaskRequest,
        ) -> Result<Task, A2AError> {
            self.ids
                .lock()
                .unwrap()
                .insert("cancel_task", req.id.clone());
            self.record("cancel_task", ctx, req.tenant.as_deref());
            Err(A2AError::task_not_found("stub"))
        }

        async fn subscribe_to_task(
            &self,
            ctx: &CallContext,
            req: SubscribeToTaskRequest,
        ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
            self.ids
                .lock()
                .unwrap()
                .insert("subscribe_to_task", req.id.clone());
            self.record("subscribe_to_task", ctx, req.tenant.as_deref());
            self.record_generation("subscribe_to_task", req.last_seen_generation, None);
            Ok(Box::pin(futures::stream::empty()))
        }

        async fn create_push_config(
            &self,
            ctx: &CallContext,
            req: TaskPushNotificationConfig,
        ) -> Result<TaskPushNotificationConfig, A2AError> {
            self.record("create_push_config", ctx, req.tenant.as_deref());
            Ok(req)
        }

        async fn get_push_config(
            &self,
            ctx: &CallContext,
            req: GetTaskPushNotificationConfigRequest,
        ) -> Result<TaskPushNotificationConfig, A2AError> {
            self.record("get_push_config", ctx, req.tenant.as_deref());
            Err(A2AError::internal("stub"))
        }

        async fn list_push_configs(
            &self,
            ctx: &CallContext,
            req: ListTaskPushNotificationConfigsRequest,
        ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError> {
            self.record("list_push_configs", ctx, req.tenant.as_deref());
            Ok(ListTaskPushNotificationConfigsResponse::new(Vec::new()))
        }

        async fn delete_push_config(
            &self,
            ctx: &CallContext,
            req: DeleteTaskPushNotificationConfigRequest,
        ) -> Result<(), A2AError> {
            self.record("delete_push_config", ctx, req.tenant.as_deref());
            Ok(())
        }

        async fn get_extended_agent_card(
            &self,
            ctx: &CallContext,
            req: GetExtendedAgentCardRequest,
        ) -> Result<AgentCard, A2AError> {
            self.record("get_extended_agent_card", ctx, req.tenant.as_deref());
            Err(A2AError::internal("stub"))
        }
    }

    /// Assert that `method` was called with a service-params entry matching `header = expected`.
    #[track_caller]
    pub(crate) fn assert_header_captured(
        captured: &CapturedParams,
        method: &'static str,
        header: &str,
        expected: &str,
    ) {
        let captured = captured.lock().unwrap();
        let params = captured
            .get(method)
            .unwrap_or_else(|| panic!("{method} should have been called; captured={captured:?}"));
        assert_eq!(
            params.get(header),
            Some(&vec![expected.to_string()]),
            "{header} should be propagated to {method}; got {params:?}",
        );
    }
}
