// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use a2a::event::StreamResponse;
use a2a::*;
#[cfg(feature = "unstable-1-1")]
use a2a_client::LiveSession;
use a2a_client::transport::{ServiceParams, Transport, TransportFactory};
use a2a_pb::pbconv;
use a2a_pb::proto::a2a_service_client::A2aServiceClient;
use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use std::time::Duration;

#[cfg(feature = "unstable-1-1")]
use tokio::sync::mpsc;
#[cfg(feature = "unstable-1-1")]
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Channel, Endpoint};

use crate::errors::status_to_a2a_error;

/// How a [`GrpcTransport`] notices that its connection is gone, as a NAT or a
/// firewall can drop one without telling either end.
///
/// The default sends TCP keepalive probes after 15 s of silence, as the
/// JSON-RPC and REST clients do, and no HTTP/2 PING. A PING is for a proxy
/// that cuts a quiet connection, and a server may refuse it: Go's gRPC server
/// by default answers a client that pings more often than every 5 minutes with
/// GOAWAY `too_many_pings`. Turn it on with
/// [`with_ping_interval`](Self::with_ping_interval) only for a server that
/// allows it, and keep it at 5 minutes or more when unsure. A PING is sent
/// only while a call or stream is open. A channel from
/// [`GrpcTransport::from_channel`] keeps the settings it was built with.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeepAlive {
    /// The silence after which TCP probes start, repeated at that interval,
    /// three in all. `None` sends none.
    pub tcp: Option<Duration>,
    /// The silence on a connection with an open call after which an HTTP/2
    /// PING is sent. `None` sends none.
    pub ping_interval: Option<Duration>,
    /// How long a PING may go unanswered before the connection is dropped.
    pub ping_timeout: Duration,
}

impl KeepAlive {
    /// Cut the TCP probes' silence to `silence`, or turn them off with `None`.
    pub fn with_tcp(mut self, silence: Option<Duration>) -> Self {
        self.tcp = silence;
        self
    }

    /// Send an HTTP/2 PING after `interval` of silence on a connection with
    /// an open call or stream.
    pub fn with_ping_interval(mut self, interval: Duration) -> Self {
        self.ping_interval = Some(interval);
        self
    }

    /// Drop the connection when a PING is not answered within `timeout`.
    pub fn with_ping_timeout(mut self, timeout: Duration) -> Self {
        self.ping_timeout = timeout;
        self
    }

    fn apply(&self, endpoint: Endpoint) -> Endpoint {
        let endpoint = endpoint
            .tcp_keepalive(self.tcp)
            .tcp_keepalive_interval(self.tcp)
            .tcp_keepalive_retries(self.tcp.map(|_| 3));
        match self.ping_interval {
            Some(interval) => endpoint
                .http2_keep_alive_interval(interval)
                .keep_alive_timeout(self.ping_timeout)
                .keep_alive_while_idle(false),
            None => endpoint,
        }
    }
}

impl Default for KeepAlive {
    /// TCP probes after 15 s, no PING, and 20 s to answer one if enabled.
    fn default() -> Self {
        KeepAlive {
            tcp: Some(Duration::from_secs(15)),
            ping_interval: None,
            ping_timeout: Duration::from_secs(20),
        }
    }
}

/// gRPC transport — implements the `Transport` trait using tonic gRPC client.
///
/// Converts native A2A types to proto types via `a2a_pb::pbconv`,
/// calls the gRPC service, and converts responses back.
pub struct GrpcTransport {
    channel: Channel,
}

fn normalize_grpc_endpoint(endpoint: &str) -> String {
    if endpoint.contains("://") {
        endpoint.to_string()
    } else {
        format!("http://{endpoint}")
    }
}

fn endpoint_for(url: &str, keep_alive: &KeepAlive) -> Result<Endpoint, A2AError> {
    Endpoint::from_shared(normalize_grpc_endpoint(url))
        .map(|endpoint| keep_alive.apply(endpoint))
        .map_err(|e| A2AError::internal(format!("gRPC endpoint error: {e}")))
}

impl GrpcTransport {
    /// Connects with the default [`KeepAlive`].
    pub async fn connect(endpoint: impl Into<String>) -> Result<Self, A2AError> {
        Self::connect_with(endpoint, KeepAlive::default()).await
    }

