// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use a2a::*;
use a2a_pb::protojson_conv::{self, ProtoJsonPayload};
use async_trait::async_trait;
use futures::stream::BoxStream;
#[cfg(feature = "unstable-1-1")]
use futures::stream::{self, StreamExt};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, PercentEncode, utf8_percent_encode};
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;

#[cfg(feature = "unstable-1-1")]
use crate::live::LiveSession;
#[cfg(feature = "unstable-1-1")]
use crate::live_calls::{self, Calls};
use crate::push_config_compat::{
    deserialize_list_task_push_notification_configs_response,
    deserialize_task_push_notification_config,
};
use crate::transport::{ServiceParams, Transport, TransportFactory};
use crate::wire;

const REST_SEND_MESSAGE_PATH: &str = "/message:send";
const REST_STREAM_MESSAGE_PATH: &str = "/message:stream";
#[cfg(feature = "unstable-1-1")]
const REST_LIVE_MESSAGE_PATH: &str = "/message:live";
const REST_EXTENDED_AGENT_CARD_PATH: &str = "/extendedAgentCard";

/// Everything but the RFC 3986 unreserved characters is percent-encoded, so an
/// id always stays one path segment (`/`, `?`, `#` and `%` in it change nothing).
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn segment(id: &str) -> PercentEncode<'_> {
    utf8_percent_encode(id, PATH_SEGMENT)
}

/// The proto's `/{tenant}/…` binding of `path` when the request names a
/// tenant (§8.3.2): on HTTP+JSON the tenant travels in the path.
fn tenant_path(tenant: Option<&str>, path: &str) -> String {
    match tenant {
        Some(tenant) if !tenant.is_empty() => format!("/{}{path}", segment(tenant)),
        _ => path.to_owned(),
    }
}

#[derive(Debug, Deserialize)]
struct RestErrorEnvelope {
    error: RestErrorStatus,
}

impl RestErrorEnvelope {
    fn into_error(self) -> A2AError {
        a2a::a2a_error_from_details(
            error_code::INTERNAL_ERROR,
            self.error.message,
            self.error.details,
        )
    }
}

#[derive(Debug, Deserialize)]
struct RestErrorStatus {
    /// ProtoJSON omits an empty message.
    #[serde(default)]
    message: String,

    #[serde(default)]
    details: Vec<TypedDetail>,
}

/// REST (HTTP+JSON) transport implementation.
///
/// Maps A2A operations to RESTful HTTP endpoints.
pub struct RestTransport {
    client: Client,
    base_url: String,
}

impl RestTransport {
    /// Build a `RestTransport` from a pre-constructed `reqwest::Client`.
    pub fn new(client: Client, base_url: String) -> Self {
        let base_url = base_url.trim_end_matches('/').to_string();
        RestTransport { client, base_url }
    }

    fn build_request(
        &self,
        method: reqwest::Method,
        path: &str,
        params: &ServiceParams,
    ) -> reqwest::RequestBuilder {
        let url = format!("{}{}", self.base_url, path);
        let mut builder = self.client.request(method, &url);
        for (key, values) in params {
            for v in values {
                builder = builder.header(key, v);
            }
        }
        builder
    }

    fn build_request_with_query(
        &self,
        method: reqwest::Method,
        path: &str,
        params: &ServiceParams,
        query: &[(String, String)],
    ) -> reqwest::RequestBuilder {
        let builder = self.build_request(method, path, params);
        if query.is_empty() {
            builder
        } else {
            builder.query(query)
        }
    }

    async fn send(&self, builder: reqwest::RequestBuilder) -> Result<reqwest::Response, A2AError> {
        // Every REST request goes through here, so wire logging for this
        // binding needs exactly one call site.
        wire::send(&self.client, builder).await
    }

    async fn into_rest_error(resp: reqwest::Response) -> A2AError {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        // A failing response is the one a person reaches for --debug to see,
        // so log it on the way to being turned into an error.
        wire::log_response(status, &body);
        parse_rest_error(status, &body)
    }

    async fn post_value<Req>(
        &self,
        path: &str,
        params: &ServiceParams,
        body: &Req,
    ) -> Result<Value, A2AError>
    where
        Req: ProtoJsonPayload,
    {
        let payload = protojson_conv::to_value(body).map_err(|e| {
            A2AError::internal(format!("failed to serialize request as ProtoJSON: {e}"))
        })?;
        let resp = self
            .send(
                self.build_request(reqwest::Method::POST, path, params)
                    .json(&payload),
            )
            .await?;

        if !resp.status().is_success() {
            return Err(Self::into_rest_error(resp).await);
        }
        let body = wire::response_text(resp)
            .await
            .map_err(|e| A2AError::internal(format!("failed to parse response: {e}")))?;
        let payload = serde_json::from_str::<Value>(&body)
            .map_err(|e| A2AError::internal(format!("failed to parse response: {e}")))?;

        Ok(payload)
    }

