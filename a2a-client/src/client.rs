// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use a2a::jsonrpc::methods;
use a2a::*;
use async_trait::async_trait;
use futures::stream::BoxStream;
use std::borrow::Cow;
use std::sync::Arc;

#[cfg(feature = "unstable-1-1")]
use crate::compat::Since1_1;
#[cfg(feature = "unstable-1-1")]
use crate::generation::RetryPolicy;
#[cfg(feature = "unstable-1-1")]
use crate::live::LiveSession;
use crate::middleware::CallInterceptor;
use crate::transport::{ServiceParams, Transport};

/// High-level A2A client wrapping a transport with middleware.
pub struct A2AClient<T: Transport> {
    transport: T,
    interceptors: Vec<Arc<dyn CallInterceptor>>,
    default_params: ServiceParams,
    tenant: Option<String>,
    #[cfg(feature = "unstable-1-1")]
    version: A2AVersion,
    #[cfg(feature = "unstable-1-1")]
    retry: RetryPolicy,
}

impl<T: Transport> A2AClient<T> {
    pub fn new(transport: T) -> Self {
        let mut default_params = ServiceParams::new();
        default_params.insert(SVC_PARAM_VERSION.to_string(), vec![VERSION.to_string()]);
        A2AClient {
            transport,
            interceptors: Vec::new(),
            default_params,
            tenant: None,
            #[cfg(feature = "unstable-1-1")]
            version: A2AVersion::V1_0,
            #[cfg(feature = "unstable-1-1")]
            retry: RetryPolicy::default(),
        }
    }

    /// Speak `version`: send it as `A2A-Version` on every call. A new client
    /// speaks 1.0, and a factory sets the version its interface declares.
    ///
    /// A call that goes out as 1.0 leaves off the 1.1 fields that only hint
    /// (views, generations to read or resume from, a push config's
    /// `protocol_version`). It refuses, with `UnsupportedOperationError`, a
    /// request that writes in 1.1 (`if_generation_match`, `artifact_updates`),
    /// as dropping the field would change what the request does.
    #[cfg(feature = "unstable-1-1")]
    pub fn with_version(mut self, version: A2AVersion) -> Self {
        self.version = version;
        self.default_params.insert(
            SVC_PARAM_VERSION.to_string(),
            vec![version.as_str().to_string()],
        );
        self
    }

    /// The version this client speaks.
    #[cfg(feature = "unstable-1-1")]
    pub fn version(&self) -> A2AVersion {
        self.version
    }

    /// Set how [`subscribe_resuming`](Self::subscribe_resuming) retries, and
    /// how [`wait_for_change`](Self::wait_for_change) paces a server that does
    /// not hold a long-poll.
    #[cfg(feature = "unstable-1-1")]
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    #[cfg(feature = "unstable-1-1")]
    pub(crate) fn retry_policy(&self) -> &RetryPolicy {
        &self.retry
    }

    pub fn with_interceptors(mut self, interceptors: Vec<Arc<dyn CallInterceptor>>) -> Self {
        self.interceptors = interceptors;
        self
    }