    /// Connects, and watches the connection as `keep_alive` says.
    pub async fn connect_with(
        endpoint: impl Into<String>,
        keep_alive: KeepAlive,
    ) -> Result<Self, A2AError> {
        let channel = endpoint_for(&endpoint.into(), &keep_alive)?
            .connect()
            .await
            .map_err(|e| A2AError::internal(format!("gRPC connect error: {e}")))?;
        Ok(GrpcTransport { channel })
    }

    pub fn from_channel(channel: Channel) -> Self {
        GrpcTransport { channel }
    }

    fn client(&self) -> A2aServiceClient<Channel> {
        A2aServiceClient::new(self.channel.clone())
    }
}

/// How many requests of a live exchange wait to be sent.
#[cfg(feature = "unstable-1-1")]
const LIVE_UPLINK_BUFFER: usize = 16;

/// Convert `ServiceParams` to gRPC metadata.
fn service_params_to_metadata(params: &ServiceParams) -> tonic::metadata::MetadataMap {
    let mut metadata = tonic::metadata::MetadataMap::new();
    for (key, values) in params {
        if let Ok(key) = tonic::metadata::MetadataKey::from_bytes(key.as_bytes()) {
            for value in values {
                // One entry per value: `insert` would keep only the last. The
                // Go server does not split a comma-joined value (§10.2).
                if let Ok(val) = value.parse() {
                    metadata.append(key.clone(), val);
                }
            }
        }
    }
    metadata
}

fn make_request<T>(params: &ServiceParams, msg: T) -> tonic::Request<T> {
    let mut req = tonic::Request::new(msg);
    let metadata = service_params_to_metadata(params);
    *req.metadata_mut() = metadata;
    req
}