    async fn post_json<Req, Resp>(
        &self,
        path: &str,
        params: &ServiceParams,
        body: &Req,
    ) -> Result<Resp, A2AError>
    where
        Req: ProtoJsonPayload,
        Resp: ProtoJsonPayload,
    {
        let payload = self.post_value(path, params, body).await?;

        protojson_conv::from_value(payload).map_err(|e| {
            A2AError::internal(format!("failed to deserialize response as ProtoJSON: {e}"))
        })
    }

    async fn get_value(
        &self,
        path: &str,
        params: &ServiceParams,
        query: &[(String, String)],
    ) -> Result<Value, A2AError> {
        let resp = self
            .send(self.build_request_with_query(reqwest::Method::GET, path, params, query))
            .await?;

        if !resp.status().is_success() {
            return Err(Self::into_rest_error(resp).await);
        }
        let body = wire::response_text(resp)
            .await
            .map_err(|e| A2AError::internal(format!("failed to parse response: {e}")))?;
        let payload = serde_json::from_str::<Value>(&body)
            .map_err(|e| A2AError::internal(format!("failed to parse response: {e}")))?;

        Ok(payload)
    }

    async fn get_json<Resp>(
        &self,
        path: &str,
        params: &ServiceParams,
        query: &[(String, String)],
    ) -> Result<Resp, A2AError>
    where
        Resp: ProtoJsonPayload,
    {
        let payload = self.get_value(path, params, query).await?;

        protojson_conv::from_value(payload).map_err(|e| {
            A2AError::internal(format!("failed to deserialize response as ProtoJSON: {e}"))
        })
    }

    /// A POST that asks for an event stream, as far as its status says it
    /// succeeded.
    async fn post_events<Req>(
        &self,
        path: &str,
        params: &ServiceParams,
        body: &Req,
    ) -> Result<reqwest::Response, A2AError>
    where
        Req: ProtoJsonPayload,
    {
        let payload = protojson_conv::to_value(body).map_err(|e| {
            A2AError::internal(format!("failed to serialize request as ProtoJSON: {e}"))
        })?;
        let resp = self
            .send(
                self.build_request(reqwest::Method::POST, path, params)
                    .header("Accept", "text/event-stream")
                    .json(&payload),
            )
            .await?;

        if !resp.status().is_success() {
            return Err(Self::into_rest_error(resp).await);
        }
        Ok(resp)
    }

