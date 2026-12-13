// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use a2a::event::{StreamResponse, TaskStatusUpdateEvent};
use a2a::*;
use a2a_client::Transport;
use a2a_client::transport::{ServiceParams, TransportFactory};
use a2a_pb::proto;
use a2a_server::{CallContext, RequestHandler};
use a2a_slimrpc::{
    SLIM_PEER_ISSUER_METADATA_KEY, SLIM_PEER_SUBJECT_METADATA_KEY, SLIM_SRC_METADATA_KEY, SlimApp,
    SlimRpcHandler, SlimRpcTransport, SlimRpcTransportFactory,
};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use prost::Message as _;
use rcgen::{KeyPair, PKCS_ED25519};
use slim_config::component::id::{ID, Kind};
use slim_datapath::api::ProtoName as Name;
use slim_rpc::{Channel, RpcCode, RpcError, Server};
use slim_service::service::Service;

const A2A_SERVICE_NAME: &str = "lf.a2a.v1.A2AService";
const GET_TASK_METHOD: &str = "GetTask";
const SEND_MESSAGE_METHOD: &str = "SendMessage";
const SEND_STREAMING_MESSAGE_METHOD: &str = "SendStreamingMessage";
const COLLABORATE_SERVICE_NAME: &str =
    "experimental.slimrpc.collaborative_channel.v1.CollaborativeChannelService";
const COLLABORATE_METHOD: &str = "Collaborate";
const NO_PART_CONTENT: &str = "must have one of: text, raw, url, data";

fn sample_message(role: Role, text: &str, task_id: &str) -> Message {
    Message::new(role, vec![Part::text(text)])
        .with_message_id(format!("msg-{text}"))
        .with_context_id("ctx-1")
        .with_task_id(task_id.to_string())
}

/// A message whose only part carries no content, which the native types
/// cannot represent.
fn empty_part_message() -> proto::Message {
    proto::Message {
        message_id: "msg-empty".to_string(),
        role: proto::Role::Agent as i32,
        parts: vec![proto::Part::default()],
        ..Default::default()
    }
}

// A 1.0 task, so it carries the history that 1.1 deprecates.
#[allow(deprecated)]
fn empty_part_task() -> proto::Task {
    proto::Task {
        id: "task-1".to_string(),
        history: vec![empty_part_message()],
        ..Default::default()
    }
}

fn sample_task(id: &str, state: TaskState) -> Task {
    Task::new(
        id.to_string(),
        "ctx-1",
        TaskStatus::new(state).with_message(sample_message(Role::Agent, "done", id)),
    )
}

fn sample_push_config(id: &str) -> TaskPushNotificationConfig {
    TaskPushNotificationConfig::new("task-1", "https://example.com/callback")
        .with_id(id.to_string())
        .with_token("tok-1")
}

fn sample_agent_card(target: &str) -> AgentCard {
    AgentCard::new(
        "SLIMRPC Test Agent",
        "Integration test agent",
        VERSION.to_string(),
    )
    .with_supported_interfaces(vec![AgentInterface::new(
        target,
        TRANSPORT_PROTOCOL_SLIMRPC,
    )])
    .with_default_input_modes(vec!["text/plain".to_string()])
    .with_default_output_modes(vec!["text/plain".to_string()])
}

fn send_message_request(task_id: &str) -> SendMessageRequest {
    SendMessageRequest::new(sample_message(Role::User, "hello", task_id))
}

/// How many identities the tests can hand out: one per app, and an app takes the next one.
const IDENTITIES: usize = 256;