    /// Set the routing tenant declared by the selected [`AgentInterface`].
    ///
    /// A2A §8.3.2 rule 4 requires the `tenant` field of every request to be
    /// "exactly the value declared in the selected `AgentInterface` entry",
    /// so this value **replaces** whatever a request carried. The declared
    /// tenant is the routing identifier for that interface; a caller does
    /// not get to substitute another one.
    pub fn with_tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }

    /// The tenant applied to outgoing requests, if the selected interface
    /// declared one.
    pub fn tenant(&self) -> Option<&str> {
        self.tenant.as_deref()
    }

    /// Apply the declared tenant to a request (§8.3.2 rule 4).
    ///
    /// With no declared tenant the request is passed through untouched and
    /// unclonned — including any tenant the caller set, which is the only
    /// case where a caller-supplied value is meaningful (connecting to an
    /// interface directly, with no card to declare one).
    fn apply_tenant<'a, R: Clone>(
        &self,
        req: &'a R,
        tenant_field: impl FnOnce(&mut R) -> &mut Option<String>,
    ) -> Cow<'a, R> {
        let Some(tenant) = &self.tenant else {
            return Cow::Borrowed(req);
        };
        let mut filled = req.clone();
        *tenant_field(&mut filled) = Some(tenant.clone());
        Cow::Owned(filled)
    }

    fn params(&self) -> ServiceParams {
        self.default_params.clone()
    }

    /// Without 1.1 a request goes out as it is, as it did before.
    #[cfg(not(feature = "unstable-1-1"))]
    fn for_version<'a, R: Clone>(
        &self,
        req: Cow<'a, R>,
        _: &ServiceParams,
    ) -> Result<Cow<'a, R>, A2AError> {
        Ok(req)
    }

    /// Drop the fields of a version later than the one `params` sends, as an
    /// interceptor may have changed it.
    #[cfg(feature = "unstable-1-1")]
    fn for_version<'a, R: Since1_1>(
        &self,
        req: Cow<'a, R>,
        params: &ServiceParams,
    ) -> Result<Cow<'a, R>, A2AError> {
        let sent = params
            .get(SVC_PARAM_VERSION)
            // The first value, as the server reads it.
            .and_then(|values| values.first())
            .and_then(|value| A2AVersion::parse(value))
            .unwrap_or(self.version);
        if sent >= A2AVersion::V1_1 || !req.uses_1_1() {
            return Ok(req);
        }
        let mut earlier = req.into_owned();
        earlier.downgrade()?;
        Ok(Cow::Owned(earlier))
    }

    async fn apply_before(&self, method: &str) -> Result<ServiceParams, A2AError> {
        let mut params = self.params();
        for interceptor in &self.interceptors {
            interceptor.before(method, &mut params).await?;
        }
        Ok(params)
    }

    async fn apply_after(
        &self,
        method: &str,
        result: &Result<(), A2AError>,
    ) -> Result<(), A2AError> {
        for interceptor in self.interceptors.iter().rev() {
            interceptor.after(method, result).await?;
        }
        Ok(())
    }

    async fn finish_call<R>(
        &self,
        method: &str,
        result: Result<R, A2AError>,
    ) -> Result<R, A2AError> {
        let status = result.as_ref().map(|_| ()).map_err(Clone::clone);
        let after_result = self.apply_after(method, &status).await;

        match (result, after_result) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
        }
    }

    pub async fn send_message(
        &self,
        req: &SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError> {
        let params = self.apply_before(methods::SEND_MESSAGE).await?;
        let req = self.apply_tenant(req, |r| &mut r.tenant);
        let result = match self.for_version(req, &params) {
            Ok(req) => self.transport.send_message(&params, &req).await,
            Err(error) => Err(error),
        };
        self.finish_call(methods::SEND_MESSAGE, result).await
    }

    pub async fn send_streaming_message(
        &self,
        req: &SendMessageRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        let params = self.apply_before(methods::SEND_STREAMING_MESSAGE).await?;
        let req = self.apply_tenant(req, |r| &mut r.tenant);
        let result = match self.for_version(req, &params) {
            Ok(req) => self.transport.send_streaming_message(&params, &req).await,
            Err(error) => Err(error),
        };
        self.finish_call(methods::SEND_STREAMING_MESSAGE, result)
            .await
    }

    /// Opens a live exchange (`SendLiveMessage`, A2A 1.1, §3.1.12) with
    /// `first`, which binds it to a task: a `request` sends a message, a
    /// `subscribe` attaches to a task. A client that speaks 1.1 is needed: a
    /// call that goes out as 1.0 is refused with `UnsupportedOperationError`.
    ///
    /// gRPC, JSON-RPC and REST serve it. Without a duplex stream (JSON-RPC and
    /// REST, §5.9) the downlink is the response to the call that opens it, and
    /// each later request is a `SendMessage` of its own that returns at once,
    /// which has the session wait, as [`LiveSession`] says. A first request
    /// that the server refuses fails this call there. The interceptors run
    /// once, for the opening: a later request is sent with the parameters of
    /// that call.
    #[cfg(feature = "unstable-1-1")]
    pub async fn send_live_message(&self, first: &StreamRequest) -> Result<LiveSession, A2AError> {
        let params = self.apply_before(methods::SEND_LIVE_MESSAGE).await?;
        let first = match &self.tenant {
            Some(tenant) => Cow::Owned(crate::live::for_tenant(first.clone(), tenant)),
            None => Cow::Borrowed(first),
        };
        let result = match self.for_version(first, &params) {
            Ok(first) => self.transport.send_live_message(&params, &first).await,
            Err(error) => Err(error),
        };
        let session = self.finish_call(methods::SEND_LIVE_MESSAGE, result).await?;
        Ok(session.with_tenant(self.tenant.clone()))
    }

    pub async fn get_task(&self, req: &GetTaskRequest) -> Result<Task, A2AError> {
        let params = self.apply_before(methods::GET_TASK).await?;
        let req = self.apply_tenant(req, |r| &mut r.tenant);
        let result = match self.for_version(req, &params) {
            Ok(req) => self.transport.get_task(&params, &req).await,
            Err(error) => Err(error),
        };
        self.finish_call(methods::GET_TASK, result).await
    }

    pub async fn list_tasks(&self, req: &ListTasksRequest) -> Result<ListTasksResponse, A2AError> {
        let params = self.apply_before(methods::LIST_TASKS).await?;
        let req = self.apply_tenant(req, |r| &mut r.tenant);
        let result = match self.for_version(req, &params) {
            Ok(req) => self.transport.list_tasks(&params, &req).await,
            Err(error) => Err(error),
        };
        self.finish_call(methods::LIST_TASKS, result).await
    }

    pub async fn cancel_task(&self, req: &CancelTaskRequest) -> Result<Task, A2AError> {
        let params = self.apply_before(methods::CANCEL_TASK).await?;
        let req = self.apply_tenant(req, |r| &mut r.tenant);
        let result = self.transport.cancel_task(&params, &req).await;
        self.finish_call(methods::CANCEL_TASK, result).await
    }

    pub async fn subscribe_to_task(
        &self,
        req: &SubscribeToTaskRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        let params = self.apply_before(methods::SUBSCRIBE_TO_TASK).await?;
        let req = self.apply_tenant(req, |r| &mut r.tenant);
        let result = match self.for_version(req, &params) {
            Ok(req) => self.transport.subscribe_to_task(&params, &req).await,
            Err(error) => Err(error),
        };
        self.finish_call(methods::SUBSCRIBE_TO_TASK, result).await
    }

    pub async fn create_push_config(
        &self,
        req: &TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        let params = self.apply_before(methods::CREATE_PUSH_CONFIG).await?;
        let req = self.apply_tenant(req, |r| &mut r.tenant);
        let result = match self.for_version(req, &params) {
            Ok(req) => self.transport.create_push_config(&params, &req).await,
            Err(error) => Err(error),
        };
        self.finish_call(methods::CREATE_PUSH_CONFIG, result).await
    }

    pub async fn get_push_config(
        &self,
        req: &GetTaskPushNotificationConfigRequest,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        let params = self.apply_before(methods::GET_PUSH_CONFIG).await?;
        let req = self.apply_tenant(req, |r| &mut r.tenant);
        let result = self.transport.get_push_config(&params, &req).await;
        self.finish_call(methods::GET_PUSH_CONFIG, result).await
    }

    pub async fn list_push_configs(
        &self,
        req: &ListTaskPushNotificationConfigsRequest,
    ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError> {
        let params = self.apply_before(methods::LIST_PUSH_CONFIGS).await?;
        let req = self.apply_tenant(req, |r| &mut r.tenant);
        let result = self.transport.list_push_configs(&params, &req).await;
        self.finish_call(methods::LIST_PUSH_CONFIGS, result).await
    }

    pub async fn delete_push_config(
        &self,
        req: &DeleteTaskPushNotificationConfigRequest,
    ) -> Result<(), A2AError> {
        let params = self.apply_before(methods::DELETE_PUSH_CONFIG).await?;
        let req = self.apply_tenant(req, |r| &mut r.tenant);
        let result = self.transport.delete_push_config(&params, &req).await;
        self.finish_call(methods::DELETE_PUSH_CONFIG, result).await
    }

    pub async fn get_extended_agent_card(
        &self,
        req: &GetExtendedAgentCardRequest,
    ) -> Result<AgentCard, A2AError> {
        let params = self.apply_before(methods::GET_EXTENDED_AGENT_CARD).await?;
        let req = self.apply_tenant(req, |r| &mut r.tenant);
        let result = self.transport.get_extended_agent_card(&params, &req).await;
        self.finish_call(methods::GET_EXTENDED_AGENT_CARD, result)
            .await
    }

    pub async fn destroy(&self) -> Result<(), A2AError> {
        self.transport.destroy().await
    }
}

/// Convenience trait to extract client results.
#[async_trait]
pub trait SendMessageExt {
    async fn send_text(
        &self,
        text: impl Into<String> + Send,
    ) -> Result<SendMessageResponse, A2AError>;
}

#[async_trait]
impl<T: Transport> SendMessageExt for A2AClient<T> {
    async fn send_text(
        &self,
        text: impl Into<String> + Send,
    ) -> Result<SendMessageResponse, A2AError> {
        let msg = Message::new(Role::User, vec![Part::text(text)]);
        let req = SendMessageRequest::new(msg);
        self.send_message(&req).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "unstable-1-1")]
    use crate::script::{Get, Script, Seen, Sub};
    use a2a::event::StreamResponse;
    use futures::stream;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockTransportState {
        calls: Mutex<Vec<(String, ServiceParams)>>,
        send_message_error: Mutex<Option<A2AError>>,
        /// The `tenant` field of each request received, so a test can check
        /// what actually went out rather than what was passed in.
        request_tenants: Mutex<Vec<Option<String>>>,
    }

    /// Mock transport that returns canned responses.
    struct MockTransport {
        state: Arc<MockTransportState>,
    }

    impl MockTransport {
        fn new() -> (Self, Arc<MockTransportState>) {
            let state = Arc::new(MockTransportState::default());
            (
                MockTransport {
                    state: state.clone(),
                },
                state,
            )
        }

        fn record(&self, method: &str, params: &ServiceParams) {
            self.state
                .calls
                .lock()
                .unwrap()
                .push((method.to_string(), params.clone()));
        }
    }

    #[async_trait]
    impl Transport for MockTransport {
        async fn send_message(
            &self,
            params: &ServiceParams,
            req: &SendMessageRequest,
        ) -> Result<SendMessageResponse, A2AError> {
            self.record(methods::SEND_MESSAGE, params);
            self.state
                .request_tenants
                .lock()
                .unwrap()
                .push(req.tenant.clone());
            if let Some(error) = self.state.send_message_error.lock().unwrap().clone() {
                return Err(error);
            }
            Ok(SendMessageResponse::Task(Task::new(
                "t1",
                "c1",
                TaskStatus::new(TaskState::Completed),
            )))
        }

        async fn send_streaming_message(
            &self,
            params: &ServiceParams,
            _req: &SendMessageRequest,
        ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
            self.record(methods::SEND_STREAMING_MESSAGE, params);
            Ok(Box::pin(stream::once(async {
                Ok(StreamResponse::StatusUpdate(
                    a2a::event::TaskStatusUpdateEvent::new(
                        "t1",
                        "c1",
                        TaskStatus::new(TaskState::Working),
                    ),
                ))
            })))
        }

        async fn get_task(
            &self,
            params: &ServiceParams,
            req: &GetTaskRequest,
        ) -> Result<Task, A2AError> {
            self.record(methods::GET_TASK, params);
            self.state
                .request_tenants
                .lock()
                .unwrap()
                .push(req.tenant.clone());
            Ok(Task::new(
                req.id.clone(),
                "c1",
                TaskStatus::new(TaskState::Completed),
            ))
        }

        async fn list_tasks(
            &self,
            params: &ServiceParams,
            _req: &ListTasksRequest,
        ) -> Result<ListTasksResponse, A2AError> {
            self.record(methods::LIST_TASKS, params);
            Ok(ListTasksResponse::new(vec![], String::new(), 0, 0))
        }

        async fn cancel_task(
            &self,
            params: &ServiceParams,
            req: &CancelTaskRequest,
        ) -> Result<Task, A2AError> {
            self.record(methods::CANCEL_TASK, params);
            Ok(Task::new(
                req.id.clone(),
                "c1",
                TaskStatus::new(TaskState::Canceled),
            ))
        }

        async fn subscribe_to_task(
            &self,
            params: &ServiceParams,
            _req: &SubscribeToTaskRequest,
        ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
            self.record(methods::SUBSCRIBE_TO_TASK, params);
            Ok(Box::pin(stream::empty()))
        }

        async fn create_push_config(
            &self,
            params: &ServiceParams,
            req: &TaskPushNotificationConfig,
        ) -> Result<TaskPushNotificationConfig, A2AError> {
            self.record(methods::CREATE_PUSH_CONFIG, params);
            Ok(req.clone())
        }

        async fn get_push_config(
            &self,
            params: &ServiceParams,
            req: &GetTaskPushNotificationConfigRequest,
        ) -> Result<TaskPushNotificationConfig, A2AError> {
            self.record(methods::GET_PUSH_CONFIG, params);
            Ok(
                TaskPushNotificationConfig::new(req.task_id.clone(), "http://example.com")
                    .with_id(req.id.clone()),
            )
        }

        async fn list_push_configs(
            &self,
            params: &ServiceParams,
            _req: &ListTaskPushNotificationConfigsRequest,
        ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError> {
            self.record(methods::LIST_PUSH_CONFIGS, params);
            Ok(ListTaskPushNotificationConfigsResponse::new(vec![]))
        }

        async fn delete_push_config(
            &self,
            params: &ServiceParams,
            _req: &DeleteTaskPushNotificationConfigRequest,
        ) -> Result<(), A2AError> {
            self.record(methods::DELETE_PUSH_CONFIG, params);
            Ok(())
        }

        async fn get_extended_agent_card(
            &self,
            params: &ServiceParams,
            _req: &GetExtendedAgentCardRequest,
        ) -> Result<AgentCard, A2AError> {
            self.record(methods::GET_EXTENDED_AGENT_CARD, params);
            Ok(AgentCard::new("Test", "Test agent", "1.0")
                .with_default_input_modes(vec!["text/plain".into()])
                .with_default_output_modes(vec!["text/plain".into()]))
        }

        async fn destroy(&self) -> Result<(), A2AError> {
            Ok(())
        }
    }

    fn make_client() -> A2AClient<MockTransport> {
        let (transport, _) = MockTransport::new();
        A2AClient::new(transport)
    }

    struct RecordingInterceptor {
        name: &'static str,
        events: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl CallInterceptor for RecordingInterceptor {
        async fn before(&self, _method: &str, params: &mut ServiceParams) -> Result<(), A2AError> {
            self.events
                .lock()
                .unwrap()
                .push(format!("before:{}", self.name));
            params
                .entry("X-Interceptor".to_string())
                .or_default()
                .push(self.name.to_string());
            Ok(())
        }

        async fn after(
            &self,
            _method: &str,
            result: &Result<(), A2AError>,
        ) -> Result<(), A2AError> {
            let status = if result.is_ok() { "ok" } else { "err" };
            self.events
                .lock()
                .unwrap()
                .push(format!("after:{}:{status}", self.name));
            Ok(())
        }
    }

    #[test]
    fn test_new_sets_default_params() {
        let client = make_client();
        let params = client.params();
        assert!(params.contains_key(SVC_PARAM_VERSION));
    }

    #[test]
    fn test_with_interceptors() {
        let client = make_client().with_interceptors(vec![]);
        assert!(client.interceptors.is_empty());
    }

    #[tokio::test]
    async fn test_send_message() {
        let client = make_client();
        let req = SendMessageRequest::new(Message::new(Role::User, vec![Part::text("hi")]));
        let resp = client.send_message(&req).await.unwrap();
        assert!(matches!(resp, SendMessageResponse::Task(_)));
    }

    #[tokio::test]
    async fn test_send_message_applies_interceptors_and_reverses_after_order() {
        let (transport, state) = MockTransport::new();
        let events = Arc::new(Mutex::new(Vec::new()));
        let client = A2AClient::new(transport).with_interceptors(vec![
            Arc::new(RecordingInterceptor {
                name: "first",
                events: events.clone(),
            }),
            Arc::new(RecordingInterceptor {
                name: "second",
                events: events.clone(),
            }),
        ]);

        let req = SendMessageRequest::new(Message::new(Role::User, vec![Part::text("hi")]));

        client.send_message(&req).await.unwrap();

        let calls = state.calls.lock().unwrap();
        let params = &calls[0].1;
        assert_eq!(
            params.get("X-Interceptor").unwrap(),
            &vec!["first".to_string(), "second".to_string()]
        );

        let events = events.lock().unwrap().clone();
        assert_eq!(
            events,
            vec![
                "before:first".to_string(),
                "before:second".to_string(),
                "after:second:ok".to_string(),
                "after:first:ok".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn test_send_message_preserves_transport_error_after_after_hooks() {
        let (transport, state) = MockTransport::new();
        *state.send_message_error.lock().unwrap() = Some(A2AError::internal("boom"));
        let events = Arc::new(Mutex::new(Vec::new()));
        let client =
            A2AClient::new(transport).with_interceptors(vec![Arc::new(RecordingInterceptor {
                name: "only",
                events: events.clone(),
            })]);

        let req = SendMessageRequest::new(Message::new(Role::User, vec![Part::text("hi")]));

        let err = client.send_message(&req).await.unwrap_err();
        assert_eq!(err.message, "boom");

        let events = events.lock().unwrap().clone();
        assert_eq!(
            events,
            vec!["before:only".to_string(), "after:only:err".to_string(),]
        );
    }

    #[tokio::test]
    async fn test_send_streaming_message() {
        use futures::StreamExt;
        let client = make_client();
        let req = SendMessageRequest::new(Message::new(Role::User, vec![Part::text("hi")]));
        let mut stream = client.send_streaming_message(&req).await.unwrap();
        let item = stream.next().await.unwrap().unwrap();
        assert!(matches!(item, StreamResponse::StatusUpdate(_)));
    }

    #[tokio::test]
    async fn test_get_task() {
        let client = make_client();
        let req = GetTaskRequest::new("t1");
        let task = client.get_task(&req).await.unwrap();
        assert_eq!(task.id, "t1");
    }

    #[tokio::test]
    async fn test_list_tasks() {
        let client = make_client();
        let req = ListTasksRequest::default();
        let resp = client.list_tasks(&req).await.unwrap();
        assert!(resp.tasks.is_empty());
    }

    #[tokio::test]
    async fn test_cancel_task() {
        let client = make_client();
        let req = CancelTaskRequest::new("t1");
        let task = client.cancel_task(&req).await.unwrap();
        assert_eq!(task.status.state, TaskState::Canceled);
    }

    #[tokio::test]
    async fn test_subscribe_to_task() {
        let client = make_client();
        let req = SubscribeToTaskRequest::new("t1");
        let _stream = client.subscribe_to_task(&req).await.unwrap();
    }

    #[tokio::test]
    async fn test_create_push_config() {
        let client = make_client();
        let req = TaskPushNotificationConfig::new("t1", "http://example.com");
        let resp = client.create_push_config(&req).await.unwrap();
        assert_eq!(resp.task_id, "t1");
    }

    #[tokio::test]
    async fn test_get_push_config() {
        let client = make_client();
        let req = GetTaskPushNotificationConfigRequest::new("t1", "cfg1");
        let resp = client.get_push_config(&req).await.unwrap();
        assert_eq!(resp.id, Some("cfg1".into()));
    }

    #[tokio::test]
    async fn test_list_push_configs() {
        let client = make_client();
        let req = ListTaskPushNotificationConfigsRequest::new("t1");
        let resp = client.list_push_configs(&req).await.unwrap();
        assert!(resp.configs.is_empty());
    }

    #[tokio::test]
    async fn test_delete_push_config() {
        let client = make_client();
        let req = DeleteTaskPushNotificationConfigRequest::new("t1", "cfg1");
        client.delete_push_config(&req).await.unwrap();
    }

    #[tokio::test]
    async fn test_get_extended_agent_card() {
        let client = make_client();
        let req = GetExtendedAgentCardRequest::default();
        let card = client.get_extended_agent_card(&req).await.unwrap();
        assert_eq!(card.name, "Test");
    }

    #[tokio::test]
    async fn test_destroy() {
        let client = make_client();
        client.destroy().await.unwrap();
    }

    fn send_request() -> SendMessageRequest {
        SendMessageRequest::new(Message::new(Role::User, vec![Part::text("hi")]))
    }

    /// A2A §8.3.2 rule 4: the declared tenant is echoed on every request.
    #[tokio::test]
    async fn test_declared_tenant_is_echoed_on_requests() {
        let (transport, state) = MockTransport::new();
        let client = A2AClient::new(transport).with_tenant("acme");

        client.send_message(&send_request()).await.unwrap();
        client.get_task(&GetTaskRequest::new("t1")).await.unwrap();

        let tenants = state.request_tenants.lock().unwrap().clone();
        assert_eq!(
            tenants,
            vec![Some("acme".to_string()), Some("acme".to_string())]
        );
    }

    /// The rule says "exactly the value declared", so a caller-supplied
    /// tenant does not displace it — the declared value is the routing
    /// identifier for that interface.
    #[tokio::test]
    async fn test_declared_tenant_replaces_a_caller_supplied_one() {
        let (transport, state) = MockTransport::new();
        let client = A2AClient::new(transport).with_tenant("declared");

        let mut req = send_request();
        req.tenant = Some("caller-chosen".to_string());
        client.send_message(&req).await.unwrap();

        assert_eq!(
            state.request_tenants.lock().unwrap().clone(),
            vec![Some("declared".to_string())]
        );
        // The caller's own request value is untouched.
        assert_eq!(req.tenant.as_deref(), Some("caller-chosen"));
    }

    /// With no declared tenant the request passes through as written —
    /// the only case where a caller-supplied tenant is meaningful, such as
    /// connecting to an interface directly with no card to consult.
    #[tokio::test]
    async fn test_without_a_declared_tenant_the_request_is_untouched() {
        let (transport, state) = MockTransport::new();
        let client = A2AClient::new(transport);
        assert_eq!(client.tenant(), None);

        let mut req = send_request();
        req.tenant = Some("caller-chosen".to_string());
        client.send_message(&req).await.unwrap();
        client.send_message(&send_request()).await.unwrap();

        assert_eq!(
            state.request_tenants.lock().unwrap().clone(),
            vec![Some("caller-chosen".to_string()), None]
        );
    }
    /// A transport with no duplex stream does not serve a live exchange: the
    /// default refuses, and the refusal is the call's.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn test_a_transport_without_live_messaging_refuses_it() {
        let (transport, state) = MockTransport::new();
        let client = A2AClient::new(transport).with_version(A2AVersion::V1_1);
        let first = StreamRequest::new(StreamRequestPayload::Request(send_request()));
        let refused = client.send_live_message(&first).await;
        let error = refused.err().expect("the call is refused");
        assert_eq!(error.code, a2a::error_code::UNSUPPORTED_OPERATION);
        assert!(state.calls.lock().unwrap().is_empty());
    }

    /// A call goes out with the 1.1 fields only as 1.1, and says which it is.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn test_1_1_fields_follow_the_version_sent() {
        for (version, sent) in [(A2AVersion::V1_0, false), (A2AVersion::V1_1, true)] {
            let task = Task::new("t1", "c1", TaskStatus::new(TaskState::Working));
            let (script, transport) = Script::new(vec![Get::Task(task)], vec![Sub::Ends(vec![])]);
            let client = A2AClient::new(transport).with_version(version);
            assert_eq!(client.version(), version);

            let configuration =
                SendMessageConfiguration::default().with_task_view(TaskView::Summary);
            client
                .send_message(&send_request().with_configuration(configuration))
                .await
                .unwrap();
            let get = GetTaskRequest::new("t1")
                .with_view(TaskView::Full)
                .with_current_generation(2);
            client.get_task(&get).await.unwrap();
            let list = ListTasksRequest::default().with_view(TaskView::Summary);
            client.list_tasks(&list).await.unwrap();
            let subscribe = SubscribeToTaskRequest::new("t1").with_last_seen_generation(2);
            let _stream = client.subscribe_to_task(&subscribe).await.unwrap();

            let seen = script.seen.lock().unwrap();
            assert_eq!(seen.len(), 4);
            for (_, params) in seen.iter() {
                assert_eq!(params[SVC_PARAM_VERSION], [version.as_str()]);
            }
            let fields: Vec<_> = seen
                .iter()
                .map(|(seen, _)| match seen {
                    Seen::Send(request) => {
                        request.configuration.as_ref().unwrap().task_view.is_some()
                    }
                    Seen::Get(request) => {
                        request.view.is_some() && request.current_generation.is_some()
                    }
                    Seen::List(request) => request.view.is_some(),
                    Seen::Subscribe(request) => request.last_seen_generation.is_some(),
                    Seen::Push(config) => config.protocol_version.is_some(),
                })
                .collect();
            assert_eq!(fields, [sent; 4], "{version}");
        }
    }

    /// A send that names the generation it expects is not sent as 1.0, which
    /// would drop the guard.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn test_a_guarded_send_is_refused_as_1_0() {
        let (script, transport) = Script::new(vec![], vec![]);
        let events = Arc::new(Mutex::new(Vec::new()));
        let client =
            A2AClient::new(transport).with_interceptors(vec![Arc::new(RecordingInterceptor {
                name: "only",
                events: events.clone(),
            })]);
        let guarded = SendMessageConfiguration::default().with_if_generation_match(3);
        let error = client
            .send_message(&send_request().with_configuration(guarded.clone()))
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
        assert!(script.seen.lock().unwrap().is_empty());
        let events = events.lock().unwrap().clone();
        assert_eq!(events, ["before:only", "after:only:err"]);

        let client = client.with_version(A2AVersion::V1_1);
        client
            .send_message(&send_request().with_configuration(guarded))
            .await
            .unwrap();
        assert_eq!(script.seen.lock().unwrap().len(), 1);
    }

    /// An artifact the client writes is not sent as 1.0, which would drop it.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn test_written_artifacts_are_refused_as_1_0() {
        let artifact = Artifact::new("a1", vec![Part::text("mine")]);
        let update = TaskArtifactUpdateEvent::new("t1", "c1", artifact);
        let written = send_request().with_artifact_updates(vec![update]);

        let (script, transport) = Script::new(vec![], vec![]);
        let client = A2AClient::new(transport);
        let error = client.send_message(&written).await.unwrap_err();
        assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
        assert!(
            error.message.contains("artifactUpdates"),
            "{}",
            error.message
        );
        assert!(script.seen.lock().unwrap().is_empty());

        let client = client.with_version(A2AVersion::V1_1);
        client.send_message(&written).await.unwrap();
        let seen = script.seen.lock().unwrap();
        assert!(matches!(
            seen.as_slice(),
            [(Seen::Send(request), _)] if request.artifact_updates.is_some()
        ));
    }

    /// The version a push config asks for is a hint, which a call sent as 1.0
    /// leaves off, whether the config stands alone or rides on a send.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn test_a_push_config_hint_follows_the_version_sent() {
        for (version, sent) in [(A2AVersion::V1_0, false), (A2AVersion::V1_1, true)] {
            let (script, transport) = Script::new(vec![], vec![]);
            let client = A2AClient::new(transport).with_version(version);
            let config = TaskPushNotificationConfig::new("t1", "https://hook.example")
                .with_protocol_version("1.1");
            client.create_push_config(&config).await.unwrap();
            let configuration = SendMessageConfiguration::default()
                .with_task_push_notification_config(config.clone());
            client
                .send_message(&send_request().with_configuration(configuration))
                .await
                .unwrap();

            let pushes = script.pushes();
            assert_eq!(pushes.len(), 1);
            assert_eq!(pushes[0].protocol_version.is_some(), sent, "{version}");
            assert_eq!(pushes[0].url, config.url);
            let nested = script.requests(|seen| match seen {
                Seen::Send(request) => Some(&**request),
                _ => None,
            });
            let nested = nested[0]
                .configuration
                .as_ref()
                .and_then(|c| c.task_push_notification_config.as_ref())
                .expect("the config rode on the send");
            assert_eq!(nested.protocol_version.is_some(), sent, "{version}");
            assert_eq!(nested.url, config.url);
        }
    }

    /// A second `A2A-Version` value does not change the version of the call:
    /// the server reads the first.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn test_a_second_version_value_does_not_decide_the_fields() {
        struct Second;

        #[async_trait]
        impl CallInterceptor for Second {
            async fn before(&self, _: &str, params: &mut ServiceParams) -> Result<(), A2AError> {
                let values = params.entry(SVC_PARAM_VERSION.to_string()).or_default();
                values.push("1.0".to_string());
                Ok(())
            }
        }

        let task = Task::new("t1", "c1", TaskStatus::new(TaskState::Working));
        let (script, transport) = Script::new(vec![Get::Task(task)], vec![]);
        let client = A2AClient::new(transport)
            .with_version(A2AVersion::V1_1)
            .with_interceptors(vec![Arc::new(Second)]);
        client
            .get_task(&GetTaskRequest::new("t1").with_current_generation(2))
            .await
            .unwrap();
        assert!(script.gets()[0].current_generation.is_some());
    }

    /// The version that counts is the one on the wire, which an interceptor
    /// may have set.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn test_an_interceptor_that_sets_the_version_decides_the_fields() {
        struct Version(&'static str);

        #[async_trait]
        impl CallInterceptor for Version {
            async fn before(&self, _: &str, params: &mut ServiceParams) -> Result<(), A2AError> {
                params.insert(SVC_PARAM_VERSION.to_string(), vec![self.0.to_string()]);
                Ok(())
            }
        }

        for (version, sent) in [("1.0", false), ("1.1", true)] {
            let task = Task::new("t1", "c1", TaskStatus::new(TaskState::Working));
            let (script, transport) = Script::new(vec![Get::Task(task)], vec![]);
            let client = A2AClient::new(transport)
                .with_version(A2AVersion::V1_1)
                .with_interceptors(vec![Arc::new(Version(version))]);
            client
                .get_task(&GetTaskRequest::new("t1").with_current_generation(2))
                .await
                .unwrap();
            assert_eq!(script.gets()[0].current_generation.is_some(), sent);
        }
    }
}