    async fn post_streaming<Req>(
        &self,
        path: &str,
        params: &ServiceParams,
        body: &Req,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError>
    where
        Req: ProtoJsonPayload,
    {
        let resp = self.post_events(path, params, body).await?;
        let stream = resp.bytes_stream();
        Ok(crate::jsonrpc::parse_sse_stream_rest(stream))
    }

    /// [`post_streaming`](Self::post_streaming) for a call a server may answer
    /// with a single `StreamResponse` in the place of a stream, such as the
    /// `StreamError` that rejects it: that is the one event of the stream. A
    /// success with no content type is still a stream, which reading would
    /// hang on if it has not sent anything yet.
    #[cfg(feature = "unstable-1-1")]
    async fn post_downlink<Req>(
        &self,
        path: &str,
        params: &ServiceParams,
        body: &Req,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError>
    where
        Req: ProtoJsonPayload,
    {
        let resp = self.post_events(path, params, body).await?;
        let content_type = resp.headers().get(reqwest::header::CONTENT_TYPE);
        let is_stream = content_type.is_none_or(|v| v.as_bytes().starts_with(b"text/event-stream"));
        if is_stream {
            return Ok(crate::jsonrpc::parse_sse_stream_rest(resp.bytes_stream()));
        }
        let parse = |e: &dyn std::fmt::Display| {
            A2AError::internal(format!("failed to parse response: {e}"))
        };
        let body = wire::response_text(resp).await.map_err(|e| parse(&e))?;
        let value = serde_json::from_str::<Value>(&body).map_err(|e| parse(&e))?;
        let answer = crate::jsonrpc::decode_stream_value(value, "failed to parse response");
        Ok(stream::iter(answer).boxed())
    }

    async fn get_streaming(
        &self,
        path: &str,
        params: &ServiceParams,
        query: &[(String, String)],
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        let resp = self
            .send(
                self.build_request_with_query(reqwest::Method::GET, path, params, query)
                    .header("Accept", "text/event-stream"),
            )
            .await?;

        if !resp.status().is_success() {
            return Err(Self::into_rest_error(resp).await);
        }

        let stream = resp.bytes_stream();
        Ok(crate::jsonrpc::parse_sse_stream_rest(stream))
    }

    async fn delete(&self, path: &str, params: &ServiceParams) -> Result<(), A2AError> {
        let resp = self
            .send(self.build_request(reqwest::Method::DELETE, path, params))
            .await?;

        if !resp.status().is_success() {
            return Err(Self::into_rest_error(resp).await);
        }
        Ok(())
    }
}

fn parse_rest_error(status: reqwest::StatusCode, body: &str) -> A2AError {
    let Some(mut error) = rest_error(body) else {
        return A2AError::internal(format!("HTTP {status}: {body}"));
    };
    if error.message.is_empty() {
        error.message = format!("HTTP {status}");
    }
    error
}

/// The `{"error": google.rpc.Status}` body of an HTTP+JSON error.
fn rest_error(body: &str) -> Option<A2AError> {
    serde_json::from_str::<RestErrorEnvelope>(body)
        .ok()
        .map(RestErrorEnvelope::into_error)
}

/// The error a stream sends in-band as an event (§11.6). A 1.1 `StreamError`
/// is also an `error` event, but its `code` is a string where
/// `google.rpc.Status` has a number, and it does not end the stream.
pub(crate) fn rest_stream_error(event: &Value) -> Option<A2AError> {
    if event
        .get("error")?
        .get("code")
        .is_some_and(Value::is_string)
    {
        return None;
    }
    RestErrorEnvelope::deserialize(event)
        .ok()
        .map(RestErrorEnvelope::into_error)
}

fn should_retry_subscribe_with_legacy_path(err: &A2AError) -> bool {
    if matches!(err.code, error_code::METHOD_NOT_FOUND) {
        return true;
    }

    if err.code != error_code::INTERNAL_ERROR {
        return false;
    }

    let msg = err.message.to_ascii_lowercase();
    msg.contains("http 404")
        || msg.contains("http 405")
        || msg.contains("not found")
        || msg.contains("method not allowed")
}

#[cfg(feature = "unstable-1-1")]
#[async_trait]
impl Calls for RestTransport {
    async fn downlink(
        &self,
        params: &ServiceParams,
        first: &StreamRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        let path = tenant_path(first.tenant.as_deref(), REST_LIVE_MESSAGE_PATH);
        self.post_downlink(&path, params, first).await
    }

    async fn uplink(
        &self,
        params: &ServiceParams,
        request: &StreamRequest,
    ) -> Result<StreamResponse, A2AError> {
        let path = tenant_path(request.tenant.as_deref(), REST_LIVE_MESSAGE_PATH);
        self.post_json(&path, params, request).await
    }
}

#[async_trait]
impl Transport for RestTransport {
    async fn send_message(
        &self,
        params: &ServiceParams,
        req: &SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError> {
        let path = tenant_path(req.tenant.as_deref(), REST_SEND_MESSAGE_PATH);
        self.post_json(&path, params, req).await
    }

    async fn send_streaming_message(
        &self,
        params: &ServiceParams,
        req: &SendMessageRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        let path = tenant_path(req.tenant.as_deref(), REST_STREAM_MESSAGE_PATH);
        self.post_streaming(&path, params, req).await
    }

    #[cfg(feature = "unstable-1-1")]
    async fn send_live_message(
        &self,
        params: &ServiceParams,
        first: &StreamRequest,
    ) -> Result<LiveSession, A2AError> {
        let calls = RestTransport::new(self.client.clone(), self.base_url.clone());
        live_calls::open(calls, params, first).await
    }

    async fn get_task(
        &self,
        params: &ServiceParams,
        req: &GetTaskRequest,
    ) -> Result<Task, A2AError> {
        let path = tenant_path(
            req.tenant.as_deref(),
            &format!("/tasks/{}", segment(&req.id)),
        );
        let mut query_parts = Vec::new();
        if let Some(hl) = req.history_length {
            query_parts.push(("historyLength".to_string(), hl.to_string()));
        }
        if let Some(generation) = req.current_generation {
            query_parts.push(("currentGeneration".to_string(), generation.to_string()));
        }
        if let Some(view) = req.view {
            query_parts.push(("view".to_string(), view.as_str().to_string()));
        }
        self.get_json(&path, params, &query_parts).await
    }

    async fn list_tasks(
        &self,
        params: &ServiceParams,
        req: &ListTasksRequest,
    ) -> Result<ListTasksResponse, A2AError> {
        let mut query_parts = Vec::new();
        if let Some(ref cid) = req.context_id {
            query_parts.push(("contextId".to_string(), cid.clone()));
        }
        if let Some(ref status) = req.status {
            let s = serde_json::to_value(status)
                .ok()
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default();
            query_parts.push(("status".to_string(), s));
        }
        if let Some(ps) = req.page_size {
            query_parts.push(("pageSize".to_string(), ps.to_string()));
        }
        if let Some(ref pt) = req.page_token {
            query_parts.push(("pageToken".to_string(), pt.clone()));
        }
        if let Some(hl) = req.history_length {
            query_parts.push(("historyLength".to_string(), hl.to_string()));
        }
        if let Some(ref ts) = req.status_timestamp_after {
            query_parts.push((
                "statusTimestampAfter".to_string(),
                a2a::format_timestamp(ts),
            ));
        }
        if let Some(ia) = req.include_artifacts {
            query_parts.push(("includeArtifacts".to_string(), ia.to_string()));
        }
        if let Some(view) = req.view {
            query_parts.push(("view".to_string(), view.as_str().to_string()));
        }
        let path = tenant_path(req.tenant.as_deref(), "/tasks");
        self.get_json(&path, params, &query_parts).await
    }

    async fn cancel_task(
        &self,
        params: &ServiceParams,
        req: &CancelTaskRequest,
    ) -> Result<Task, A2AError> {
        let path = format!("/tasks/{}:cancel", segment(&req.id));
        self.post_json(&tenant_path(req.tenant.as_deref(), &path), params, req)
            .await
    }

    async fn subscribe_to_task(
        &self,
        params: &ServiceParams,
        req: &SubscribeToTaskRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        let tenant = req.tenant.as_deref();
        let canonical_path = tenant_path(tenant, &format!("/tasks/{}:subscribe", segment(&req.id)));
        let query: Vec<_> = req
            .last_seen_generation
            .map(|generation| ("lastSeenGeneration".to_string(), generation.to_string()))
            .into_iter()
            .collect();
        match self.get_streaming(&canonical_path, params, &query).await {
            Ok(stream) => Ok(stream),
            Err(err) if should_retry_subscribe_with_legacy_path(&err) => {
                let legacy_path = format!("/tasks/{}/subscribe", segment(&req.id));
                self.get_streaming(&tenant_path(tenant, &legacy_path), params, &query)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    async fn create_push_config(
        &self,
        params: &ServiceParams,
        req: &TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        let payload = self
            .post_value(
                &tenant_path(
                    req.tenant.as_deref(),
                    &format!("/tasks/{}/pushNotificationConfigs", segment(&req.task_id)),
                ),
                params,
                req,
            )
            .await?;
        deserialize_task_push_notification_config(payload)
    }

    async fn get_push_config(
        &self,
        params: &ServiceParams,
        req: &GetTaskPushNotificationConfigRequest,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        let payload = self
            .get_value(
                &tenant_path(
                    req.tenant.as_deref(),
                    &format!(
                        "/tasks/{}/pushNotificationConfigs/{}",
                        segment(&req.task_id),
                        segment(&req.id)
                    ),
                ),
                params,
                &[],
            )
            .await?;
        deserialize_task_push_notification_config(payload)
    }

    async fn list_push_configs(
        &self,
        params: &ServiceParams,
        req: &ListTaskPushNotificationConfigsRequest,
    ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError> {
        let mut query_parts = Vec::new();
        if let Some(page_size) = req.page_size {
            query_parts.push(("pageSize".to_string(), page_size.to_string()));
        }
        if let Some(ref page_token) = req.page_token {
            query_parts.push(("pageToken".to_string(), page_token.clone()));
        }

        let payload = self
            .get_value(
                &tenant_path(
                    req.tenant.as_deref(),
                    &format!("/tasks/{}/pushNotificationConfigs", segment(&req.task_id)),
                ),
                params,
                &query_parts,
            )
            .await?;
        deserialize_list_task_push_notification_configs_response(payload)
    }

    async fn delete_push_config(
        &self,
        params: &ServiceParams,
        req: &DeleteTaskPushNotificationConfigRequest,
    ) -> Result<(), A2AError> {
        self.delete(
            &tenant_path(
                req.tenant.as_deref(),
                &format!(
                    "/tasks/{}/pushNotificationConfigs/{}",
                    segment(&req.task_id),
                    segment(&req.id)
                ),
            ),
            params,
        )
        .await
    }

    async fn get_extended_agent_card(
        &self,
        params: &ServiceParams,
        req: &GetExtendedAgentCardRequest,
    ) -> Result<AgentCard, A2AError> {
        let path = tenant_path(req.tenant.as_deref(), REST_EXTENDED_AGENT_CARD_PATH);
        self.get_json(&path, params, &[]).await
    }

    async fn destroy(&self) -> Result<(), A2AError> {
        Ok(())
    }
}

/// Factory for creating [`RestTransport`] instances.
pub struct RestTransportFactory {
    client: Client,
}

impl RestTransportFactory {
    pub fn new(client: Option<Client>) -> Self {
        RestTransportFactory {
            client: client
                .unwrap_or_else(|| crate::default_reqwest_client(None).expect("default client")),
        }
    }

    #[cfg(any(
        feature = "rustls-tls",
        feature = "rustls-no-provider",
        feature = "native-tls"
    ))]
    pub fn with_root_certificates_pem(pem: &[u8]) -> Result<Self, A2AError> {
        Ok(Self {
            client: crate::default_reqwest_client(Some(pem))?,
        })
    }
}

#[async_trait]
impl TransportFactory for RestTransportFactory {
    fn protocol(&self) -> &str {
        TRANSPORT_PROTOCOL_HTTP_JSON
    }

    async fn create(
        &self,
        _card: &AgentCard,
        iface: &AgentInterface,
    ) -> Result<Box<dyn Transport>, A2AError> {
        Ok(Box::new(RestTransport::new(
            self.client.clone(),
            iface.url.clone(),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn read_http_request(socket: &mut TcpStream) -> String {
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 1024];

        loop {
            let read = socket.read(&mut chunk).await.unwrap();
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }

        String::from_utf8(buffer).unwrap()
    }

    async fn spawn_subscribe_fallback_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut first_socket, _) = listener.accept().await.unwrap();
            let first_request = read_http_request(&mut first_socket).await;
            assert!(
                first_request.starts_with("GET /tasks/task-1:subscribe HTTP/1.1"),
                "unexpected first request: {first_request}"
            );

            let first_body = json!({
                "error": {
                    "code": 404,
                    "status": "NOT_FOUND",
                    "message": "not found",
                    "details": []
                }
            })
            .to_string();
            let first_response = format!(
                "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                first_body.len(),
                first_body,
            );
            first_socket
                .write_all(first_response.as_bytes())
                .await
                .unwrap();

            let (mut second_socket, _) = listener.accept().await.unwrap();
            let second_request = read_http_request(&mut second_socket).await;
            assert!(
                second_request.starts_with("GET /tasks/task-1/subscribe HTTP/1.1"),
                "unexpected second request: {second_request}"
            );

            let status_update = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
                "task-1",
                "ctx-1",
                TaskStatus::new(TaskState::Working),
            ));
            let sse_payload =
                serde_json::to_string(&protojson_conv::to_value(&status_update).unwrap()).unwrap();
            let second_body = format!("data: {sse_payload}\n\n");
            let second_response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n{}",
                second_body.len(),
                second_body,
            );
            second_socket
                .write_all(second_response.as_bytes())
                .await
                .unwrap();
        });

        format!("http://{addr}")
    }