#[async_trait]
impl Transport for GrpcTransport {
    async fn send_message(
        &self,
        params: &ServiceParams,
        req: &SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError> {
        let proto_req = pbconv::to_proto_send_message_request(req);
        let grpc_req = make_request(params, proto_req);
        let mut client = self.client();
        let response = client
            .send_message(grpc_req)
            .await
            .map_err(|s| status_to_a2a_error(&s))?;
        pbconv::from_proto_send_message_response(response.get_ref())
            .map_err(pbconv::invalid_response)?
            .ok_or_else(|| A2AError::internal("empty SendMessageResponse payload"))
    }

    async fn send_streaming_message(
        &self,
        params: &ServiceParams,
        req: &SendMessageRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        let proto_req = pbconv::to_proto_send_message_request(req);
        let grpc_req = make_request(params, proto_req);
        let mut client = self.client();
        let response = client
            .send_streaming_message(grpc_req)
            .await
            .map_err(|s| status_to_a2a_error(&s))?;
        Ok(decode_stream(response.into_inner()))
    }

    #[cfg(feature = "unstable-1-1")]
    async fn send_live_message(
        &self,
        params: &ServiceParams,
        first: &StreamRequest,
    ) -> Result<LiveSession, A2AError> {
        let (uplink, requests) = mpsc::channel(LIVE_UPLINK_BUFFER);
        // Queued before the call, which the server opens on reading it.
        let closed = |_| A2AError::internal("the live uplink closed before the call opened");
        uplink.send(first.clone()).await.map_err(closed)?;
        let requests = ReceiverStream::new(requests).map(|r| pbconv::to_proto_stream_request(&r));
        let mut client = self.client();
        let response = client
            .send_live_message(make_request(params, requests))
            .await
            .map_err(|s| status_to_a2a_error(&s))?;
        Ok(LiveSession::new(
            uplink,
            decode_stream(response.into_inner()),
        ))
    }

    async fn get_task(
        &self,
        params: &ServiceParams,
        req: &GetTaskRequest,
    ) -> Result<Task, A2AError> {
        let proto_req = pbconv::to_proto_get_task_request(req);
        let grpc_req = make_request(params, proto_req);
        let mut client = self.client();
        let response = client
            .get_task(grpc_req)
            .await
            .map_err(|s| status_to_a2a_error(&s))?;
        pbconv::from_proto_task(response.get_ref()).map_err(pbconv::invalid_response)
    }

    async fn list_tasks(
        &self,
        params: &ServiceParams,
        req: &ListTasksRequest,
    ) -> Result<ListTasksResponse, A2AError> {
        let proto_req = pbconv::to_proto_list_tasks_request(req);
        let grpc_req = make_request(params, proto_req);
        let mut client = self.client();
        let response = client
            .list_tasks(grpc_req)
            .await
            .map_err(|s| status_to_a2a_error(&s))?;
        pbconv::from_proto_list_tasks_response(response.get_ref()).map_err(pbconv::invalid_response)
    }

    async fn cancel_task(
        &self,
        params: &ServiceParams,
        req: &CancelTaskRequest,
    ) -> Result<Task, A2AError> {
        let proto_req = pbconv::to_proto_cancel_task_request(req);
        let grpc_req = make_request(params, proto_req);
        let mut client = self.client();
        let response = client
            .cancel_task(grpc_req)
            .await
            .map_err(|s| status_to_a2a_error(&s))?;
        pbconv::from_proto_task(response.get_ref()).map_err(pbconv::invalid_response)
    }

    async fn subscribe_to_task(
        &self,
        params: &ServiceParams,
        req: &SubscribeToTaskRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        let proto_req = pbconv::to_proto_subscribe_to_task_request(req);
        let grpc_req = make_request(params, proto_req);
        let mut client = self.client();
        let response = client
            .subscribe_to_task(grpc_req)
            .await
            .map_err(|s| status_to_a2a_error(&s))?;
        Ok(decode_stream(response.into_inner()))
    }

    async fn create_push_config(
        &self,
        params: &ServiceParams,
        req: &TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        let proto_req = pbconv::to_proto_create_task_push_notification_config_request(req);
        let grpc_req = make_request(params, proto_req);
        let mut client = self.client();
        let response = client
            .create_task_push_notification_config(grpc_req)
            .await
            .map_err(|s| status_to_a2a_error(&s))?;
        Ok(pbconv::from_proto_task_push_notification_config(
            response.get_ref(),
        ))
    }

    async fn get_push_config(
        &self,
        params: &ServiceParams,
        req: &GetTaskPushNotificationConfigRequest,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        let proto_req = pbconv::to_proto_get_task_push_notification_config_request(req);
        let grpc_req = make_request(params, proto_req);
        let mut client = self.client();
        let response = client
            .get_task_push_notification_config(grpc_req)
            .await
            .map_err(|s| status_to_a2a_error(&s))?;
        Ok(pbconv::from_proto_task_push_notification_config(
            response.get_ref(),
        ))
    }

    async fn list_push_configs(
        &self,
        params: &ServiceParams,
        req: &ListTaskPushNotificationConfigsRequest,
    ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError> {
        let proto_req = pbconv::to_proto_list_task_push_notification_configs_request(req);
        let grpc_req = make_request(params, proto_req);
        let mut client = self.client();
        let response = client
            .list_task_push_notification_configs(grpc_req)
            .await
            .map_err(|s| status_to_a2a_error(&s))?;
        Ok(pbconv::from_proto_list_task_push_notification_configs_response(response.get_ref()))
    }

    async fn delete_push_config(
        &self,
        params: &ServiceParams,
        req: &DeleteTaskPushNotificationConfigRequest,
    ) -> Result<(), A2AError> {
        let proto_req = pbconv::to_proto_delete_task_push_notification_config_request(req);
        let grpc_req = make_request(params, proto_req);
        let mut client = self.client();
        client
            .delete_task_push_notification_config(grpc_req)
            .await
            .map_err(|s| status_to_a2a_error(&s))?;
        Ok(())
    }

    async fn get_extended_agent_card(
        &self,
        params: &ServiceParams,
        req: &GetExtendedAgentCardRequest,
    ) -> Result<AgentCard, A2AError> {
        let proto_req = pbconv::to_proto_get_extended_agent_card_request(req);
        let grpc_req = make_request(params, proto_req);
        let mut client = self.client();
        let response = client
            .get_extended_agent_card(grpc_req)
            .await
            .map_err(|s| status_to_a2a_error(&s))?;
        Ok(pbconv::from_proto_agent_card(response.get_ref()))
    }

    async fn destroy(&self) -> Result<(), A2AError> {
        Ok(())
    }
}

/// Factory for creating gRPC transports.
///
/// Supports optional TLS via rustls when the `rustls` feature is enabled.
/// Use [`GrpcTransportFactory::new()`] for plain connections, or
/// [`GrpcTransportFactory::with_rustls_config()`] to enable TLS.
pub struct GrpcTransportFactory {
    #[cfg(feature = "rustls-tls")]
    tls_config: Option<std::sync::Arc<rustls::ClientConfig>>,
    keep_alive: KeepAlive,
}

impl GrpcTransportFactory {
    pub fn new() -> Self {
        GrpcTransportFactory {
            #[cfg(feature = "rustls-tls")]
            tls_config: None,
            keep_alive: KeepAlive::default(),
        }
    }

    /// Watch each connection as `keep_alive` says.
    pub fn with_keep_alive(mut self, keep_alive: KeepAlive) -> Self {
        self.keep_alive = keep_alive;
        self
    }

    #[cfg(feature = "rustls-tls")]
    pub fn with_rustls_config(config: std::sync::Arc<rustls::ClientConfig>) -> Self {
        GrpcTransportFactory {
            tls_config: Some(config),
            keep_alive: KeepAlive::default(),
        }
    }
}

impl Default for GrpcTransportFactory {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "rustls-tls")]
fn server_name_from_url(url: &str) -> Result<rustls::pki_types::ServerName<'static>, A2AError> {
    let uri: http::Uri = url
        .parse()
        .map_err(|e| A2AError::internal(format!("invalid URL: {e}")))?;
    let host = uri
        .host()
        .ok_or_else(|| A2AError::internal("URL has no host"))?
        .to_string();
    rustls::pki_types::ServerName::try_from(host)
        .map_err(|e| A2AError::internal(format!("invalid server name: {e}")))
}