/// The Ed25519 private keys (PKCS#8 PEM) of the test apps, and the JWKS that lists all of their
/// public keys. Every app trusts that JWKS, so the apps accept each other.
fn identities() -> &'static (Vec<String>, String) {
    static IDENTITIES_AND_TRUST_ANCHOR: OnceLock<(Vec<String>, String)> = OnceLock::new();
    IDENTITIES_AND_TRUST_ANCHOR.get_or_init(|| {
        let key_pairs: Vec<KeyPair> = (0..IDENTITIES)
            .map(|_| KeyPair::generate_for(&PKCS_ED25519).unwrap())
            .collect();
        let jwks: Vec<String> = key_pairs
            .iter()
            .map(|key_pair| {
                let x = URL_SAFE_NO_PAD.encode(key_pair.public_key_raw());
                format!(r#"{{"kty":"OKP","crv":"Ed25519","alg":"EdDSA","use":"sig","x":"{x}"}}"#)
            })
            .collect();
        (
            key_pairs.iter().map(KeyPair::serialize_pem).collect(),
            format!(r#"{{"keys":[{}]}}"#, jwks.join(",")),
        )
    })
}

/// The private key of a new identity, and the trust anchor.
fn next_identity() -> (&'static str, &'static str) {
    // The JWT verifier of the identity builds an HTTP client, which needs a TLS provider.
    slim_config::tls::provider::initialize_crypto_provider();
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let (private_keys, trust_anchor) = identities();
    let i = NEXT.fetch_add(1, Ordering::Relaxed);
    assert!(
        i < IDENTITIES,
        "the tests need more than {IDENTITIES} identities"
    );
    (&private_keys[i], trust_anchor)
}

/// Creates the app `name` on `service`, with a `did:key` identity that every other test app
/// trusts. Gives back the app and its notifications.
macro_rules! new_app {
    ($service:expr, $name:expr) => {{
        let (private_key, trust_anchor) = next_identity();
        $service
            .create_app_with_did_key($name, private_key, trust_anchor)
            .await
            .unwrap()
    }};
}

/// A2A-Version a real client sends (§3.6.1): the server rejects a request
/// without one (§3.6.2).
fn versioned_params() -> ServiceParams {
    ServiceParams::from([(SVC_PARAM_VERSION.to_string(), vec![VERSION.to_string()])])
}

fn version_metadata() -> std::collections::HashMap<String, String> {
    std::collections::HashMap::from([(SVC_PARAM_VERSION.to_string(), VERSION.to_string())])
}

struct TestEnv {
    test_name: String,
    service: Arc<Service>,
    server: Arc<Server>,
    _server_app: Arc<SlimApp>,
    server_name: Arc<Name>,
}

impl TestEnv {
    async fn new(test_name: &str) -> Self {
        let id = ID::new_with_name(Kind::new("slim").unwrap(), test_name).unwrap();
        let service = Arc::new(Service::new(id));

        let server_name = Name::from_strings(["org", "test", test_name]);
        let (server_app, server_notifications) = new_app!(service, &server_name);
        let server_app = Arc::new(server_app);
        let server = Arc::new(Server::new(
            server_app.clone(),
            server_app.app_name().clone(),
            server_notifications,
        ));

        Self {
            test_name: test_name.to_string(),
            service,
            server,
            _server_app: server_app,
            server_name: Arc::new(server_name),
        }
    }

    async fn start(&self) {
        let server = self.server.clone();
        tokio::spawn(async move {
            let _ = server.serve().await;
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    async fn shutdown(&self) {
        self.server.shutdown().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    async fn new_client_app(&self, suffix: &str) -> Arc<SlimApp> {
        let (private_key, trust_anchor) = next_identity();
        self.new_client_app_with_identity(suffix, private_key, trust_anchor)
            .await
    }

    async fn new_client_app_with_identity(
        &self,
        suffix: &str,
        private_key: &str,
        trust_anchor: &str,
    ) -> Arc<SlimApp> {
        let name = Name::from_strings([
            "org".to_string(),
            "test".to_string(),
            format!("{}-{suffix}", self.test_name),
        ]);
        let (app, _) = self
            .service
            .create_app_with_did_key(&name, private_key, trust_anchor)
            .await
            .unwrap();
        Arc::new(app)
    }

    async fn transport_with_identity(
        &self,
        suffix: &str,
        private_key: &str,
        trust_anchor: &str,
    ) -> SlimRpcTransport {
        let client_app = self
            .new_client_app_with_identity(suffix, private_key, trust_anchor)
            .await;
        SlimRpcTransport::new(client_app, self.server_name.clone())
    }

    async fn transport_with_connection(&self, suffix: &str) -> SlimRpcTransport {
        let client_app = self.new_client_app(suffix).await;
        SlimRpcTransport::new_with_connection(client_app, self.server_name.clone(), None)
    }

    async fn transport_from_channel(&self, suffix: &str) -> SlimRpcTransport {
        let client_app = self.new_client_app(suffix).await;
        let channel = Channel::new(client_app, self.server_name.clone());
        SlimRpcTransport::from_channel(channel)
    }

    async fn factory(&self, suffix: &str) -> SlimRpcTransportFactory {
        let client_app = self.new_client_app(suffix).await;
        SlimRpcTransportFactory::new(client_app)
    }

    async fn factory_with_connection(&self, suffix: &str) -> SlimRpcTransportFactory {
        let client_app = self.new_client_app(suffix).await;
        SlimRpcTransportFactory::new_with_connection(client_app, None)
    }

    fn target(&self) -> String {
        format!("org/test/{}", self.test_name)
    }
}

struct TestHandler {
    target: String,
    /// The `did:key` of the client that sends `identity-required`: its token's subject and
    /// issuer must both be this value.
    caller_did_key: Option<String>,
}

#[async_trait]
impl RequestHandler for TestHandler {
    async fn send_message(
        &self,
        ctx: &CallContext,
        req: SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError> {
        let params = &ctx.service_params;
        if req.message.as_ref().and_then(|m| m.task_id.as_deref()) == Some("metadata-required")
            && params.get("x-trace") != Some(&vec!["alpha, beta".to_string()])
        {
            return Err(A2AError::invalid_params("missing x-trace metadata"));
        }

        if req.message.as_ref().and_then(|m| m.task_id.as_deref()) == Some("identity-required") {
            // The caller's identity comes from the session: its SLIM name and
            // the verified subject and issuer of its token (both its own
            // `did:key`, not the server's or anyone else's), never the spoofed values it sent.
            let expected = self
                .caller_did_key
                .as_deref()
                .expect("the identity-required test names the caller");
            let single = |key: &str| match params.get(key).map(Vec::as_slice) {
                Some([value]) => Some(value.clone()),
                _ => None,
            };
            let slim_src = single(SLIM_SRC_METADATA_KEY).unwrap_or_default();
            let subject = single(SLIM_PEER_SUBJECT_METADATA_KEY).unwrap_or_default();
            let issuer = single(SLIM_PEER_ISSUER_METADATA_KEY).unwrap_or_default();
            if !slim_src.starts_with(&format!("{}-direct/", self.target))
                || subject != expected
                || issuer != expected
            {
                return Err(A2AError::invalid_params(format!(
                    "unexpected caller identity: {params:?}"
                )));
            }
        }

        if req.message.as_ref().and_then(|m| m.task_id.as_deref()) == Some("message-response") {
            return Ok(SendMessageResponse::Message(sample_message(
                Role::Agent,
                "pong",
                "message-response",
            )));
        }

        let task_id = req
            .message
            .and_then(|message| message.task_id)
            .unwrap_or_else(|| "task-1".to_string());

        Ok(SendMessageResponse::Task(sample_task(
            &task_id,
            TaskState::Completed,
        )))
    }

    async fn send_streaming_message(
        &self,
        _ctx: &CallContext,
        req: SendMessageRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        if req.message.as_ref().and_then(|m| m.task_id.as_deref()) == Some("stream-error") {
            return Ok(Box::pin(stream::iter(vec![
                Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
                    "task-1",
                    "ctx-1",
                    TaskStatus::new(TaskState::Working),
                ))),
                Err(A2AError::task_not_found("stream-error")),
            ])));
        }

        Ok(Box::pin(stream::iter(vec![
            Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
                "task-1",
                "ctx-1",
                TaskStatus::new(TaskState::Working),
            ))),
            Ok(StreamResponse::Task(sample_task(
                "task-1",
                TaskState::Completed,
            ))),
        ])))
    }

    async fn get_task(&self, _ctx: &CallContext, req: GetTaskRequest) -> Result<Task, A2AError> {
        if req.id == "missing" {
            return Err(A2AError::task_not_found(&req.id));
        }
        Ok(sample_task(&req.id, TaskState::Completed))
    }

    async fn list_tasks(
        &self,
        _ctx: &CallContext,
        _req: ListTasksRequest,
    ) -> Result<ListTasksResponse, A2AError> {
        Ok(ListTasksResponse::new(
            vec![sample_task("task-1", TaskState::Completed)],
            "next-page",
            1,
            1,
        ))
    }

    async fn cancel_task(
        &self,
        _ctx: &CallContext,
        req: CancelTaskRequest,
    ) -> Result<Task, A2AError> {
        if req.id == "missing" {
            return Err(A2AError::task_not_found(&req.id));
        }
        Ok(sample_task(&req.id, TaskState::Canceled))
    }

    async fn subscribe_to_task(
        &self,
        _ctx: &CallContext,
        req: SubscribeToTaskRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        if req.id == "missing" {
            return Err(A2AError::task_not_found(&req.id));
        }
        Ok(Box::pin(stream::once(async move {
            Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
                req.id,
                "ctx-1",
                TaskStatus::new(TaskState::Working),
            )))
        })))
    }

    async fn create_push_config(
        &self,
        _ctx: &CallContext,
        req: TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        if req.task_id == "missing" {
            return Err(A2AError::task_not_found(&req.task_id));
        }
        Ok(req)
    }

    async fn get_push_config(
        &self,
        _ctx: &CallContext,
        req: GetTaskPushNotificationConfigRequest,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        if req.id == "missing" {
            return Err(A2AError::task_not_found(&req.id));
        }
        Ok({
            let mut config =
                TaskPushNotificationConfig::new(req.task_id, "https://example.com/callback")
                    .with_id(req.id)
                    .with_token("tok-1");
            config.tenant = req.tenant;
            config
        })
    }

    async fn list_push_configs(
        &self,
        _ctx: &CallContext,
        req: ListTaskPushNotificationConfigsRequest,
    ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError> {
        Ok(ListTaskPushNotificationConfigsResponse::new(vec![{
            let mut config = sample_push_config("cfg-1");
            config.task_id = req.task_id;
            config.tenant = req.tenant;
            config
        }])
        .with_next_page_token("next"))
    }

    async fn delete_push_config(
        &self,
        _ctx: &CallContext,
        req: DeleteTaskPushNotificationConfigRequest,
    ) -> Result<(), A2AError> {
        if req.id == "missing" {
            return Err(A2AError::task_not_found(&req.id));
        }
        Ok(())
    }

    async fn get_extended_agent_card(
        &self,
        _ctx: &CallContext,
        _req: GetExtendedAgentCardRequest,
    ) -> Result<AgentCard, A2AError> {
        Ok(sample_agent_card(&format!("slimrpc://{}", self.target)))
    }
}