    /// Answers one request with a task and hands back its request line.
    async fn spawn_request_line_server() -> (String, tokio::sync::oneshot::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            let _ = tx.send(request.lines().next().unwrap_or_default().to_owned());
            let body =
                json!({"id": "t", "contextId": "c", "status": {"state": "TASK_STATE_WORKING"}})
                    .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body,
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        (format!("http://{addr}/a2a"), rx)
    }

    #[tokio::test]
    async fn test_task_ids_are_percent_encoded_into_one_path_segment() {
        let (url, line) = spawn_request_line_server().await;
        let transport = RestTransport::new(crate::default_reqwest_client(None).unwrap(), url);
        let _ = transport
            .get_task(&ServiceParams::new(), &GetTaskRequest::new("../admin?x=1"))
            .await;
        assert_eq!(
            line.await.unwrap(),
            "GET /a2a/tasks/..%2Fadmin%3Fx%3D1 HTTP/1.1"
        );

        let (url, line) = spawn_request_line_server().await;
        let transport = RestTransport::new(crate::default_reqwest_client(None).unwrap(), url);
        let _ = transport
            .cancel_task(&ServiceParams::new(), &CancelTaskRequest::new("t#1 %"))
            .await;
        assert_eq!(
            line.await.unwrap(),
            "POST /a2a/tasks/t%231%20%25:cancel HTTP/1.1"
        );
    }