#[cfg(feature = "rustls-tls")]
impl GrpcTransportFactory {
    async fn connect_tls(
        url: &str,
        tls_config: &std::sync::Arc<rustls::ClientConfig>,
        keep_alive: &KeepAlive,
    ) -> Result<GrpcTransport, A2AError> {
        let url = normalize_grpc_endpoint(url);
        let server_name = server_name_from_url(&url)?;
        let ep = endpoint_for(&url, keep_alive)?;
        let transport = tonic_tls::TcpTransport::from_endpoint(&ep);
        let connector =
            tonic_tls::rustls::TlsConnector::new(transport, tls_config.clone(), server_name);
        let channel = ep
            .connect_with_connector(connector)
            .await
            .map_err(|e| A2AError::internal(format!("gRPC TLS connect: {e}")))?;
        Ok(GrpcTransport::from_channel(channel))
    }
}

#[async_trait]
impl TransportFactory for GrpcTransportFactory {
    fn protocol(&self) -> &str {
        a2a::TRANSPORT_PROTOCOL_GRPC
    }

    async fn create(
        &self,
        _card: &AgentCard,
        iface: &AgentInterface,
    ) -> Result<Box<dyn Transport>, A2AError> {
        #[cfg(feature = "rustls-tls")]
        if let Some(tls_config) = &self.tls_config {
            let keep_alive = &self.keep_alive;
            return Ok(Box::new(
                Self::connect_tls(&iface.url, tls_config, keep_alive).await?,
            ));
        }

        let transport = GrpcTransport::connect_with(&iface.url, self.keep_alive).await?;
        Ok(Box::new(transport))
    }
}