#[tokio::test]
async fn slimrpc_transport_end_to_end() {
    let env = TestEnv::new("transport-success").await;
    // The client's `did:key` is known up front, so the handler can pin the caller to it.
    let (client_key, trust_anchor) = next_identity();
    let client_did_key = slim_auth::did_key::ed25519_did_key_from_pkcs8_pem(client_key).unwrap();
    let handler = Arc::new(TestHandler {
        target: env.target(),
        caller_did_key: Some(client_did_key),
    });
    SlimRpcHandler::new(handler).register(&env.server);
    env.start().await;

    let transport = env
        .transport_with_identity("direct", client_key, trust_anchor)
        .await;
    let mut params = versioned_params();
    params.insert(
        "x-trace".to_string(),
        vec!["alpha".to_string(), "beta".to_string()],
    );

    let send_resp = transport
        .send_message(&params, &send_message_request("metadata-required"))
        .await
        .unwrap();
    assert!(matches!(send_resp, SendMessageResponse::Task(_)));

    let spoofed = ServiceParams::from([
        (SVC_PARAM_VERSION.to_string(), vec![VERSION.to_string()]),
        (
            SLIM_SRC_METADATA_KEY.to_string(),
            vec!["org/evil/app".to_string()],
        ),
        (
            SLIM_PEER_SUBJECT_METADATA_KEY.to_string(),
            vec!["did:key:spoofed".to_string()],
        ),
        (
            SLIM_PEER_ISSUER_METADATA_KEY.to_string(),
            vec!["https://evil.example".to_string()],
        ),
    ]);
    let send_resp = transport
        .send_message(&spoofed, &send_message_request("identity-required"))
        .await
        .unwrap();
    assert!(matches!(send_resp, SendMessageResponse::Task(_)));

    let send_resp = transport
        .send_message(
            &versioned_params(),
            &send_message_request("message-response"),
        )
        .await
        .unwrap();
    assert!(matches!(send_resp, SendMessageResponse::Message(_)));

    let task = transport
        .get_task(
            &versioned_params(),
            &GetTaskRequest::new("task-1").with_history_length(1),
        )
        .await
        .unwrap();
    assert_eq!(task.id, "task-1");

    let list = transport
        .list_tasks(
            &versioned_params(),
            &ListTasksRequest::default()
                .with_context_id("ctx-1")
                .with_status(TaskState::Completed)
                .with_page_size(1)
                .with_page_token("token-1")
                .with_history_length(1)
                .with_include_artifacts(true),
        )
        .await
        .unwrap();
    assert_eq!(list.tasks.len(), 1);

    let canceled = transport
        .cancel_task(&versioned_params(), &CancelTaskRequest::new("task-1"))
        .await
        .unwrap();
    assert_eq!(canceled.status.state, TaskState::Canceled);

    let created = transport
        .create_push_config(&versioned_params(), &sample_push_config("cfg-1"))
        .await
        .unwrap();
    assert_eq!(created.id.as_deref(), Some("cfg-1"));

    let fetched = transport
        .get_push_config(
            &versioned_params(),
            &GetTaskPushNotificationConfigRequest::new("task-1", "cfg-1"),
        )
        .await
        .unwrap();
    assert_eq!(fetched.id.as_deref(), Some("cfg-1"));

    let configs = transport
        .list_push_configs(
            &versioned_params(),
            &ListTaskPushNotificationConfigsRequest::new("task-1")
                .with_page_size(10)
                .with_page_token("token-1"),
        )
        .await
        .unwrap();
    assert_eq!(configs.configs.len(), 1);

    transport
        .delete_push_config(
            &versioned_params(),
            &DeleteTaskPushNotificationConfigRequest::new("task-1", "cfg-1"),
        )
        .await
        .unwrap();

    let card = transport
        .get_extended_agent_card(&versioned_params(), &GetExtendedAgentCardRequest::default())
        .await
        .unwrap();
    assert_eq!(card.name, "SLIMRPC Test Agent");

    transport.destroy().await.unwrap();
    env.shutdown().await;
}