    /// A request that names a tenant goes to the proto's `/{tenant}/…`
    /// binding, its tenant percent-encoded like an id.
    #[tokio::test]
    async fn test_requests_with_a_tenant_use_the_tenant_path() {
        let params = ServiceParams::new();
        let tenant = Some("acme eu".to_string());

        let (url, line) = spawn_request_line_server().await;
        let transport = RestTransport::new(crate::default_reqwest_client(None).unwrap(), url);
        let req = {
            let mut request = GetTaskRequest::new("t1");
            request.tenant = tenant.clone();
            request
        };
        let _ = transport.get_task(&params, &req).await;
        assert_eq!(line.await.unwrap(), "GET /a2a/acme%20eu/tasks/t1 HTTP/1.1");

        let (url, line) = spawn_request_line_server().await;
        let transport = RestTransport::new(crate::default_reqwest_client(None).unwrap(), url);
        let req = {
            let mut request = DeleteTaskPushNotificationConfigRequest::new("t1", "c1");
            request.tenant = tenant.clone();
            request
        };
        let _ = transport.delete_push_config(&params, &req).await;
        assert_eq!(
            line.await.unwrap(),
            "DELETE /a2a/acme%20eu/tasks/t1/pushNotificationConfigs/c1 HTTP/1.1"
        );

        let (url, line) = spawn_request_line_server().await;
        let transport = RestTransport::new(crate::default_reqwest_client(None).unwrap(), url);
        let req = {
            let mut request = GetExtendedAgentCardRequest::default();
            request.tenant = tenant;
            request
        };
        let _ = transport.get_extended_agent_card(&params, &req).await;
        assert_eq!(
            line.await.unwrap(),
            "GET /a2a/acme%20eu/extendedAgentCard HTTP/1.1"
        );

        let (url, line) = spawn_request_line_server().await;
        let transport = RestTransport::new(crate::default_reqwest_client(None).unwrap(), url);
        let req = GetTaskRequest::new("t1").with_tenant(String::new());
        let _ = transport.get_task(&params, &req).await;
        assert_eq!(line.await.unwrap(), "GET /a2a/tasks/t1 HTTP/1.1");
    }