/// Decodes a server stream. A payload kind this client does not know arrives
/// with no payload set, and is skipped (spec §3.2.3).
fn decode_stream(
    stream: impl futures::Stream<Item = Result<a2a_pb::proto::StreamResponse, tonic::Status>>
    + Send
    + 'static,
) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
    Box::pin(stream.filter_map(|item| {
        std::future::ready(match item {
            Ok(response) => pbconv::from_proto_stream_response(&response)
                .map_err(pbconv::invalid_response)
                .transpose(),
            Err(status) => Some(Err(status_to_a2a_error(&status))),
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `StreamResponse` whose payload is a kind this client does not know:
    /// field 99, length-delimited, as a later version could add it.
    fn unknown_kind_on_the_wire() -> a2a_pb::proto::StreamResponse {
        let bytes = [0x9a, 0x06, 0x02, 0x08, 0x01];
        let decoded =
            <a2a_pb::proto::StreamResponse as prost::Message>::decode(&bytes[..]).unwrap();
        assert!(decoded.payload.is_none());
        decoded
    }

    fn proto_event(state: TaskState) -> a2a_pb::proto::StreamResponse {
        pbconv::to_proto_stream_response(&StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
            "t1",
            "c1",
            TaskStatus::new(state),
        )))
    }

    /// Spec §3.2.3: an unknown payload kind is skipped, and the events around
    /// it still arrive in order.
    #[tokio::test]
    async fn test_stream_skips_an_unknown_payload_between_known_events() {
        let items: Vec<_> = decode_stream(futures::stream::iter(vec![
            Ok(proto_event(TaskState::Working)),
            Ok(unknown_kind_on_the_wire()),
            Ok(proto_event(TaskState::Completed)),
        ]))
        .collect()
        .await;
        let states: Vec<_> = items
            .iter()
            .map(|item| match item {
                Ok(StreamResponse::StatusUpdate(event)) => event.status.state.clone(),
                other => panic!("unexpected item {other:?}"),
            })
            .collect();
        assert_eq!(states, [TaskState::Working, TaskState::Completed]);
    }

    /// Errors on the stream are still reported.
    #[tokio::test]
    async fn test_stream_reports_an_error_item() {
        let items: Vec<_> = decode_stream(futures::stream::iter(vec![
            Ok(unknown_kind_on_the_wire()),
            Err(tonic::Status::internal("boom")),
        ]))
        .collect()
        .await;
        assert!(
            matches!(items.as_slice(), [Err(error)] if error.message.contains("boom")),
            "{items:?}"
        );
    }

    /// The default probes TCP like the JSON-RPC and REST clients do, with no
    /// PING for a server that does not allow one.
    #[test]
    fn test_the_default_keep_alive_probes_tcp_and_sends_no_ping() {
        let keep_alive = KeepAlive::default();
        assert_eq!(keep_alive.ping_interval, None);
        let endpoint = endpoint_for("127.0.0.1:50051", &keep_alive).unwrap();
        let fifteen = Some(Duration::from_secs(15));
        assert_eq!(endpoint.get_tcp_keepalive(), fifteen);
        assert_eq!(endpoint.get_tcp_keepalive_interval(), fifteen);
        assert_eq!(endpoint.get_tcp_keepalive_retries(), Some(3));
    }

    #[test]
    fn test_tcp_probes_can_be_turned_off() {
        let keep_alive = KeepAlive::default().with_tcp(None);
        let endpoint = endpoint_for("127.0.0.1:50051", &keep_alive).unwrap();
        assert_eq!(endpoint.get_tcp_keepalive(), None);
        assert_eq!(endpoint.get_tcp_keepalive_retries(), None);
    }

    #[test]
    fn test_normalize_grpc_endpoint_adds_http_scheme() {
        assert_eq!(
            normalize_grpc_endpoint("127.0.0.1:50051"),
            "http://127.0.0.1:50051"
        );
    }

    #[test]
    fn test_normalize_grpc_endpoint_preserves_existing_scheme() {
        assert_eq!(
            normalize_grpc_endpoint("http://127.0.0.1:50051"),
            "http://127.0.0.1:50051"
        );
        assert_eq!(
            normalize_grpc_endpoint("https://example.com:443"),
            "https://example.com:443"
        );
    }

    #[test]
    fn test_service_params_to_metadata_empty() {
        let params = ServiceParams::new();
        let metadata = service_params_to_metadata(&params);
        assert_eq!(metadata.len(), 0);
    }

    #[test]
    fn test_service_params_to_metadata_ascii() {
        let mut params = ServiceParams::new();
        params.insert("x-custom".to_string(), vec!["value1".to_string()]);
        params.insert(
            "x-multi".to_string(),
            vec!["a".to_string(), "b".to_string()],
        );
        params.insert("x-empty".to_string(), Vec::new());
        let metadata = service_params_to_metadata(&params);
        assert!(metadata.get("x-custom").is_some());
        let multi: Vec<_> = metadata.get_all("x-multi").iter().collect();
        assert_eq!(multi, ["a", "b"], "every value, as its own entry");
        assert!(metadata.get("x-empty").is_none(), "no value, no entry");
    }

    #[test]
    fn test_make_request() {
        let mut params = ServiceParams::new();
        params.insert("x-version".to_string(), vec!["1.0".to_string()]);
        let req = make_request(&params, "test-body".to_string());
        assert!(req.metadata().get("x-version").is_some());
        assert_eq!(req.get_ref(), "test-body");
    }

    #[test]
    fn test_grpc_transport_factory_protocol() {
        let f = GrpcTransportFactory::new();
        assert_eq!(f.protocol(), "GRPC");
    }

    #[tokio::test]
    async fn test_grpc_transport_connect_failure() {
        // Connecting to invalid endpoint should fail
        let result = GrpcTransport::connect("http://[::1]:1").await;
        // connect may succeed (deferred connection) or fail
        // Either way we're testing the code path
        let _ = result;
    }

    #[test]
    fn test_grpc_transport_from_channel() {
        // We can't easily create a real Channel without a server,
        // but we can test the factory protocol
        let f = GrpcTransportFactory::new();
        assert_eq!(f.protocol(), a2a::TRANSPORT_PROTOCOL_GRPC);
    }

    #[test]
    fn test_grpc_transport_factory_default() {
        let f = GrpcTransportFactory::default();
        assert_eq!(f.protocol(), a2a::TRANSPORT_PROTOCOL_GRPC);
    }

    #[cfg(feature = "rustls-tls")]
    mod tls_tests {
        use super::*;
        use rustls::pki_types::pem::PemObject;
        use std::sync::Arc;

        fn self_signed_ca_pem() -> Vec<u8> {
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, "Test CA");
            let key = rcgen::KeyPair::generate().unwrap();
            let cert = params.self_signed(&key).unwrap();
            cert.pem().into_bytes()
        }

        fn build_test_tls_config(ca_pem: &[u8]) -> Arc<rustls::ClientConfig> {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
            let ca_cert = rustls::pki_types::CertificateDer::from_pem_slice(ca_pem)
                .expect("ca.pem should hold a valid cert");
            let mut root_store = rustls::RootCertStore::empty();
            root_store.add(ca_cert).unwrap();
            let mut config = rustls::ClientConfig::builder()
                .with_root_certificates(root_store)
                .with_no_client_auth();
            config.alpn_protocols = vec![tonic_tls::ALPN_H2.to_vec()];
            Arc::new(config)
        }

        #[test]
        fn test_with_rustls_config_protocol() {
            let ca_pem = self_signed_ca_pem();
            let config = build_test_tls_config(&ca_pem);
            let f = GrpcTransportFactory::with_rustls_config(config);
            assert_eq!(f.protocol(), a2a::TRANSPORT_PROTOCOL_GRPC);
            assert!(f.tls_config.is_some());
        }

        #[test]
        fn test_new_has_no_tls_config() {
            let f = GrpcTransportFactory::new();
            assert!(f.tls_config.is_none());
        }

        #[test]
        fn test_server_name_from_url_https() {
            let name = server_name_from_url("https://example.com:443").unwrap();
            assert_eq!(
                name,
                rustls::pki_types::ServerName::try_from("example.com").unwrap()
            );
        }

        #[test]
        fn test_server_name_from_url_localhost() {
            let name = server_name_from_url("https://localhost:50052").unwrap();
            assert_eq!(
                name,
                rustls::pki_types::ServerName::try_from("localhost").unwrap()
            );
        }

        #[test]
        fn test_server_name_from_url_ip() {
            let name = server_name_from_url("https://127.0.0.1:50052").unwrap();
            assert_eq!(
                name,
                rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap()
            );
        }

        #[test]
        fn test_server_name_from_url_invalid() {
            let result = server_name_from_url("not a url");
            assert!(result.is_err());
        }

        #[tokio::test]
        async fn test_tls_factory_create_fails_on_unreachable() {
            let ca_pem = self_signed_ca_pem();
            let config = build_test_tls_config(&ca_pem);
            let f = GrpcTransportFactory::with_rustls_config(config);
            let card = AgentCard::new("test", "test", "1.0")
                .with_default_input_modes(vec!["text".into()])
                .with_default_output_modes(vec!["text".into()]);
            let iface = AgentInterface::new("https://127.0.0.1:1", TRANSPORT_PROTOCOL_GRPC);
            let result = f.create(&card, &iface).await;
            assert!(result.is_err());
        }
    }
}