#[tokio::test]
async fn slimrpc_transport_streaming_and_factory_paths() {
    let env = TestEnv::new("transport-streams").await;
    let handler = Arc::new(TestHandler {
        target: env.target(),
        caller_did_key: None,
    });
    SlimRpcHandler::new(handler).register(&env.server);
    env.start().await;

    let transport = env.transport_from_channel("channel").await;

    let stream = transport
        .send_streaming_message(&versioned_params(), &send_message_request("task-1"))
        .await
        .unwrap();
    let events: Vec<_> = stream.collect().await;
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[0].as_ref().unwrap(),
        StreamResponse::StatusUpdate(_)
    ));

    let stream = transport
        .send_streaming_message(&versioned_params(), &send_message_request("stream-error"))
        .await
        .unwrap();
    let events: Vec<_> = stream.collect().await;
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[1].as_ref().unwrap_err().code,
        error_code::TASK_NOT_FOUND
    );

    let subscribe_stream = transport
        .subscribe_to_task(&versioned_params(), &SubscribeToTaskRequest::new("task-1"))
        .await
        .unwrap();
    let subscribe_events: Vec<_> = subscribe_stream.collect().await;
    assert_eq!(subscribe_events.len(), 1);

    for error in [
        transport
            .get_task(&versioned_params(), &GetTaskRequest::new("missing"))
            .await
            .unwrap_err(),
        transport
            .cancel_task(&versioned_params(), &CancelTaskRequest::new("missing"))
            .await
            .unwrap_err(),
        transport
            .create_push_config(&versioned_params(), &{
                let mut config = sample_push_config("cfg-1");
                config.task_id = "missing".to_string();
                config
            })
            .await
            .unwrap_err(),
        transport
            .get_push_config(
                &versioned_params(),
                &GetTaskPushNotificationConfigRequest::new("task-1", "missing"),
            )
            .await
            .unwrap_err(),
        transport
            .delete_push_config(
                &versioned_params(),
                &DeleteTaskPushNotificationConfigRequest::new("task-1", "missing"),
            )
            .await
            .unwrap_err(),
    ] {
        assert_eq!(error.code, error_code::TASK_NOT_FOUND);
    }

    let subscribe_stream = transport
        .subscribe_to_task(&versioned_params(), &SubscribeToTaskRequest::new("missing"))
        .await
        .unwrap();
    let subscribe_events: Vec<_> = subscribe_stream.collect().await;
    assert_eq!(subscribe_events.len(), 1);
    assert_eq!(
        subscribe_events[0].as_ref().unwrap_err().code,
        error_code::TASK_NOT_FOUND,
    );

    let factory = env.factory("factory").await;
    assert_eq!(factory.protocol(), TRANSPORT_PROTOCOL_SLIMRPC);
    let transport = factory
        .create(
            &sample_agent_card(&format!("slimrpc://{}", env.target())),
            &AgentInterface::new(
                format!("slim://{}", env.target()),
                TRANSPORT_PROTOCOL_SLIMRPC,
            ),
        )
        .await
        .unwrap();
    transport.destroy().await.unwrap();

    let factory = env.factory_with_connection("factory-connection").await;
    let transport = factory
        .create(
            &sample_agent_card(&env.target()),
            &AgentInterface::new(env.target(), TRANSPORT_PROTOCOL_SLIMRPC),
        )
        .await
        .unwrap();
    transport.destroy().await.unwrap();

    let error = factory
        .create(
            &sample_agent_card("bad-target"),
            &AgentInterface::new("bad-target", TRANSPORT_PROTOCOL_SLIMRPC),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, error_code::INVALID_PARAMS);

    env.shutdown().await;
}