    /// §5.6.1: a timestamp on the wire is UTC with the `Z` designator and
    /// MUST NOT carry another offset, as chrono's `to_rfc3339` (`+00:00`)
    /// did.
    #[tokio::test]
    async fn test_status_timestamp_after_is_sent_with_z() {
        let (url, line) = spawn_request_line_server().await;
        let transport = RestTransport::new(crate::default_reqwest_client(None).unwrap(), url);
        let _ = transport
            .list_tasks(
                &ServiceParams::new(),
                &ListTasksRequest::default()
                    .with_status_timestamp_after("2025-01-01T00:00:00.5Z".parse().unwrap()),
            )
            .await;
        assert_eq!(
            line.await.unwrap(),
            "GET /a2a/tasks?statusTimestampAfter=2025-01-01T00%3A00%3A00.500Z HTTP/1.1"
        );
    }

    /// The 1.1 fields of the GET requests travel in the query.
    #[tokio::test]
    async fn test_1_1_query_parameters() {
        let params = ServiceParams::new();
        let new_transport =
            |url| RestTransport::new(crate::default_reqwest_client(None).unwrap(), url);

        let (url, line) = spawn_request_line_server().await;
        let request = GetTaskRequest::new("t1")
            .with_current_generation(3)
            .with_view(TaskView::Summary);
        let _ = new_transport(url).get_task(&params, &request).await;
        assert_eq!(
            line.await.unwrap(),
            "GET /a2a/tasks/t1?currentGeneration=3&view=TASK_VIEW_SUMMARY HTTP/1.1"
        );

        let (url, line) = spawn_request_line_server().await;
        let request = ListTasksRequest::default().with_view(TaskView::Full);
        let _ = new_transport(url).list_tasks(&params, &request).await;
        assert_eq!(
            line.await.unwrap(),
            "GET /a2a/tasks?view=TASK_VIEW_FULL HTTP/1.1"
        );

        let (url, line) = spawn_request_line_server().await;
        let request = SubscribeToTaskRequest::new("t1").with_last_seen_generation(7);
        let _ = new_transport(url)
            .subscribe_to_task(&params, &request)
            .await;
        assert_eq!(
            line.await.unwrap(),
            "GET /a2a/tasks/t1:subscribe?lastSeenGeneration=7 HTTP/1.1"
        );
    }

    #[test]
    fn test_rest_transport_new_strips_trailing_slash() {
        let t = RestTransport::new(
            crate::default_reqwest_client(None).unwrap(),
            "http://localhost:8080/".into(),
        );
        assert_eq!(t.base_url, "http://localhost:8080");
    }

    #[test]
    fn test_rest_transport_new_no_trailing_slash() {
        let t = RestTransport::new(
            crate::default_reqwest_client(None).unwrap(),
            "http://localhost:8080".into(),
        );
        assert_eq!(t.base_url, "http://localhost:8080");
    }

    #[test]
    fn test_rest_transport_factory_protocol() {
        let f = RestTransportFactory::new(None);
        assert_eq!(f.protocol(), "HTTP+JSON");
    }

    #[tokio::test]
    async fn test_rest_transport_factory_create() {
        let f = RestTransportFactory::new(None);
        let card = AgentCard::new("Test", "Test", "1.0")
            .with_default_input_modes(vec!["text/plain".into()])
            .with_default_output_modes(vec!["text/plain".into()]);
        let iface = AgentInterface::new("http://localhost:8080/", "HTTP+JSON");
        let transport = f.create(&card, &iface).await.unwrap();
        transport.destroy().await.unwrap();
    }