#[tokio::test]
async fn slimrpc_transport_reports_malformed_payloads() {
    let env = TestEnv::new("transport-malformed").await;

    env.server.register_unary_unary(
        A2A_SERVICE_NAME,
        GET_TASK_METHOD,
        |_request: Vec<u8>, _context| async move { Ok(vec![0xff]) },
    );
    env.server.register_unary_unary(
        A2A_SERVICE_NAME,
        SEND_MESSAGE_METHOD,
        |_request: Vec<u8>, _context| async move {
            Ok(a2a_pb::proto::SendMessageResponse::default().encode_to_vec())
        },
    );
    env.server.register_unary_stream(
        A2A_SERVICE_NAME,
        SEND_STREAMING_MESSAGE_METHOD,
        |_request: Vec<u8>, _context| async move {
            Ok(stream::iter(vec![Ok::<Vec<u8>, RpcError>(vec![0xff])]))
        },
    );
    env.start().await;

    let transport = env.transport_with_connection("malformed").await;

    let error = transport
        .get_task(&versioned_params(), &GetTaskRequest::new("task-1"))
        .await
        .unwrap_err();
    assert_eq!(error.code, error_code::INTERNAL_ERROR);
    assert!(error.message.contains("invalid Task payload"));

    let error = transport
        .send_message(&versioned_params(), &send_message_request("empty-response"))
        .await
        .unwrap_err();
    assert_eq!(error.code, error_code::INTERNAL_ERROR);
    assert!(
        error.message.contains("empty SendMessageResponse payload")
            || error.message.contains("No response received")
    );

    let stream = transport
        .send_streaming_message(&versioned_params(), &send_message_request("empty-stream"))
        .await
        .unwrap();
    let events: Vec<_> = stream.collect().await;
    assert_eq!(events.len(), 1);
    let error = events.into_iter().next().unwrap().unwrap_err();
    assert_eq!(error.code, error_code::INTERNAL_ERROR);
    assert!(error.message.contains("invalid StreamResponse payload"));

    env.shutdown().await;
}

/// §3.6.2: an absent version (0.3) or one the handler does not serve is
/// refused before the handler runs.
#[tokio::test]
async fn slimrpc_server_rejects_an_unsupported_version() {
    let env = TestEnv::new("server-version").await;
    let handler = Arc::new(TestHandler {
        target: env.target(),
        caller_did_key: None,
    });
    SlimRpcHandler::new(handler).register(&env.server);
    env.start().await;
    let transport = env.transport_from_channel("version").await;

    let v1_1 = ServiceParams::from([(SVC_PARAM_VERSION.to_string(), vec!["1.1".to_string()])]);
    for (params, requested) in [(ServiceParams::new(), "0.3"), (v1_1, "1.1")] {
        let request = GetTaskRequest::new("task-1");
        let error = transport.get_task(&params, &request).await.unwrap_err();
        assert_eq!(error.message, format!("version not supported: {requested}"));
    }
    let request = GetTaskRequest::new("task-1");
    assert!(
        transport
            .get_task(&versioned_params(), &request)
            .await
            .is_ok()
    );

    env.shutdown().await;
}

/// `Part.content` is a required oneof and `message` a REQUIRED field in
/// a2a.proto: a request without either is INVALID_ARGUMENT naming the field,
/// on SendMessage and SendStreamingMessage alike.
#[tokio::test]
async fn slimrpc_server_rejects_a_missing_message_and_a_part_without_content() {
    let env = TestEnv::new("server-invalid-request").await;
    let handler = Arc::new(TestHandler {
        target: env.target(),
        caller_did_key: None,
    });
    SlimRpcHandler::new(handler).register(&env.server);
    env.start().await;
    let channel = Channel::new(env.new_client_app("raw").await, env.server_name.clone());

    let cases = [
        (
            Some(empty_part_message()),
            format!("message.parts[0]: {NO_PART_CONTENT}"),
        ),
        (None, "message: is required".to_string()),
    ];
    for (message, expected) in cases {
        let request = proto::SendMessageRequest {
            message,
            ..Default::default()
        }
        .encode_to_vec();

        let error = channel
            .unary::<Vec<u8>, Vec<u8>>(
                A2A_SERVICE_NAME,
                SEND_MESSAGE_METHOD,
                request.clone(),
                None,
                Some(version_metadata()),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), RpcCode::InvalidArgument, "{error:?}");
        assert!(error.message().contains(&expected), "{error:?}");

        let events = channel.unary_stream::<Vec<u8>, Vec<u8>>(
            A2A_SERVICE_NAME,
            SEND_STREAMING_MESSAGE_METHOD,
            request,
            None,
            Some(version_metadata()),
        );
        futures::pin_mut!(events);
        let error = events.next().await.expect("an error item").unwrap_err();
        assert_eq!(error.code(), RpcCode::InvalidArgument, "{error:?}");
        assert!(error.message().contains(&expected), "{error:?}");
    }

    env.shutdown().await;
}

/// A response that carries a part without content is the peer's fault: the
/// client reports INTERNAL_ERROR naming the part, as the JSON-RPC client does,
/// not INVALID_PARAMS, which would blame the caller's request.
#[tokio::test]
async fn slimrpc_transport_reports_a_part_without_content_in_a_response_as_internal() {
    let env = TestEnv::new("transport-empty-part").await;

    for method in [GET_TASK_METHOD, "CancelTask"] {
        env.server.register_unary_unary(
            A2A_SERVICE_NAME,
            method,
            |_request: Vec<u8>, _context| async move { Ok(empty_part_task().encode_to_vec()) },
        );
    }
    env.server.register_unary_unary(
        A2A_SERVICE_NAME,
        "ListTasks",
        |_request: Vec<u8>, _context| async move {
            Ok(proto::ListTasksResponse {
                tasks: vec![proto::Task::default(), empty_part_task()],
                ..Default::default()
            }
            .encode_to_vec())
        },
    );
    env.server.register_unary_unary(
        A2A_SERVICE_NAME,
        SEND_MESSAGE_METHOD,
        |_request: Vec<u8>, _context| async move {
            Ok(proto::SendMessageResponse {
                payload: Some(proto::send_message_response::Payload::Task(
                    empty_part_task(),
                )),
            }
            .encode_to_vec())
        },
    );
    for method in [SEND_STREAMING_MESSAGE_METHOD, "SubscribeToTask"] {
        env.server.register_unary_stream(
            A2A_SERVICE_NAME,
            method,
            |_request: Vec<u8>, _context| async move {
                let event = proto::StreamResponse {
                    payload: Some(proto::stream_response::Payload::Task(empty_part_task())),
                };
                Ok(stream::iter(vec![Ok::<Vec<u8>, RpcError>(
                    event.encode_to_vec(),
                )]))
            },
        );
    }
    env.start().await;

    let transport = env.transport_with_connection("empty-part").await;
    let params = versioned_params();
    let in_task = format!("history[0].parts[0]: {NO_PART_CONTENT}");
    let internal = |error: A2AError, path: &str| {
        assert_eq!(error.code, error_code::INTERNAL_ERROR, "{error:?}");
        assert_eq!(error.message, format!("invalid response: {path}{in_task}"));
    };

    internal(
        transport
            .send_message(&params, &send_message_request("empty-part"))
            .await
            .unwrap_err(),
        "task.",
    );
    internal(
        transport
            .get_task(&params, &GetTaskRequest::new("task-1"))
            .await
            .unwrap_err(),
        "",
    );
    internal(
        transport
            .list_tasks(&params, &ListTasksRequest::default())
            .await
            .unwrap_err(),
        "tasks[1].",
    );
    internal(
        transport
            .cancel_task(&params, &CancelTaskRequest::new("task-1"))
            .await
            .unwrap_err(),
        "",
    );
    let sent = transport
        .send_streaming_message(&params, &send_message_request("empty-part"))
        .await
        .unwrap();
    let subscribed = transport
        .subscribe_to_task(&params, &SubscribeToTaskRequest::new("task-1"))
        .await
        .unwrap();
    for events in [sent, subscribed] {
        let events: Vec<_> = events.collect().await;
        assert_eq!(events.len(), 1);
        internal(events.into_iter().next().unwrap().unwrap_err(), "task.");
    }

    env.shutdown().await;
}