    #[test]
    fn test_build_request_adds_params() {
        let t = RestTransport::new(
            crate::default_reqwest_client(None).unwrap(),
            "http://localhost:8080".into(),
        );
        let mut params = ServiceParams::new();
        params.insert("X-Custom".into(), vec!["val1".into(), "val2".into()]);
        let builder = t.build_request(reqwest::Method::GET, "/test", &params);
        let req = builder.build().unwrap();
        let vals: Vec<_> = req
            .headers()
            .get_all("X-Custom")
            .iter()
            .map(|v| v.to_str().unwrap().to_string())
            .collect();
        assert_eq!(vals, vec!["val1", "val2"]);
    }

    #[test]
    fn test_parse_rest_error_preserves_a2a_error_code() {
        let body = json!({
            "error": {
                "code": 404,
                "status": "NOT_FOUND",
                "message": "task not found: t1",
                "details": [
                    {
                        "@type": errordetails::ERROR_INFO_TYPE,
                        "reason": "TASK_NOT_FOUND",
                        "domain": errordetails::PROTOCOL_DOMAIN,
                        "metadata": {
                            "taskId": "t1"
                        }
                    },
                    {
                        "resource": "task"
                    }
                ]
            }
        })
        .to_string();

        let err = parse_rest_error(reqwest::StatusCode::NOT_FOUND, &body);

        assert_eq!(err.code, error_code::TASK_NOT_FOUND);
        assert_eq!(err.message, "task not found: t1");
        let details = err.details.expect("expected structured details");
        assert_eq!(details.len(), 2);
        assert_eq!(details[0].type_url, errordetails::ERROR_INFO_TYPE);
        assert_eq!(
            details[1].value.get("resource"),
            Some(&Value::String("task".into()))
        );
    }

    /// A Status without a message keeps its code, and names the HTTP status.
    #[test]
    fn test_parse_rest_error_without_a_message_keeps_its_code() {
        let body = json!({"error": {
            "code": 404,
            "details": [{
                "@type": errordetails::ERROR_INFO_TYPE,
                "reason": "TASK_NOT_FOUND",
                "domain": errordetails::PROTOCOL_DOMAIN
            }]
        }})
        .to_string();
        let err = parse_rest_error(reqwest::StatusCode::NOT_FOUND, &body);
        assert_eq!(err.code, error_code::TASK_NOT_FOUND);
        assert_eq!(err.message, "HTTP 404 Not Found");
    }

    #[test]
    fn test_parse_rest_error_accepts_go_reason_aliases() {
        let body = json!({
            "error": {
                "code": 400,
                "status": "INVALID_ARGUMENT",
                "message": "incompatible content types",
                "details": [
                    {
                        "@type": errordetails::ERROR_INFO_TYPE,
                        "reason": "UNSUPPORTED_CONTENT_TYPE",
                        "domain": errordetails::PROTOCOL_DOMAIN,
                        "metadata": {}
                    }
                ]
            }
        })
        .to_string();

        let err = parse_rest_error(reqwest::StatusCode::BAD_REQUEST, &body);
        assert_eq!(err.code, error_code::CONTENT_TYPE_NOT_SUPPORTED);
    }

    #[test]
    fn test_parse_rest_error_bad_request_fallback() {
        let body = json!({
            "error": {
                "code": 400,
                "status": "INVALID_ARGUMENT",
                "message": "invalid request parameters",
                "details": [
                    {
                        "@type": errordetails::BAD_REQUEST_TYPE,
                        "fieldViolations": [
                            {
                                "field": "message.parts",
                                "description": "At least one part is required"
                            }
                        ]
                    }
                ]
            }
        })
        .to_string();

        let err = parse_rest_error(reqwest::StatusCode::BAD_REQUEST, &body);
        assert_eq!(err.code, error_code::INVALID_PARAMS);
        assert!(
            err.message
                .contains("message.parts: At least one part is required")
        );
        let details = err.details.expect("expected details");
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].type_url, errordetails::BAD_REQUEST_TYPE);
        let violations = details[0].value.get("fieldViolations").unwrap();
        assert_eq!(violations[0]["field"], "message.parts");
    }

    #[test]
    fn test_parse_rest_error_bad_request_with_error_info_uses_reason() {
        let body = json!({
            "error": {
                "code": 400,
                "status": "INVALID_ARGUMENT",
                "message": "bad params",
                "details": [
                    {
                        "@type": errordetails::BAD_REQUEST_TYPE,
                        "fieldViolations": [
                            {"field": "task.id", "description": "required"}
                        ]
                    },
                    {
                        "@type": errordetails::ERROR_INFO_TYPE,
                        "reason": "INVALID_PARAMS",
                        "domain": errordetails::PROTOCOL_DOMAIN,
                        "metadata": {}
                    }
                ]
            }
        })
        .to_string();

        let err = parse_rest_error(reqwest::StatusCode::BAD_REQUEST, &body);
        assert_eq!(err.code, error_code::INVALID_PARAMS);
    }

    #[test]
    fn test_should_retry_subscribe_with_legacy_path() {
        assert!(should_retry_subscribe_with_legacy_path(&A2AError::new(
            error_code::METHOD_NOT_FOUND,
            "method missing".to_string()
        )));

        assert!(!should_retry_subscribe_with_legacy_path(&A2AError::new(
            error_code::UNSUPPORTED_OPERATION,
            "unsupported".to_string()
        )));

        assert!(should_retry_subscribe_with_legacy_path(&A2AError::new(
            error_code::INTERNAL_ERROR,
            "HTTP 404: not found".to_string()
        )));

        assert!(!should_retry_subscribe_with_legacy_path(&A2AError::new(
            error_code::TASK_NOT_FOUND,
            "task not found".to_string()
        )));
    }

    #[tokio::test]
    async fn test_subscribe_to_task_falls_back_to_legacy_rest_path() {
        let base_url = spawn_subscribe_fallback_server().await;
        let transport = RestTransport::new(crate::default_reqwest_client(None).unwrap(), base_url);

        let mut stream = Transport::subscribe_to_task(
            &transport,
            &ServiceParams::new(),
            &SubscribeToTaskRequest::new("task-1"),
        )
        .await
        .unwrap();

        let item = stream.next().await.unwrap().unwrap();
        assert!(matches!(item, StreamResponse::StatusUpdate(_)));
    }

    /// A server that answers a request with `body` of `content_type`.
    #[cfg(feature = "unstable-1-1")]
    async fn spawn_body_server(content_type: &'static str, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_http_request(&mut socket).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len(),
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        format!("http://{addr}")
    }

    /// What a server answers a call that opens a downlink with, in the place
    /// of a stream, is the `StreamResponse` it is: the `StreamError` that
    /// rejects the request reaches the caller as itself.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn a_live_call_answered_with_a_json_body_is_a_downlink_of_one_event() {
        let rejection = r#"{"error": {"code": "INVALID_ARGUMENT", "message": "no task"}}"#;
        let first = SendMessageRequest::from_artifact_updates(vec![]);
        let first = StreamRequest::new(StreamRequestPayload::Request(first));
        let downlink = |base_url: String| {
            let transport =
                RestTransport::new(crate::default_reqwest_client(None).unwrap(), base_url);
            let first = first.clone();
            async move { transport.downlink(&ServiceParams::new(), &first).await }
        };

        let mut events = downlink(spawn_body_server("application/json", rejection).await)
            .await
            .unwrap();
        let rejected = events.next().await.unwrap().unwrap();
        let expected = StreamError::new("INVALID_ARGUMENT").with_message("no task");
        assert_eq!(rejected, StreamResponse::Error(expected));
        assert!(events.next().await.is_none());

        let broken = downlink(spawn_body_server("application/json", "{").await).await;
        let error = broken.err().unwrap();
        assert_eq!(error.code, error_code::INTERNAL_ERROR);
        assert!(error.message.starts_with("failed to parse response"));

        // With no content type, or a stream, the body is events.
        let event = format!("data: {rejection}\n\n").leak();
        let mut events = downlink(spawn_body_server("text/event-stream", event).await)
            .await
            .unwrap();
        assert!(matches!(
            events.next().await,
            Some(Ok(StreamResponse::Error(_)))
        ));
    }

    #[cfg(any(feature = "rustls-tls", feature = "native-tls"))]
    #[test]
    fn test_with_root_certificates_pem_valid() {
        let pem = crate::test_utils::rcgen_self_signed_ca_pem();
        let f = RestTransportFactory::with_root_certificates_pem(&pem).unwrap();
        assert_eq!(f.protocol(), TRANSPORT_PROTOCOL_HTTP_JSON);
    }

    #[cfg(any(feature = "rustls-tls", feature = "native-tls"))]
    #[tokio::test]
    async fn test_with_root_certificates_pem_factory_create() {
        let pem = crate::test_utils::rcgen_self_signed_ca_pem();
        let f = RestTransportFactory::with_root_certificates_pem(&pem).unwrap();
        let card = AgentCard::new("Test", "Test", "1.0")
            .with_default_input_modes(vec!["text/plain".into()])
            .with_default_output_modes(vec!["text/plain".into()]);
        let iface = AgentInterface::new("https://localhost:3443/rest", "HTTP+JSON");
        let transport = f.create(&card, &iface).await.unwrap();
        transport.destroy().await.unwrap();
    }
}