/// Group `Collaborate`: every member independently broadcasts one intro `Message`
/// to the others over its own group channel, and every other member's listen-only
/// `register_collaborate` handler receives it — proving the SLIMRPC collaborative
/// channel extension's many-to-many delivery end to end (not just moderator-to-
/// members fan-out).
#[tokio::test]
async fn slimrpc_collaborate_broadcasts_to_every_other_member() {
    use std::sync::Mutex;

    const MEMBERS: [&str; 3] = ["avatar", "agent-a", "agent-b"];

    let service = Arc::new(Service::new(
        ID::new_with_name(Kind::new("slim").unwrap(), "collab-group").unwrap(),
    ));

    struct Member {
        name: Arc<Name>,
        app: Arc<SlimApp>,
        received: Arc<Mutex<Vec<Message>>>,
    }

    let mut members = Vec::new();
    for suffix in MEMBERS {
        let name = Arc::new(Name::from_strings([
            "org",
            "test",
            &format!("collab-{suffix}"),
        ]));
        let (app, notifications) = new_app!(service, &name);
        let app = Arc::new(app);

        let server = Arc::new(Server::new(
            app.clone(),
            app.app_name().clone(),
            notifications,
        ));
        let received = Arc::new(Mutex::new(Vec::new()));
        let received_for_handler = received.clone();
        a2a_slimrpc::register_collaborate(&server, move |message| {
            received_for_handler.lock().unwrap().push(message);
        });
        tokio::spawn(async move {
            let _ = server.serve().await;
        });

        members.push(Member {
            name,
            app,
            received,
        });
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Every member independently broadcasts its own intro to the other two.
    let mut senders = Vec::new();
    for (i, member) in members.iter().enumerate() {
        let others: Vec<Arc<Name>> = members
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .map(|(_, m)| m.name.clone())
            .collect();
        let transport = SlimRpcTransport::new_group(member.app.clone(), others).unwrap();
        let intro = sample_message(
            Role::Agent,
            &format!("hi, I am {}", MEMBERS[i]),
            "collaborate",
        );
        let outbound = stream::once(async move { intro });
        senders.push(tokio::spawn(async move {
            let replies = transport.collaborate(outbound, Some(Duration::from_secs(5)));
            futures::pin_mut!(replies);
            // Everyone else is listen-only, so this drains to nothing; the point
            // is proving the broadcast send doesn't error.
            while let Some(reply) = replies.next().await {
                reply.expect("collaborate reply stream should not error");
            }
        }));
    }
    for sender in senders {
        sender.await.expect("collaborate sender task panicked");
    }

    tokio::time::sleep(Duration::from_millis(300)).await;

    for (i, member) in members.iter().enumerate() {
        let received = member.received.lock().unwrap();
        for (j, other) in MEMBERS.iter().enumerate() {
            if i == j {
                continue;
            }
            let expected = format!("hi, I am {other}");
            assert!(
                received.iter().any(|m| m.text() == Some(expected.as_str())),
                "{} did not receive {other}'s intro; got {:?}",
                MEMBERS[i],
                received.iter().map(|m| m.text()).collect::<Vec<_>>()
            );
        }
    }
}

/// A reply on a `Collaborate` session comes back to the sender as a `Message`
/// attributed to the member that sent it, and a reply whose part carries no
/// content as INTERNAL_ERROR: the member sent it, not the caller.
#[tokio::test]
async fn slimrpc_collaborate_replies_are_attributed_to_their_sender() {
    let service = Arc::new(Service::new(
        ID::new_with_name(Kind::new("slim").unwrap(), "collab-echo").unwrap(),
    ));
    let mut apps = Vec::new();
    for suffix in ["echo", "asker"] {
        let name = Arc::new(Name::from_strings([
            "org",
            "test",
            &format!("collab-{suffix}"),
        ]));
        let (app, notifications) = new_app!(service, &name);
        apps.push((name, Arc::new(app), notifications));
    }
    let (echo_name, echo_app, notifications) = apps.remove(0);
    let (_, asker_app, _) = apps.remove(0);

    // The echo member answers every broadcast with the same bytes, then with
    // a message whose part carries no content.
    let server = Arc::new(Server::new(
        echo_app.clone(),
        echo_app.app_name().clone(),
        notifications,
    ));
    server.register_stream_stream::<_, Vec<u8>, Vec<u8>, _, _>(
        COLLABORATE_SERVICE_NAME,
        COLLABORATE_METHOD,
        |inbound: slim_rpc::DecodedStream<Vec<u8>>, _context: slim_rpc::Context| async move {
            Ok(inbound
                .flat_map(|echo| stream::iter([echo, Ok(empty_part_message().encode_to_vec())])))
        },
    );
    tokio::spawn(async move {
        let _ = server.serve().await;
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    let transport = SlimRpcTransport::new_group(asker_app, vec![echo_name.clone()]).unwrap();
    let outbound = stream::once(async { sample_message(Role::Agent, "hello", "collaborate") });
    let replies = transport.collaborate(outbound, Some(Duration::from_secs(5)));
    futures::pin_mut!(replies);
    let reply = replies.next().await.expect("one reply").unwrap();
    assert_eq!(reply.text(), Some("hello"));
    let source = reply.metadata.as_ref().unwrap()[SLIM_SRC_METADATA_KEY]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        source.starts_with("org/test/collab-echo/"),
        "{source} is not the echo member"
    );

    let error = replies.next().await.expect("a second reply").unwrap_err();
    assert_eq!(error.code, error_code::INTERNAL_ERROR);
    assert_eq!(
        error.message,
        format!("invalid response: parts[0]: {NO_PART_CONTENT}")
    );
}

/// The log lines of one test, captured on the test's own thread.
#[derive(Clone, Default)]
struct Logs(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Logs;

    fn make_writer(&'a self) -> Logs {
        self.clone()
    }
}

/// A listen-only member drops a broadcast it cannot deliver, says why in the
/// log and keeps receiving the ones after it.
#[tokio::test]
async fn slimrpc_collaborate_drops_a_message_it_cannot_deliver() {
    use std::sync::Mutex;

    let logs = Logs::default();
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .finish(),
    );

    let service = Arc::new(Service::new(
        ID::new_with_name(Kind::new("slim").unwrap(), "collab-invalid").unwrap(),
    ));
    let mut apps = Vec::new();
    for suffix in ["listener", "sender"] {
        let name = Arc::new(Name::from_strings([
            "org",
            "test",
            &format!("collab-invalid-{suffix}"),
        ]));
        let (app, notifications) = new_app!(service, &name);
        apps.push((name, Arc::new(app), notifications));
    }
    let (listener_name, listener_app, notifications) = apps.remove(0);
    let (_, sender_app, _) = apps.remove(0);

    let server = Arc::new(Server::new(
        listener_app.clone(),
        listener_app.app_name().clone(),
        notifications,
    ));
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    a2a_slimrpc::register_collaborate(&server, move |message| {
        sink.lock().unwrap().push(message);
    });
    tokio::spawn(async move {
        let _ = server.serve().await;
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    let channel = Channel::new_group(sender_app, vec![listener_name]).unwrap();
    let valid =
        a2a_pb::pbconv::to_proto_message(&sample_message(Role::Agent, "after", "collaborate"));
    let empty_part = proto::Message {
        message_id: "msg\nempty".to_string(),
        ..empty_part_message()
    };
    let outbound = stream::iter([
        empty_part.encode_to_vec(),
        vec![0xff],
        valid.encode_to_vec(),
    ]);
    let replies = channel.multicast_stream_stream::<Vec<u8>, Vec<u8>>(
        COLLABORATE_SERVICE_NAME,
        COLLABORATE_METHOD,
        outbound,
        Some(Duration::from_secs(5)),
        None,
    );
    futures::pin_mut!(replies);
    while replies.next().await.is_some() {}
    // Items are handled in order, so the last one arriving ends the wait.
    tokio::time::timeout(Duration::from_secs(5), async {
        while received.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the valid message is delivered");

    let received = received.lock().unwrap();
    assert_eq!(
        received.iter().map(|m| m.text()).collect::<Vec<_>>(),
        [Some("after")]
    );
    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert_eq!(
        logs.matches("dropping a Collaborate message").count(),
        2,
        "{logs}"
    );
    // The newline in the peer's message id reaches the log escaped.
    assert!(logs.contains(r"(message msg\nempty)"), "{logs}");
    assert!(logs.contains("invalid Message payload"), "{logs}");
}

/// The client at A2A 1.1 over SLIMRPC: what it sends reaches the handler, in
/// 1.1 only, and a refused guard reads back as a mismatch.
#[cfg(feature = "unstable-1-1")]
mod client_1_1 {
    use std::sync::Mutex;

    use a2a_client::A2AClient;
    use a2a_server::{AgentExecutor, DefaultRequestHandler, ExecutorContext, InMemoryTaskStore};
    use serde_json::{Value, json};

    use super::*;

    /// Asks for input on "ask", and completes on anything else.
    struct Turns;

    impl AgentExecutor for Turns {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let asks = ctx.message.as_ref().and_then(Message::text) == Some("ask");
            let state = if asks {
                TaskState::InputRequired
            } else {
                TaskState::Completed
            };
            let status = TaskStatus::new(state);
            let update = TaskStatusUpdateEvent::new(ctx.task_id, ctx.context_id, status);
            stream::iter([Ok(StreamResponse::StatusUpdate(update))]).boxed()
        }

        fn cancel(
            &self,
            _: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            stream::empty().boxed()
        }
    }

    /// The default handler, keeping each call with its version and request.
    struct Recorder {
        inner: DefaultRequestHandler,
        calls: Mutex<Vec<(&'static str, A2AVersion, Value)>>,
    }

    impl Recorder {
        fn calls(&self, method: &str) -> Vec<(A2AVersion, Value)> {
            let calls = self.calls.lock().unwrap();
            let named = calls.iter().filter(|(name, _, _)| *name == method);
            named
                .map(|(_, version, json)| (*version, json.clone()))
                .collect()
        }
    }

    macro_rules! record {
        ($($method:ident($request:ty) -> $response:ty;)*) => {
            #[async_trait]
            impl RequestHandler for Recorder {
                fn supported_versions(&self) -> &[A2AVersion] {
                    self.inner.supported_versions()
                }

                $(async fn $method(
                    &self,
                    ctx: &CallContext,
                    req: $request,
                ) -> Result<$response, A2AError> {
                    let json = serde_json::to_value(&req).unwrap();
                    let call = (stringify!($method), ctx.version, json);
                    self.calls.lock().unwrap().push(call);
                    self.inner.$method(ctx, req).await
                })*
            }
        };
    }

    record! {
        send_message(SendMessageRequest) -> SendMessageResponse;
        send_streaming_message(SendMessageRequest)
            -> BoxStream<'static, Result<StreamResponse, A2AError>>;
        get_task(GetTaskRequest) -> Task;
        list_tasks(ListTasksRequest) -> ListTasksResponse;
        cancel_task(CancelTaskRequest) -> Task;
        subscribe_to_task(SubscribeToTaskRequest)
            -> BoxStream<'static, Result<StreamResponse, A2AError>>;
        create_push_config(TaskPushNotificationConfig) -> TaskPushNotificationConfig;
        get_push_config(GetTaskPushNotificationConfigRequest) -> TaskPushNotificationConfig;
        list_push_configs(ListTaskPushNotificationConfigsRequest)
            -> ListTaskPushNotificationConfigsResponse;
        delete_push_config(DeleteTaskPushNotificationConfigRequest) -> ();
        get_extended_agent_card(GetExtendedAgentCardRequest) -> AgentCard;
    }

    fn guarded(task: &Task, generation: i64) -> SendMessageRequest {
        let mut message = Message::new(Role::User, vec![Part::text("late")]);
        message.task_id = Some(task.id.clone());
        let configuration = SendMessageConfiguration::default()
            .with_if_generation_match(generation)
            .with_task_view(TaskView::Summary);
        SendMessageRequest::new(message).with_configuration(configuration)
    }

    #[tokio::test]
    async fn slimrpc_client_sends_the_1_1_fields_only_as_1_1() {
        let env = TestEnv::new("client-1-1").await;
        let inner = DefaultRequestHandler::new(Turns, InMemoryTaskStore::new())
            .with_protocol_versions([A2AVersion::V1_0, A2AVersion::V1_1]);
        let server = Arc::new(Recorder {
            inner,
            calls: Mutex::default(),
        });
        SlimRpcHandler::new(server.clone()).register(&env.server);
        env.start().await;

        let transport = env.transport_from_channel("new").await;
        let client = A2AClient::new(transport).with_version(A2AVersion::V1_1);
        let ask = Message::new(Role::User, vec![Part::text("ask")]);
        let Ok(SendMessageResponse::Task(task)) =
            client.send_message(&SendMessageRequest::new(ask)).await
        else {
            panic!("not a task");
        };
        let generation = task.generation.unwrap();

        let get = GetTaskRequest::new(&task.id)
            .with_view(TaskView::Summary)
            .with_current_generation(generation - 1);
        client.get_task(&get).await.unwrap();
        let list = ListTasksRequest::default().with_view(TaskView::Summary);
        client.list_tasks(&list).await.unwrap();
        // The call goes out when the stream is first polled, and a generation
        // the server no longer keeps is answered with the task.
        let resume =
            SubscribeToTaskRequest::new(&task.id).with_last_seen_generation(generation - 1);
        let mut events = client.subscribe_to_task(&resume).await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(10), events.next()).await;
        assert!(matches!(first, Ok(Some(Ok(StreamResponse::Task(_))))));
        drop(events);
        // SLIMRPC carries the code of a mismatch, and no more.
        let refused = client
            .send_message(&guarded(&task, generation - 1))
            .await
            .unwrap_err();
        assert_eq!(refused.code, error_code::TASK_GENERATION_MISMATCH);
        assert!(refused.generation_mismatch().is_none());

        let view = json!("TASK_VIEW_SUMMARY");
        let polls = server.calls("get_task");
        assert_eq!(polls[0].0, A2AVersion::V1_1);
        assert_eq!(polls[0].1["view"], view);
        assert_eq!(
            polls[0].1["currentGeneration"],
            json!((generation - 1).to_string())
        );
        assert_eq!(server.calls("list_tasks")[0].1["view"], view);
        let subscribed = server.calls("subscribe_to_task");
        assert_eq!(subscribed[0].0, A2AVersion::V1_1);
        assert_eq!(
            subscribed[0].1["lastSeenGeneration"],
            json!((generation - 1).to_string())
        );
        let sends = server.calls("send_message");
        let guard = json!({"ifGenerationMatch": (generation - 1).to_string(), "taskView": view});
        assert_eq!(sends[1].0, A2AVersion::V1_1);
        assert_eq!(sends[1].1["configuration"], guard);

        // The same call from a client that speaks 1.0 carries none of it.
        let old = A2AClient::new(env.transport_from_channel("old").await);
        let get = GetTaskRequest::new(&task.id)
            .with_view(TaskView::Summary)
            .with_current_generation(generation - 1);
        old.get_task(&get).await.unwrap();
        let polls = server.calls("get_task");
        assert_eq!(polls[1].0, A2AVersion::V1_0);
        assert!(polls[1].1.get("view").is_none());
        assert!(polls[1].1.get("currentGeneration").is_none());

        env.shutdown().await;
    }
}
