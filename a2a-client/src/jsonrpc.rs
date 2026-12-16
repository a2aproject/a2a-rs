// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use a2a::*;
use a2a_pb::protojson_conv::{self, ProtoJsonPayload};
use async_trait::async_trait;
use futures::stream::{self, BoxStream, StreamExt};
use reqwest::Client;
use std::collections::VecDeque;

use serde_json::Value;

#[cfg(feature = "unstable-1-1")]
use crate::live::LiveSession;
#[cfg(feature = "unstable-1-1")]
use crate::live_calls::{self, Calls};
use crate::push_config_compat::{
    deserialize_list_task_push_notification_configs_response,
    deserialize_task_push_notification_config,
    serialize_create_task_push_notification_config_request,
};
use crate::transport::{ServiceParams, Transport, TransportFactory};
use crate::wire;

fn parse_jsonrpc_error(err: JsonRpcError) -> A2AError {
    let details: Vec<TypedDetail> = err
        .data
        .and_then(|data| match data {
            Value::Array(a) => Some(a),
            _ => None,
        })
        .map(|arr| {
            arr.into_iter()
                .filter_map(|v| serde_json::from_value::<TypedDetail>(v).ok())
                .collect()
        })
        .unwrap_or_default();

    a2a::a2a_error_from_details(err.code, err.message, details)
}

/// Parses a JSON-RPC envelope. A body that is not one, sent with a non-success
/// status (an authenticating proxy's 401, a gateway's 429 or 502), is reported
/// with that status, as the REST transport reports it.
fn parse_jsonrpc_response(
    status: reqwest::StatusCode,
    body: &str,
    expected_id: &JsonRpcId,
) -> Result<JsonRpcResponse, A2AError> {
    let response: JsonRpcResponse = serde_json::from_str(body).map_err(|e| {
        if status.is_success() {
            A2AError::internal(format!("failed to parse JSON-RPC response: {e}"))
        } else {
            A2AError::internal(format!("HTTP {status}: {body}"))
        }
    })?;
    validate_response_id(&response, expected_id)?;
    Ok(response)
}

fn validate_response_id(response: &JsonRpcResponse, expected: &JsonRpcId) -> Result<(), A2AError> {
    if response.id == *expected || (response.id == JsonRpcId::Null && response.error.is_some()) {
        return Ok(());
    }
    Err(A2AError::new(
        error_code::INVALID_AGENT_RESPONSE,
        format!(
            "JSON-RPC response ID mismatch: expected {expected:?}, got {:?}",
            response.id
        ),
    ))
}

/// JSON-RPC transport implementation.
///
/// Sends all requests as JSON-RPC 2.0 POSTs to a single endpoint.
/// Streaming responses are received via Server-Sent Events (SSE).
pub struct JsonRpcTransport {
    client: Client,
    endpoint: String,
}

impl JsonRpcTransport {
    /// Build a `JsonRpcTransport` from a pre-constructed `reqwest::Client`.
    pub fn new(client: Client, endpoint: String) -> Self {
        JsonRpcTransport { client, endpoint }
    }

    async fn call_value_with_payload(
        &self,
        params: &ServiceParams,
        method: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, A2AError> {
        let id = JsonRpcId::String(uuid::Uuid::now_v7().to_string());
        let rpc_request = JsonRpcRequest::new(id.clone(), method, Some(payload));

        let mut builder = self.client.post(&self.endpoint);
        for (key, values) in params {
            for v in values {
                builder = builder.header(key, v);
            }
        }

        let response = wire::send(&self.client, builder.json(&rpc_request)).await?;
        let status = response.status();

        // Read the body as text first so the raw bytes can be logged before
        // they become a typed value; one error message still covers both a
        // transport failure and a parse failure, as `json()` did.
        let body = wire::response_text(response)
            .await
            .map_err(|e| A2AError::internal(format!("failed to parse JSON-RPC response: {e}")))?;
        let rpc_response = parse_jsonrpc_response(status, &body, &id)?;

        if let Some(err) = rpc_response.error {
            return Err(parse_jsonrpc_error(err));
        }

        rpc_response
            .result
            .ok_or_else(|| A2AError::internal("JSON-RPC response missing result"))
    }

    async fn call_value<Req>(
        &self,
        params: &ServiceParams,
        method: &str,
        request_params: &Req,
    ) -> Result<serde_json::Value, A2AError>
    where
        Req: ProtoJsonPayload,
    {
        let payload = protojson_conv::to_value(request_params).map_err(|e| {
            A2AError::internal(format!("failed to serialize request as ProtoJSON: {e}"))
        })?;

        self.call_value_with_payload(params, method, payload).await
    }

    async fn call<Req, Resp>(
        &self,
        params: &ServiceParams,
        method: &str,
        request_params: &Req,
    ) -> Result<Resp, A2AError>
    where
        Req: ProtoJsonPayload,
        Resp: ProtoJsonPayload,
    {
        let result = self.call_value(params, method, request_params).await?;

        protojson_conv::from_value(result)
            .map_err(|e| A2AError::internal(format!("failed to deserialize result: {e}")))
    }

    async fn call_streaming<Req>(
        &self,
        params: &ServiceParams,
        method: &str,
        request_params: &Req,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError>
    where
        Req: ProtoJsonPayload,
    {
        match self.call_streamed(params, method, request_params).await? {
            Streamed::Events(events) => Ok(events),
            Streamed::Result(_) => Err(A2AError::internal(
                "expected streaming response but got non-streaming JSON-RPC result",
            )),
        }
    }

    async fn call_streamed<Req>(
        &self,
        params: &ServiceParams,
        method: &str,
        request_params: &Req,
    ) -> Result<Streamed, A2AError>
    where
        Req: ProtoJsonPayload,
    {
        let id = JsonRpcId::String(uuid::Uuid::now_v7().to_string());
        let payload = protojson_conv::to_value(request_params).map_err(|e| {
            A2AError::internal(format!("failed to serialize request as ProtoJSON: {e}"))
        })?;
        let rpc_request = JsonRpcRequest::new(id.clone(), method, Some(payload));

        let mut builder = self
            .client
            .post(&self.endpoint)
            .header("Accept", "text/event-stream");
        for (key, values) in params {
            for v in values {
                builder = builder.header(key, v);
            }
        }

        let response = wire::send(&self.client, builder.json(&rpc_request)).await?;

        // A JSON-RPC error answering a streaming call arrives as a normal
        // (non-SSE) JSON body with HTTP 200, since JSON-RPC reports failures
        // in the envelope rather than via status code. Detect that case by
        // content type before handing the body to the SSE parser, which
        // would otherwise find no `data:` frames and yield an empty stream.
        // A success with no content type is still treated as a stream:
        // reading it to inspect it would hang on a stream that has not sent
        // anything yet. A non-success status is never a stream.
        let status = response.status();
        let is_event_stream = status.is_success()
            && response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .map(|v| v.as_bytes().starts_with(b"text/event-stream"))
                .unwrap_or(true);

        if is_event_stream {
            let stream = response.bytes_stream();
            Ok(Streamed::Events(parse_sse_stream_with_id(stream, Some(id))))
        } else {
            let body = wire::response_text(response).await.map_err(|e| {
                A2AError::internal(format!("failed to parse JSON-RPC response: {e}"))
            })?;
            let rpc_response = parse_jsonrpc_response(status, &body, &id)?;

            match (rpc_response.error, rpc_response.result) {
                (Some(err), _) => Err(parse_jsonrpc_error(err)),
                (None, result) => Ok(Streamed::Result(result.unwrap_or(Value::Null))),
            }
        }
    }
}

/// What a call that asked for an event stream is answered with.
enum Streamed {
    Events(BoxStream<'static, Result<StreamResponse, A2AError>>),
    /// The result of a JSON-RPC response in the place of a stream, which only
    /// a live call reads.
    #[cfg_attr(not(feature = "unstable-1-1"), allow(dead_code))]
    Result(Value),
}

/// Find the end of an SSE event boundary in a byte buffer.
///
/// SSE line terminators per https://html.spec.whatwg.org/multipage/server-sent-events.html#event-stream-interpretation:
/// `\n\n`, `\r\r`, and `\r\n\r\n` are all valid event separators.
pub(crate) fn find_event_boundary(buf: &[u8]) -> Option<(usize, usize)> {
    for i in 0..buf.len().saturating_sub(1) {
        if buf[i] == b'\n' && buf[i + 1] == b'\n' {
            return Some((i, i + 2));
        }
        if buf[i] == b'\r' && buf[i + 1] == b'\r' {
            return Some((i, i + 2));
        }
        if i + 3 < buf.len() && &buf[i..i + 4] == b"\r\n\r\n" {
            return Some((i, i + 4));
        }
    }
    None
}

/// `StreamResponse` payload keys this client knows, in both ProtoJSON spellings.
const STREAM_PAYLOAD_KEYS: [&str; 9] = [
    "task",
    "message",
    "statusUpdate",
    "status_update",
    "artifactUpdate",
    "artifact_update",
    "messageUpdate",
    "message_update",
    "error",
];

/// Keys of a 0.3 event or a JSON-RPC envelope. An object with any of them is
/// malformed, not a payload kind from a later version.
const NOT_A_PAYLOAD_KEYS: [&str; 9] = [
    "kind",
    "jsonrpc",
    "id",
    "result",
    "taskId",
    "contextId",
    "messageId",
    "status",
    "parts",
];

/// Decodes one `StreamResponse`. A payload kind this client does not know is
/// skipped (spec §3.2.3); an empty or null payload is still an error.
pub(crate) fn decode_stream_value(
    value: Value,
    context: &str,
) -> Option<Result<StreamResponse, A2AError>> {
    let unknown_kind = value.as_object().is_some_and(|fields| {
        !fields.is_empty()
            && !fields.keys().any(|key| {
                STREAM_PAYLOAD_KEYS.contains(&key.as_str())
                    || NOT_A_PAYLOAD_KEYS.contains(&key.as_str())
            })
    });
    match protojson_conv::from_value::<StreamResponse>(value) {
        Ok(event) => Some(Ok(event)),
        Err(protojson_conv::ProtoJsonPayloadError::MissingPayload(_)) if unknown_kind => None,
        Err(error) => Some(Err(A2AError::internal(format!("{context}: {error}")))),
    }
}

/// [`decode_stream_value`] for the text of an event.
fn decode_stream_text(data: &str, context: &str) -> Option<Result<StreamResponse, A2AError>> {
    match serde_json::from_str::<Value>(data) {
        Ok(value) => decode_stream_value(value, context),
        Err(error) => Some(Err(A2AError::internal(format!(
            "{context}: {}",
            protojson_conv::ProtoJsonPayloadError::Json(error)
        )))),
    }
}

/// Interpret whatever is left in the buffer when the byte stream ends.
///
/// Anything not terminated by an SSE event boundary would otherwise be
/// dropped, turning a cut stream into an empty, successfully-closed one.
/// Three shapes reach here:
///
/// 1. a final SSE event the server never terminated with a blank line —
///    parsed through the same callback as a framed event, so it works for
///    both the JSON-RPC and REST bindings;
/// 2. a plain JSON-RPC envelope, from a server that answered a streaming
///    call with an error and either omitted `Content-Type` (which
///    [`send_streaming_message`] must assume is a stream, since inspecting
///    the body would hang one that has not sent anything yet) or declared
///    `text/event-stream` and sent an envelope anyway;
/// 3. trailing whitespace, which servers commonly send and which means the
///    stream ended cleanly.
///
/// Anything else is reported rather than swallowed: a non-empty tail that
/// parses as neither means the stream was cut mid-message, and ending
/// silently is the one answer that is always wrong.
pub(crate) fn parse_stream_tail(
    buf: &[u8],
    parse_event: &dyn Fn(&str) -> Option<Result<StreamResponse, A2AError>>,
    expected_id: Option<&JsonRpcId>,
) -> Option<Result<StreamResponse, A2AError>> {
    let text = match std::str::from_utf8(buf) {
        Ok(text) => text,
        Err(error) => {
            return Some(Err(A2AError::internal(format!(
                "SSE UTF-8 decode error at end of stream: {error}"
            ))));
        }
    };

    if text.trim().is_empty() {
        return None;
    }

    // An unterminated final event: same parse as the framed path.
    if text.lines().any(|line| line.starts_with("data:")) {
        return parse_event(text);
    }

    // A plain JSON-RPC envelope answering the streaming call.
    if let Ok(response) = serde_json::from_str::<JsonRpcResponse>(text) {
        if let Some(expected_id) = expected_id {
            if let Err(error) = validate_response_id(&response, expected_id) {
                return Some(Err(error));
            }
        }
        if let Some(error) = response.error {
            return Some(Err(parse_jsonrpc_error(error)));
        }
        if let Some(result) = response.result {
            return decode_stream_value(result, "failed to parse JSON-RPC result at end of stream");
        }
    }

    Some(Err(A2AError::internal(format!(
        "stream ended with {} unparseable trailing byte(s); the connection was probably cut \
         mid-message",
        buf.len()
    ))))
}

/// Keep locally detected protocol failures distinct from errors sent by the
/// server, even when both carry the same A2A error code.
struct ParsedEvent {
    item: Result<StreamResponse, A2AError>,
    terminal: bool,
}

impl ParsedEvent {
    fn deliver(item: Result<StreamResponse, A2AError>) -> Self {
        Self {
            item,
            terminal: false,
        }
    }

    fn terminal(error: A2AError) -> Self {
        Self {
            item: Err(error),
            terminal: true,
        }
    }
}

/// Shared SSE byte-stream parser that abstracts over the event-parse callback.
///
/// `parse_event` is invoked on each complete `\n\n`/`\r\r`/`\r\n\r\n`-delimited
/// event; it should return `Some(result)` to emit the event or `None` to skip it.
fn parse_sse_bytes<F>(
    stream: impl futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
    parse_event: F,
    expected_id: Option<JsonRpcId>,
) -> BoxStream<'static, Result<StreamResponse, A2AError>>
where
    F: Fn(&str) -> Option<ParsedEvent> + Clone + Send + 'static,
{
    let mapped = stream::unfold(
        (
            // Fused: after the tail is emitted the unfold polls once more,
            // and polling a stream after it has returned `None` is allowed
            // to panic.
            Some(Box::pin(stream.fuse())),
            Vec::<u8>::new(),
            VecDeque::<ParsedEvent>::new(),
            parse_event,
            expected_id,
            false,
        ),
        |(mut stream, mut buf, mut pending, parse_event, expected_id, terminal)| async move {
            if terminal {
                return None;
            }
            loop {
                // Drain already-parsed events before reading more bytes.
                // Ensures all events from a single chunk are delivered before
                // polling the stream again.
                if let Some(event) = pending.pop_front() {
                    let terminal = event.terminal;
                    if terminal {
                        stream = None;
                    }
                    return Some((
                        event.item,
                        (stream, buf, pending, parse_event, expected_id, terminal),
                    ));
                }
                match stream.as_mut().expect("non-terminal stream").next().await {
                    Some(Ok(chunk)) => {
                        // Keep the buffer as raw bytes; defer UTF-8 decoding to event boundaries.
                        buf.extend_from_slice(&chunk);
                        while let Some((start, end)) = find_event_boundary(&buf) {
                            let event_bytes: Vec<u8> = buf.drain(..end).collect();
                            let event_text = match std::str::from_utf8(&event_bytes[..start]) {
                                Ok(s) => s,
                                Err(e) => {
                                    pending.push_back(ParsedEvent::deliver(Err(
                                        A2AError::internal(format!("SSE UTF-8 decode error: {e}")),
                                    )));
                                    continue;
                                }
                            };

                            // Logged here rather than in each binding: this
                            // parser is shared, so one call covers JSON-RPC
                            // and REST streaming alike.
                            crate::wire::log_stream_event(event_text);

                            if let Some(result) = parse_event(event_text) {
                                pending.push_back(result);
                            }
                        }
                    }
                    Some(Err(e)) => {
                        pending.push_back(ParsedEvent::deliver(Err(A2AError::internal(format!(
                            "SSE stream error: {e}"
                        )))));
                    }
                    None => {
                        // End of stream: interpret the residual buffer
                        // rather than dropping it (#197).
                        let tail = std::mem::take(&mut buf);
                        return parse_stream_tail(
                            &tail,
                            &|text| parse_event(text).map(|event| event.item),
                            expected_id.as_ref(),
                        )
                        .map(|item| {
                            (
                                item,
                                (stream, buf, pending, parse_event, expected_id, false),
                            )
                        });
                    }
                }
            }
        },
    );

    Box::pin(mapped)
}

/// Parse an SSE byte stream into StreamResponse events (JSON-RPC envelope).
#[cfg(test)]
fn parse_sse_stream(
    stream: impl futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
    parse_sse_stream_with_id(stream, None)
}

fn parse_sse_stream_with_id(
    stream: impl futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
    expected_id: Option<JsonRpcId>,
) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
    let event_id = expected_id.clone();
    parse_sse_bytes(
        stream,
        move |event_text| {
            // Extract `data:` lines from the SSE event
            let mut data = String::new();
            for line in event_text.lines() {
                if let Some(d) = line.strip_prefix("data: ") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(d);
                } else if let Some(d) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(d);
                }
            }
            if data.is_empty() {
                return None;
            }

            // Try JSON-RPC envelope first
            match serde_json::from_str::<JsonRpcResponse>(&data) {
                Ok(rpc_resp) => {
                    if let Some(expected_id) = &event_id {
                        if let Err(error) = validate_response_id(&rpc_resp, expected_id) {
                            return Some(ParsedEvent::terminal(error));
                        }
                    }
                    if let Some(err) = rpc_resp.error {
                        return Some(ParsedEvent::deliver(Err(parse_jsonrpc_error(err))));
                    }
                    if let Some(result) = rpc_resp.result {
                        decode_stream_value(result, "SSE parse error").map(ParsedEvent::deliver)
                    } else {
                        None
                    }
                }
                Err(_) => {
                    if event_id.is_some()
                        && let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&data)
                        && ["jsonrpc", "id", "result", "error"]
                            .iter()
                            .any(|key| object.contains_key(*key))
                    {
                        return Some(ParsedEvent::terminal(A2AError::new(
                            error_code::INVALID_AGENT_RESPONSE,
                            "malformed JSON-RPC response envelope",
                        )));
                    }
                    // Fallback: parse directly as StreamResponse
                    decode_stream_text(&data, "SSE parse error").map(ParsedEvent::deliver)
                }
            }
        },
        expected_id,
    )
}

/// Parse an SSE byte stream into StreamResponse events (REST binding).
/// Unlike the JSON-RPC variant, this expects data lines to contain
/// raw StreamResponse JSON (not wrapped in a JSON-RPC envelope).
pub(crate) fn parse_sse_stream_rest(
    stream: impl futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
    parse_sse_bytes(
        stream,
        |event_text| {
            let mut data = String::new();
            for line in event_text.lines() {
                if let Some(d) = line.strip_prefix("data: ") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(d);
                } else if let Some(d) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(d);
                }
            }
            if data.is_empty() {
                return None;
            }
            let value = match serde_json::from_str::<Value>(&data) {
                Ok(value) => value,
                Err(error) => {
                    return Some(ParsedEvent::deliver(Err(A2AError::internal(format!(
                        "SSE parse error: {}",
                        protojson_conv::ProtoJsonPayloadError::Json(error)
                    )))));
                }
            };
            if let Some(error) = crate::rest::rest_stream_error(&value) {
                return Some(ParsedEvent::deliver(Err(error)));
            }

            decode_stream_value(value, "SSE parse error").map(ParsedEvent::deliver)
        },
        None,
    )
}

#[cfg(feature = "unstable-1-1")]
#[async_trait]
impl Calls for JsonRpcTransport {
    async fn downlink(
        &self,
        params: &ServiceParams,
        first: &StreamRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        let method = methods::SEND_LIVE_MESSAGE;
        match self.call_streamed(params, method, first).await? {
            Streamed::Events(events) => Ok(events),
            // A single response is the `StreamResponse` it is, such as the
            // `StreamError` that rejects the request, and ends the downlink.
            Streamed::Result(result) => {
                let answer = decode_stream_value(result, "failed to parse the response");
                Ok(stream::iter(answer).boxed())
            }
        }
    }

    async fn uplink(
        &self,
        params: &ServiceParams,
        request: &StreamRequest,
    ) -> Result<StreamResponse, A2AError> {
        self.call(params, methods::SEND_LIVE_MESSAGE, request).await
    }
}

#[async_trait]
impl Transport for JsonRpcTransport {
    async fn send_message(
        &self,
        params: &ServiceParams,
        req: &SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError> {
        self.call(params, methods::SEND_MESSAGE, req).await
    }

    async fn send_streaming_message(
        &self,
        params: &ServiceParams,
        req: &SendMessageRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.call_streaming(params, methods::SEND_STREAMING_MESSAGE, req)
            .await
    }

    #[cfg(feature = "unstable-1-1")]
    async fn send_live_message(
        &self,
        params: &ServiceParams,
        first: &StreamRequest,
    ) -> Result<LiveSession, A2AError> {
        let calls = JsonRpcTransport::new(self.client.clone(), self.endpoint.clone());
        live_calls::open(calls, params, first).await
    }

    async fn get_task(
        &self,
        params: &ServiceParams,
        req: &GetTaskRequest,
    ) -> Result<Task, A2AError> {
        self.call(params, methods::GET_TASK, req).await
    }

    async fn list_tasks(
        &self,
        params: &ServiceParams,
        req: &ListTasksRequest,
    ) -> Result<ListTasksResponse, A2AError> {
        self.call(params, methods::LIST_TASKS, req).await
    }

    async fn cancel_task(
        &self,
        params: &ServiceParams,
        req: &CancelTaskRequest,
    ) -> Result<Task, A2AError> {
        self.call(params, methods::CANCEL_TASK, req).await
    }

    async fn subscribe_to_task(
        &self,
        params: &ServiceParams,
        req: &SubscribeToTaskRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.call_streaming(params, methods::SUBSCRIBE_TO_TASK, req)
            .await
    }

    async fn create_push_config(
        &self,
        params: &ServiceParams,
        req: &TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        let payload = serialize_create_task_push_notification_config_request(req)?;
        let result = self
            .call_value_with_payload(params, methods::CREATE_PUSH_CONFIG, payload)
            .await?;
        deserialize_task_push_notification_config(result)
    }

    async fn get_push_config(
        &self,
        params: &ServiceParams,
        req: &GetTaskPushNotificationConfigRequest,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        let result = self
            .call_value(params, methods::GET_PUSH_CONFIG, req)
            .await?;
        deserialize_task_push_notification_config(result)
    }

    async fn list_push_configs(
        &self,
        params: &ServiceParams,
        req: &ListTaskPushNotificationConfigsRequest,
    ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError> {
        let result = self
            .call_value(params, methods::LIST_PUSH_CONFIGS, req)
            .await?;
        deserialize_list_task_push_notification_configs_response(result)
    }

    async fn delete_push_config(
        &self,
        params: &ServiceParams,
        req: &DeleteTaskPushNotificationConfigRequest,
    ) -> Result<(), A2AError> {
        let id = JsonRpcId::String(uuid::Uuid::now_v7().to_string());
        let request_params = protojson_conv::to_value(req).map_err(|e| {
            A2AError::internal(format!("failed to serialize request as ProtoJSON: {e}"))
        })?;
        let rpc_request = JsonRpcRequest::new(
            id.clone(),
            methods::DELETE_PUSH_CONFIG,
            Some(request_params),
        );

        let mut builder = self.client.post(&self.endpoint);
        for (key, values) in params {
            for v in values {
                builder = builder.header(key, v);
            }
        }

        let response = wire::send(&self.client, builder.json(&rpc_request)).await?;
        let status = response.status();

        let body = wire::response_text(response)
            .await
            .map_err(|e| A2AError::internal(format!("failed to parse JSON-RPC response: {e}")))?;
        let rpc_response = parse_jsonrpc_response(status, &body, &id)?;

        if let Some(err) = rpc_response.error {
            return Err(parse_jsonrpc_error(err));
        }

        Ok(())
    }

    async fn get_extended_agent_card(
        &self,
        params: &ServiceParams,
        req: &GetExtendedAgentCardRequest,
    ) -> Result<AgentCard, A2AError> {
        self.call(params, methods::GET_EXTENDED_AGENT_CARD, req)
            .await
    }

    async fn destroy(&self) -> Result<(), A2AError> {
        Ok(())
    }
}

/// Factory for creating [`JsonRpcTransport`] instances.
pub struct JsonRpcTransportFactory {
    client: Client,
}

impl JsonRpcTransportFactory {
    pub fn new(client: Option<Client>) -> Self {
        JsonRpcTransportFactory {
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
impl TransportFactory for JsonRpcTransportFactory {
    fn protocol(&self) -> &str {
        TRANSPORT_PROTOCOL_JSONRPC
    }

    async fn create(
        &self,
        _card: &AgentCard,
        iface: &AgentInterface,
    ) -> Result<Box<dyn Transport>, A2AError> {
        Ok(Box::new(JsonRpcTransport::new(
            self.client.clone(),
            iface.url.clone(),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use a2a_pb::protojson_conv;
    use futures::StreamExt;
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::oneshot;

    /// Helper: build an SSE byte stream from raw text chunks.
    fn byte_stream(
        chunks: Vec<String>,
    ) -> impl futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static {
        stream::iter(
            chunks
                .into_iter()
                .map(|s| Ok(bytes::Bytes::from(s)))
                .collect::<Vec<_>>(),
        )
    }

    #[derive(Clone, Copy)]
    enum ResponseId {
        EchoRequest,
        AsProvided,
    }

    async fn spawn_jsonrpc_server(
        response_body: String,
        response_id: ResponseId,
    ) -> (String, oneshot::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (request_tx, request_rx) = oneshot::channel();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            let request_body = request.split_once("\r\n\r\n").unwrap().1;
            let request_id = serde_json::from_str::<Value>(request_body).unwrap()["id"].clone();
            let response_body = match response_id {
                ResponseId::EchoRequest => {
                    let mut value: Value = serde_json::from_str(&response_body).unwrap();
                    value["id"] = request_id;
                    value.to_string()
                }
                ResponseId::AsProvided => response_body,
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                response_body.len(),
                response_body,
            );

            let _ = request_tx.send(request);
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        (format!("http://{addr}"), request_rx)
    }

    async fn spawn_jsonrpc_sse_server(sse_body: String, response_id: ResponseId) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            let request_body = request.split_once("\r\n\r\n").unwrap().1;
            let request_id = serde_json::from_str::<Value>(request_body).unwrap()["id"].clone();
            let sse_body = sse_body
                .lines()
                .map(|line| {
                    if matches!(response_id, ResponseId::EchoRequest)
                        && let Some(data) = line.strip_prefix("data: ")
                    {
                        if let Ok(mut value) = serde_json::from_str::<Value>(data) {
                            if value.get("id").is_some() {
                                value["id"] = request_id.clone();
                                return format!("data: {value}");
                            }
                        }
                    }
                    line.to_owned()
                })
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body,
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        format!("http://{addr}")
    }

    /// Answers one request with `status` and a body that is not JSON-RPC, as an
    /// authenticating proxy or a gateway in front of the agent does.
    async fn spawn_http_error_server(status: &'static str, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _request = read_http_request(&mut socket).await;
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len(),
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        format!("http://{addr}")
    }

    async fn read_http_request(socket: &mut TcpStream) -> String {
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 1024];
        let mut expected_len = None;

        loop {
            let read = socket.read(&mut chunk).await.unwrap();
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);

            if expected_len.is_none() {
                if let Some(header_end) = find_header_end(&buffer) {
                    let headers = String::from_utf8_lossy(&buffer[..header_end]);
                    expected_len = Some(header_end + parse_content_length(&headers));
                }
            }

            if let Some(total_len) = expected_len {
                if buffer.len() >= total_len {
                    break;
                }
            }
        }

        String::from_utf8(buffer).unwrap()
    }

    fn find_header_end(buffer: &[u8]) -> Option<usize> {
        buffer
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|position| position + 4)
    }

    fn parse_content_length(headers: &str) -> usize {
        headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0)
    }

    fn sample_create_push_config_request() -> TaskPushNotificationConfig {
        TaskPushNotificationConfig::new("task-1", "https://example.invalid/webhook")
            .with_id("cfg-1")
            .with_token("secret-token")
            .with_authentication(AuthenticationInfo::new("Bearer").with_credentials("credential"))
            .with_tenant("tenant-1")
    }

    #[tokio::test]
    async fn test_parse_sse_stream_jsonrpc_envelope() {
        // Build a JSON-RPC response wrapping a StreamResponse (StatusUpdate)
        let status_update =
            TaskStatusUpdateEvent::new("t1", "c1", TaskStatus::new(TaskState::Working));
        let sr = StreamResponse::StatusUpdate(status_update);
        let result_val = protojson_conv::to_value(&sr).unwrap();
        let rpc_resp = JsonRpcResponse::success(JsonRpcId::Number(1), result_val);
        let data = serde_json::to_string(&rpc_resp).unwrap();
        let sse_text = format!("data: {}\n\n", data);

        let stream = byte_stream(vec![sse_text]);
        let mut parsed = parse_sse_stream(stream);
        let item = parsed.next().await.unwrap().unwrap();
        assert!(matches!(item, StreamResponse::StatusUpdate(_)));
        assert!(parsed.next().await.is_none());
    }

    #[tokio::test]
    async fn test_parse_sse_stream_jsonrpc_error() {
        let rpc_resp = JsonRpcResponse::error(
            JsonRpcId::Number(1),
            JsonRpcError::new(-32600, "bad request"),
        );
        let data = serde_json::to_string(&rpc_resp).unwrap();
        let sse_text = format!("data: {}\n\n", data);

        let stream = byte_stream(vec![sse_text]);
        let mut parsed = parse_sse_stream(stream);
        let item = parsed.next().await.unwrap();
        assert!(item.is_err());
    }

    #[tokio::test]
    async fn multiline_sse_jsonrpc_error_validates_response_id() {
        for (response_id, expected_code) in [
            ("expected", -32600),
            ("another-request", error_code::INVALID_AGENT_RESPONSE),
        ] {
            let event = format!(
                "data: {{\"jsonrpc\":\"2.0\",\ndata:\"id\":\"{response_id}\",\ndata: \"error\":{{\"code\":-32600,\"message\":\"bad request\"}}}}\n\n"
            );
            let stream = byte_stream(vec![event]);
            let mut parsed =
                parse_sse_stream_with_id(stream, Some(JsonRpcId::String("expected".into())));
            assert_eq!(
                parsed.next().await.unwrap().unwrap_err().code,
                expected_code
            );
            assert!(parsed.next().await.is_none());
        }
    }

    #[tokio::test]
    async fn multiline_rest_sse_event_preserves_status_update() {
        let event = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
            "task-1",
            "context-1",
            TaskStatus::new(TaskState::Working),
        ));
        let data =
            serde_json::to_string_pretty(&protojson_conv::to_value(&event).unwrap()).unwrap();
        let sse = data
            .lines()
            .enumerate()
            .map(|(i, line)| format!("{}{}\n", if i % 2 == 0 { "data: " } else { "data:" }, line))
            .collect::<String>()
            + "\n";
        let mut parsed = parse_sse_stream_rest(byte_stream(vec![sse]));
        match parsed.next().await.unwrap().unwrap() {
            StreamResponse::StatusUpdate(update) => {
                assert_eq!(update.task_id, "task-1");
                assert_eq!(update.status.state, TaskState::Working);
            }
            other => panic!("expected status update, got {other:?}"),
        }
        assert!(parsed.next().await.is_none());
    }

    #[tokio::test]
    async fn test_parse_sse_stream_direct_stream_response() {
        // When the data is not a valid JSON-RPC envelope, try parsing directly as StreamResponse
        let status_update =
            TaskStatusUpdateEvent::new("t1", "c1", TaskStatus::new(TaskState::Completed));
        let sr = StreamResponse::StatusUpdate(status_update);
        let data = serde_json::to_string(&protojson_conv::to_value(&sr).unwrap()).unwrap();
        let sse_text = format!("data: {}\n\n", data);

        let stream = byte_stream(vec![sse_text]);
        let mut parsed = parse_sse_stream(stream);
        let item = parsed.next().await.unwrap().unwrap();
        assert!(matches!(item, StreamResponse::StatusUpdate(_)));
    }

    #[tokio::test]
    async fn test_parse_sse_stream_rest_ok() {
        let status_update =
            TaskStatusUpdateEvent::new("t1", "c1", TaskStatus::new(TaskState::Working));
        let sr = StreamResponse::StatusUpdate(status_update);
        let data = serde_json::to_string(&protojson_conv::to_value(&sr).unwrap()).unwrap();
        let sse_text = format!("data: {}\n\n", data);

        let stream = byte_stream(vec![sse_text]);
        let mut parsed = parse_sse_stream_rest(stream);
        let item = parsed.next().await.unwrap().unwrap();
        assert!(matches!(item, StreamResponse::StatusUpdate(_)));
    }

    #[tokio::test]
    async fn test_parse_sse_stream_rest_error_event_keeps_its_code() {
        let error = serde_json::json!({"error": {
            "code": 404,
            "status": "NOT_FOUND",
            "message": "task not found: t1",
            "details": [{
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": "TASK_NOT_FOUND",
                "domain": "a2a-protocol.org"
            }]
        }});
        let stream = byte_stream(vec![format!("data: {error}\n\n")]);
        let mut parsed = parse_sse_stream_rest(stream);
        let err = parsed.next().await.unwrap().unwrap_err();
        assert_eq!(err.code, error_code::TASK_NOT_FOUND);
        assert_eq!(err.message, "task not found: t1");
    }

    /// ProtoJSON omits an empty message: the event still ends the stream
    /// with its code, and is not read as a StreamError.
    #[tokio::test]
    async fn test_parse_sse_stream_rest_error_event_without_a_message_keeps_its_code() {
        let error = serde_json::json!({"error": {
            "code": 5,
            "details": [{
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": "TASK_NOT_FOUND",
                "domain": "a2a-protocol.org"
            }]
        }});
        let stream = byte_stream(vec![format!("data: {error}\n\n")]);
        let mut parsed = parse_sse_stream_rest(stream);
        let err = parsed.next().await.unwrap().unwrap_err();
        assert_eq!(err.code, error_code::TASK_NOT_FOUND);
    }

    /// A 1.1 `StreamError` is an `error` event too, with a string `code`: it
    /// is delivered, and the stream goes on.
    #[tokio::test]
    async fn test_parse_sse_stream_rest_stream_error_is_an_event() {
        let rejection = serde_json::json!({"error": {
            "code": "UNAVAILABLE",
            "message": "not accepting input",
            "referenceId": "m2"
        }});
        let status = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
            "t1",
            "c1",
            TaskStatus::new(TaskState::Working),
        ));
        let status = protojson_conv::to_value(&status).unwrap();
        let stream = byte_stream(vec![format!("data: {rejection}\n\ndata: {status}\n\n")]);
        let items: Vec<_> = parse_sse_stream_rest(stream).collect().await;
        let expected = StreamError::new("UNAVAILABLE")
            .with_message("not accepting input")
            .with_reference_id("m2");
        assert_eq!(items.len(), 2, "{items:?}");
        assert_eq!(
            items[0].as_ref().ok(),
            Some(&StreamResponse::Error(expected))
        );
        assert!(
            matches!(items[1], Ok(StreamResponse::StatusUpdate(_))),
            "{items:?}"
        );
    }

    #[tokio::test]
    async fn test_parse_sse_stream_rest_parse_error() {
        let sse_text = "data: not-valid-json\n\n".to_string();
        let stream = byte_stream(vec![sse_text]);
        let mut parsed = parse_sse_stream_rest(stream);
        let item = parsed.next().await.unwrap();
        assert!(item.is_err());
    }

    #[tokio::test]
    async fn test_parse_sse_stream_empty_data_lines_skipped() {
        // Event with no data: lines should be skipped
        let sr = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
            "t1",
            "c1",
            TaskStatus::new(TaskState::Completed),
        ));
        let data = serde_json::to_string(&protojson_conv::to_value(&sr).unwrap()).unwrap();
        // First event has no data, second has data
        let sse_text = format!("event: ping\n\ndata: {}\n\n", data);

        let stream = byte_stream(vec![sse_text]);
        let mut parsed = parse_sse_stream_rest(stream);
        let item = parsed.next().await.unwrap().unwrap();
        assert!(matches!(item, StreamResponse::StatusUpdate(_)));
    }

    #[tokio::test]
    async fn test_parse_sse_stream_chunked_delivery() {
        // Data arrives split across multiple chunks
        let sr = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
            "t1",
            "c1",
            TaskStatus::new(TaskState::Completed),
        ));
        let data = serde_json::to_string(&protojson_conv::to_value(&sr).unwrap()).unwrap();
        let full = format!("data: {}\n\n", data);
        let mid = full.len() / 2;
        let chunk1 = full[..mid].to_string();
        let chunk2 = full[mid..].to_string();

        let stream = byte_stream(vec![chunk1, chunk2]);
        let mut parsed = parse_sse_stream_rest(stream);
        let item = parsed.next().await.unwrap().unwrap();
        assert!(matches!(item, StreamResponse::StatusUpdate(_)));
    }

    #[tokio::test]
    async fn test_parse_sse_stream_data_no_space() {
        // data:VALUE (no space after colon) is valid SSE
        let sr = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
            "t1",
            "c1",
            TaskStatus::new(TaskState::Completed),
        ));
        let data = serde_json::to_string(&protojson_conv::to_value(&sr).unwrap()).unwrap();
        let sse_text = format!("data:{}\n\n", data);

        let stream = byte_stream(vec![sse_text]);
        let mut parsed = parse_sse_stream_rest(stream);
        let item = parsed.next().await.unwrap().unwrap();
        assert!(matches!(item, StreamResponse::StatusUpdate(_)));
    }

    #[tokio::test]
    async fn test_parse_sse_stream_multiple_events_separate_chunks() {
        let make_sr = |state| {
            StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
                "t1",
                "c1",
                TaskStatus::new(state),
            ))
        };
        let sr1 =
            serde_json::to_string(&protojson_conv::to_value(&make_sr(TaskState::Working)).unwrap())
                .unwrap();
        let sr2 = serde_json::to_string(
            &protojson_conv::to_value(&make_sr(TaskState::Completed)).unwrap(),
        )
        .unwrap();
        let chunk1 = format!("data: {}\n\n", sr1);
        let chunk2 = format!("data: {}\n\n", sr2);

        let stream = byte_stream(vec![chunk1, chunk2]);
        let items: Vec<_> = parse_sse_stream_rest(stream).collect().await;
        assert_eq!(items.len(), 2);
        assert!(items[0].is_ok());
        assert!(items[1].is_ok());
    }

    /// Regression: multiple complete SSE events packed into a single byte
    /// chunk must all be delivered, even when the upstream byte stream ends
    /// immediately after that chunk.
    #[tokio::test]
    async fn test_parse_sse_stream_multiple_events_single_chunk() {
        let make_status = |state| {
            StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
                "t1",
                "c1",
                TaskStatus::new(state),
            ))
        };
        let rpc_payload = |sr: StreamResponse, id: i64| -> String {
            let result = protojson_conv::to_value(&sr).unwrap();
            serde_json::to_string(&JsonRpcResponse::success(JsonRpcId::Number(id), result)).unwrap()
        };
        let combined = format!(
            "data: {}\n\ndata: {}\n\n",
            rpc_payload(make_status(TaskState::Working), 1),
            rpc_payload(make_status(TaskState::Completed), 2),
        );

        // All events in one chunk; stream ends immediately after.
        let stream = byte_stream(vec![combined]);
        let items: Vec<_> = parse_sse_stream(stream).collect().await;
        assert_eq!(
            items.len(),
            2,
            "both events must be delivered even when packed into a single \
             byte chunk followed by end-of-stream; got {items:?}",
        );
        assert!(items[0].is_ok());
        assert!(items[1].is_ok());
    }

    /// REST-binding counterpart of
    /// [`test_parse_sse_stream_multiple_events_single_chunk`]. Same
    /// drain-buffer bug existed in `parse_sse_stream_rest`.
    #[tokio::test]
    async fn test_parse_sse_stream_rest_multiple_events_single_chunk() {
        let make_status = |state| {
            StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
                "t1",
                "c1",
                TaskStatus::new(state),
            ))
        };
        let encode = |sr: StreamResponse| -> String {
            serde_json::to_string(&protojson_conv::to_value(&sr).unwrap()).unwrap()
        };
        let combined = format!(
            "data: {}\n\ndata: {}\n\n",
            encode(make_status(TaskState::Working)),
            encode(make_status(TaskState::Completed)),
        );

        let stream = byte_stream(vec![combined]);
        let items: Vec<_> = parse_sse_stream_rest(stream).collect().await;
        assert_eq!(
            items.len(),
            2,
            "both events must be delivered even when packed into a single \
             byte chunk followed by end-of-stream; got {items:?}",
        );
        assert!(items[0].is_ok());
        assert!(items[1].is_ok());
    }

    /// Regression: a multi-byte UTF-8 character split across two byte chunks
    /// must be decoded intact.  Per-chunk `String::from_utf8_lossy` corrupts
    /// it into U+FFFD; per-event strict decode reassembles it correctly.
    #[tokio::test]
    async fn test_parse_sse_stream_split_multibyte_utf8() {
        // Build `data: {"statusUpdate":{..., "message":{..., "parts":[{"text":"中"}]}}}\n\n`
        // and split the 3-byte UTF-8 encoding of "中" across two byte chunks.
        let message = Message::new(Role::Agent, vec![Part::text("中")])
            .with_message_id("m-1")
            .with_task_id("t1");
        let status_update = TaskStatusUpdateEvent::new(
            "t1",
            "c1",
            TaskStatus::new(TaskState::Working).with_message(message),
        );
        let sr = StreamResponse::StatusUpdate(status_update);
        let result = protojson_conv::to_value(&sr).unwrap();
        let rpc_resp = JsonRpcResponse::success(JsonRpcId::Number(1), result);
        let data = serde_json::to_string(&rpc_resp).unwrap();
        let sse_text = format!("data: {data}\n\n");
        let bytes = sse_text.as_bytes();

        // Find the first multi-byte UTF-8 sequence and split it down the middle.
        let zhong_start = bytes
            .windows(3)
            .position(|w| w == [0xE4, 0xB8, 0xAD])
            .expect("payload must contain the UTF-8 encoding of '中'");
        let split = zhong_start + 1;
        let chunk1 = String::from_utf8_lossy(&bytes[..split]).into_owned();
        let chunk2 = String::from_utf8_lossy(&bytes[split..]).into_owned();
        // Sanity: the naive per-chunk lossy decode we just used for the test
        // setup really did corrupt the payload, so the assertion below is
        // meaningful (the parser must do better).
        assert!(
            chunk1.ends_with(char::REPLACEMENT_CHARACTER)
                || chunk2.starts_with(char::REPLACEMENT_CHARACTER),
            "test setup should split a multi-byte char so naive decode corrupts it",
        );

        // But we feed the parser the ORIGINAL bytes, not the corrupted strings.
        let raw1 = bytes[..split].to_vec();
        let raw2 = bytes[split..].to_vec();
        let raw_stream = stream::iter(vec![
            Ok::<_, reqwest::Error>(bytes::Bytes::from(raw1)),
            Ok::<_, reqwest::Error>(bytes::Bytes::from(raw2)),
        ]);
        let items: Vec<_> = parse_sse_stream(raw_stream).collect().await;
        assert_eq!(items.len(), 1, "expected one event, got {items:?}");
        let event = items.into_iter().next().unwrap().expect("decoded");
        match event {
            StreamResponse::StatusUpdate(su) => {
                let msg = su.status.message.expect("message present");
                let text = match &msg.parts[0].content {
                    PartContent::Text(t) => t.clone(),
                    other => panic!("expected text part, got {other:?}"),
                };
                assert_eq!(text, "中", "multi-byte char must survive chunk split");
            }
            other => panic!("expected StatusUpdate, got {other:?}"),
        }
    }

    /// Invalid UTF-8 inside a complete event must surface an error rather
    /// than silently producing U+FFFD replacement characters.
    #[tokio::test]
    async fn test_parse_sse_stream_invalid_utf8_surfaces_error() {
        // "data: " prefix is ASCII; follow it with an invalid UTF-8 byte
        // sequence (a lone continuation byte), then the \n\n terminator.
        let mut bytes = b"data: ".to_vec();
        bytes.push(0xFF); // never valid in UTF-8
        bytes.extend_from_slice(b"\n\n");
        let raw_stream = stream::iter(vec![Ok::<_, reqwest::Error>(bytes::Bytes::from(bytes))]);
        let items: Vec<_> = parse_sse_stream(raw_stream).collect().await;
        assert_eq!(items.len(), 1, "expected one error item, got {items:?}");
        let err = items.into_iter().next().unwrap().expect_err("should error");
        assert!(
            err.to_string().contains("UTF-8"),
            "error should mention UTF-8 decoding: {err}",
        );
    }

    /// JSON-RPC envelope whose `result` is not a valid `StreamResponse`
    /// must surface a parse error instead of silently dropping the event.
    #[tokio::test]
    async fn test_parse_sse_stream_invalid_protojson_result_surfaces_error() {
        let rpc_resp =
            JsonRpcResponse::success(JsonRpcId::Number(1), serde_json::json!({"task": 42}));
        let data = serde_json::to_string(&rpc_resp).unwrap();
        let sse_text = format!("data: {data}\n\n");
        let stream = byte_stream(vec![sse_text]);
        let items: Vec<_> = parse_sse_stream(stream).collect().await;
        assert_eq!(items.len(), 1, "expected one error item, got {items:?}");
        let err = items.into_iter().next().unwrap().expect_err("should error");
        assert!(
            err.to_string().contains("parse error"),
            "error should mention parse error: {err}",
        );
    }

    /// Direct `StreamResponse` JSON (JSON-RPC fallback path) that fails
    /// protojson conversion must surface a parse error.
    #[tokio::test]
    async fn test_parse_sse_stream_direct_invalid_protojson_surfaces_error() {
        // Not a JSON-RPC envelope (missing `jsonrpc`/`id`) and not a valid
        // StreamResponse — exercises the `Err(_)` fallback branch.
        let sse_text = "data: {\"task\":\"bar\"}\n\n".to_string();
        let stream = byte_stream(vec![sse_text]);
        let items: Vec<_> = parse_sse_stream(stream).collect().await;
        assert_eq!(items.len(), 1, "expected one error item, got {items:?}");
        let err = items.into_iter().next().unwrap().expect_err("should error");
        assert!(
            err.to_string().contains("parse error"),
            "error should mention parse error: {err}",
        );
    }

    /// Errors yielded by the underlying byte stream must be surfaced to the
    /// consumer rather than swallowed.  `futures::stream::iter` only accepts
    /// `Ok` variants typed as `reqwest::Error`, so we need an actual
    /// reqwest::Error instance — obtained by issuing a request against an
    /// address that cannot accept a connection.
    #[tokio::test]
    async fn test_parse_sse_stream_surfaces_stream_errors() {
        // Produce a real reqwest::Error by hitting a listener we bound and
        // then dropped, so the connect fails immediately.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let err = crate::default_reqwest_client(None)
            .unwrap()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect_err("connection should fail");

        let s = stream::iter(vec![Err::<bytes::Bytes, reqwest::Error>(err)]);
        let items: Vec<_> = parse_sse_stream(s).collect().await;
        assert_eq!(items.len(), 1, "expected one error item, got {items:?}");
        let got = items.into_iter().next().unwrap().expect_err("should error");
        assert!(
            got.to_string().contains("SSE stream error"),
            "error should mention SSE stream error: {got}",
        );
    }

    /// REST variant of [`test_parse_sse_stream_surfaces_stream_errors`].
    #[tokio::test]
    async fn test_parse_sse_stream_rest_surfaces_stream_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let err = crate::default_reqwest_client(None)
            .unwrap()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect_err("connection should fail");

        let s = stream::iter(vec![Err::<bytes::Bytes, reqwest::Error>(err)]);
        let items: Vec<_> = parse_sse_stream_rest(s).collect().await;
        assert_eq!(items.len(), 1, "expected one error item, got {items:?}");
        let got = items.into_iter().next().unwrap().expect_err("should error");
        assert!(
            got.to_string().contains("SSE stream error"),
            "error should mention SSE stream error: {got}",
        );
    }

    /// SSE spec allows `\r\n\r\n`, `\n\n`, and `\r\r` as event separators.
    /// This test exercises the `\r\n\r\n` variant.
    #[tokio::test]
    async fn test_parse_sse_stream_crlf_line_endings() {
        let sr = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
            "t1",
            "c1",
            TaskStatus::new(TaskState::Working),
        ));
        let data = serde_json::to_string(&protojson_conv::to_value(&sr).unwrap()).unwrap();
        // Use \r\n\r\n instead of \n\n
        let sse_text = format!("data: {}\r\n\r\n", data);

        let stream = byte_stream(vec![sse_text]);
        let mut parsed = parse_sse_stream(stream);
        let item = parsed.next().await.unwrap().unwrap();
        assert!(matches!(item, StreamResponse::StatusUpdate(_)));
        assert!(parsed.next().await.is_none());
    }

    /// `\r\r` is also a valid SSE event separator per the spec.
    #[tokio::test]
    async fn test_parse_sse_stream_cr_line_endings() {
        let sr = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
            "t1",
            "c1",
            TaskStatus::new(TaskState::Completed),
        ));
        let data = serde_json::to_string(&protojson_conv::to_value(&sr).unwrap()).unwrap();
        let sse_text = format!("data: {}\r\r", data);

        let stream = byte_stream(vec![sse_text]);
        let mut parsed = parse_sse_stream_rest(stream);
        let item = parsed.next().await.unwrap().unwrap();
        assert!(matches!(item, StreamResponse::StatusUpdate(_)));
    }

    #[test]
    fn test_find_event_boundary_lf() {
        assert_eq!(find_event_boundary(b"foo\n\nbar"), Some((3, 5)));
    }

    #[test]
    fn test_find_event_boundary_cr() {
        assert_eq!(find_event_boundary(b"foo\r\rbar"), Some((3, 5)));
    }

    #[test]
    fn test_find_event_boundary_crlf() {
        assert_eq!(find_event_boundary(b"foo\r\n\r\nbar"), Some((3, 7)));
    }

    #[test]
    fn test_find_event_boundary_none() {
        assert!(find_event_boundary(b"no boundary here").is_none());
    }

    #[test]
    fn test_jsonrpc_transport_new() {
        let t = JsonRpcTransport::new(
            crate::default_reqwest_client(None).unwrap(),
            "http://localhost:8080".into(),
        );
        assert_eq!(t.endpoint, "http://localhost:8080");
    }

    #[test]
    fn test_jsonrpc_transport_factory() {
        let f = JsonRpcTransportFactory::new(None);
        assert_eq!(f.protocol(), "JSONRPC");
    }

    #[tokio::test]
    async fn test_jsonrpc_transport_factory_create() {
        let f = JsonRpcTransportFactory::new(None);
        let card = AgentCard::new("Test", "Test", "1.0")
            .with_default_input_modes(vec!["text/plain".into()])
            .with_default_output_modes(vec!["text/plain".into()]);
        let iface = AgentInterface::new("http://localhost:8080", "JSONRPC");
        let transport = f.create(&card, &iface).await.unwrap();
        // Just verify it was created (it's a real transport but we can't call it without a server)
        transport.destroy().await.unwrap();
    }

    #[tokio::test]
    async fn test_create_push_config_sends_flat_request_shape() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": "1",
            "result": {
                "taskId": "task-1",
                "url": "https://example.invalid/webhook",
                "id": "cfg-1",
                "token": "secret-token",
                "authentication": {
                    "scheme": "Bearer",
                    "credentials": "credential"
                },
                "tenant": "tenant-1"
            }
        })
        .to_string();
        let (endpoint, request_rx) = spawn_jsonrpc_server(response, ResponseId::EchoRequest).await;
        let transport =
            JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);
        let mut params = ServiceParams::new();
        params.insert("x-trace".into(), vec!["alpha".into(), "beta".into()]);

        let result = transport
            .create_push_config(&params, &sample_create_push_config_request())
            .await
            .unwrap();

        assert_eq!(result.task_id, "task-1");
        assert_eq!(result.id.as_deref(), Some("cfg-1"));

        let request = request_rx.await.unwrap();
        let request_lower = request.to_ascii_lowercase();
        assert!(request_lower.contains("x-trace: alpha"));
        assert!(request_lower.contains("x-trace: beta"));

        let body = request.split("\r\n\r\n").nth(1).unwrap();
        let payload: Value = serde_json::from_str(body).unwrap();
        assert_eq!(payload["method"], methods::CREATE_PUSH_CONFIG);
        assert_eq!(
            payload["params"],
            json!({
                "taskId": "task-1",
                "url": "https://example.invalid/webhook",
                "id": "cfg-1",
                "token": "secret-token",
                "authentication": {
                    "scheme": "Bearer",
                    "credentials": "credential"
                },
                "tenant": "tenant-1"
            })
        );
    }

    #[tokio::test]
    async fn test_create_push_config_surfaces_jsonrpc_error() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": "1",
            "error": {
                "code": error_code::INVALID_PARAMS,
                "message": "invalid params",
                "data": null
            }
        })
        .to_string();
        let (endpoint, _request_rx) = spawn_jsonrpc_server(response, ResponseId::EchoRequest).await;
        let transport =
            JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);

        let error = transport
            .create_push_config(&ServiceParams::new(), &sample_create_push_config_request())
            .await
            .unwrap_err();

        assert_eq!(error.code, error_code::INVALID_PARAMS);
        assert_eq!(error.message, "invalid params");
    }

    #[tokio::test]
    async fn test_subscribe_to_task_streams_on_text_event_stream_response() {
        // A `text/event-stream` response is still handed to the SSE parser,
        // end to end through the real HTTP call, not just via the parser's
        // own unit tests.
        let status_update = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
            "task-1",
            "ctx-1",
            TaskStatus::new(TaskState::Working),
        ));
        let rpc_resp = JsonRpcResponse::success(
            JsonRpcId::Number(1),
            protojson_conv::to_value(&status_update).unwrap(),
        );
        let sse_body = format!("data: {}\n\n", serde_json::to_string(&rpc_resp).unwrap());
        let endpoint = spawn_jsonrpc_sse_server(sse_body, ResponseId::EchoRequest).await;
        let transport =
            JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);

        let req = SubscribeToTaskRequest::new("task-1");

        let mut stream = transport
            .subscribe_to_task(&ServiceParams::new(), &req)
            .await
            .unwrap();

        let item = stream.next().await.unwrap().unwrap();
        assert!(matches!(item, StreamResponse::StatusUpdate(_)));
    }

    #[tokio::test]
    async fn test_subscribe_to_task_surfaces_jsonrpc_error_on_plain_json_response() {
        // A JSON-RPC error answering a streaming call arrives as a plain
        // `application/json` body (HTTP 200), not as an SSE `data:` frame.
        // Regression test for https://github.com/a2aproject/a2a-rs/issues/134.
        let response = json!({
            "jsonrpc": "2.0",
            "id": "1",
            "error": {
                "code": error_code::TASK_NOT_FOUND,
                "message": "task already terminal",
                "data": null
            }
        })
        .to_string();
        let (endpoint, _request_rx) = spawn_jsonrpc_server(response, ResponseId::EchoRequest).await;
        let transport =
            JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);

        let req = SubscribeToTaskRequest::new("task-1");

        let error = match transport
            .subscribe_to_task(&ServiceParams::new(), &req)
            .await
        {
            Err(e) => e,
            Ok(_) => panic!("expected error, got a stream"),
        };

        assert_eq!(error.code, error_code::TASK_NOT_FOUND);
        assert_eq!(error.message, "task already terminal");
    }

    #[tokio::test]
    async fn test_subscribe_to_task_rejects_non_streaming_success_result() {
        // A plain `application/json` body with a `result` (no `error`) is not
        // a valid answer to a streaming call, but it is not an SSE stream
        // either — surface it as an error instead of silently yielding an
        // empty stream.
        let response = json!({
            "jsonrpc": "2.0",
            "id": "1",
            "result": {}
        })
        .to_string();
        let (endpoint, _request_rx) = spawn_jsonrpc_server(response, ResponseId::EchoRequest).await;
        let transport =
            JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);

        let req = SubscribeToTaskRequest::new("task-1");

        let error = match transport
            .subscribe_to_task(&ServiceParams::new(), &req)
            .await
        {
            Err(e) => e,
            Ok(_) => panic!("expected error, got a stream"),
        };

        assert_eq!(error.code, error_code::INTERNAL_ERROR);
        assert_eq!(
            error.message,
            "expected streaming response but got non-streaming JSON-RPC result"
        );
    }

    #[tokio::test]
    async fn test_subscribe_to_task_surfaces_unparseable_non_streaming_body() {
        // A non-SSE body that isn't valid JSON-RPC either (e.g. a raw error
        // page from a proxy) should surface as an error, not an empty stream.
        let (endpoint, _request_rx) =
            spawn_jsonrpc_server("not json".into(), ResponseId::AsProvided).await;
        let transport =
            JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);

        let req = SubscribeToTaskRequest::new("task-1");

        let error = match transport
            .subscribe_to_task(&ServiceParams::new(), &req)
            .await
        {
            Err(e) => e,
            Ok(_) => panic!("expected error, got a stream"),
        };

        assert_eq!(error.code, error_code::INTERNAL_ERROR);
        assert!(error.message.contains("failed to parse JSON-RPC response"));
    }

    #[tokio::test]
    async fn test_http_error_without_jsonrpc_body_reports_the_status() {
        let endpoint = spawn_http_error_server("429 Too Many Requests", "budget exceeded").await;
        let transport =
            JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);

        let error = transport
            .get_task(&ServiceParams::new(), &GetTaskRequest::new("task-1"))
            .await
            .unwrap_err();

        assert_eq!(error.code, error_code::INTERNAL_ERROR);
        assert_eq!(error.message, "HTTP 429 Too Many Requests: budget exceeded");
    }

    #[tokio::test]
    async fn test_streaming_http_error_reports_the_status_not_an_empty_stream() {
        // No content type, so the status is the only thing marking it as no stream.
        let endpoint = spawn_http_error_server("401 Unauthorized", "").await;
        let transport =
            JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);

        let req = SubscribeToTaskRequest::new("task-1");
        let error = transport
            .subscribe_to_task(&ServiceParams::new(), &req)
            .await
            .err()
            .expect("expected error, got a stream");

        assert_eq!(error.message, "HTTP 401 Unauthorized: ");
    }

    #[tokio::test]
    async fn test_create_push_config_rejects_missing_result() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": "1"
        })
        .to_string();
        let (endpoint, _request_rx) = spawn_jsonrpc_server(response, ResponseId::EchoRequest).await;
        let transport =
            JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);

        let error = transport
            .create_push_config(&ServiceParams::new(), &sample_create_push_config_request())
            .await
            .unwrap_err();

        assert_eq!(error.code, error_code::INTERNAL_ERROR);
        assert_eq!(error.message, "JSON-RPC response missing result");
    }

    #[tokio::test]
    async fn test_get_push_config_uses_protojson_request_path() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": "1",
            "result": {
                "taskId": "task-1",
                "url": "https://example.invalid/webhook",
                "id": "cfg-1",
                "token": "secret-token",
                "tenant": "tenant-1"
            }
        })
        .to_string();
        let (endpoint, request_rx) = spawn_jsonrpc_server(response, ResponseId::EchoRequest).await;
        let transport =
            JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);

        let result = transport
            .get_push_config(
                &ServiceParams::new(),
                &GetTaskPushNotificationConfigRequest::new("task-1", "cfg-1")
                    .with_tenant("tenant-1"),
            )
            .await
            .unwrap();

        assert_eq!(result.task_id, "task-1");
        assert_eq!(result.id.as_deref(), Some("cfg-1"));

        let request = request_rx.await.unwrap();
        let body = request.split("\r\n\r\n").nth(1).unwrap();
        let payload: Value = serde_json::from_str(body).unwrap();
        assert_eq!(payload["method"], methods::GET_PUSH_CONFIG);
        assert_eq!(
            payload["params"],
            json!({
                "taskId": "task-1",
                "id": "cfg-1",
                "tenant": "tenant-1"
            })
        );
    }

    #[cfg(any(feature = "rustls-tls", feature = "native-tls"))]
    #[test]
    fn test_with_root_certificates_pem_valid() {
        let pem = crate::test_utils::rcgen_self_signed_ca_pem();
        let f = JsonRpcTransportFactory::with_root_certificates_pem(&pem).unwrap();
        assert_eq!(f.protocol(), TRANSPORT_PROTOCOL_JSONRPC);
    }

    #[cfg(any(feature = "rustls-tls", feature = "native-tls"))]
    #[tokio::test]
    async fn test_with_root_certificates_pem_factory_create() {
        let pem = crate::test_utils::rcgen_self_signed_ca_pem();
        let f = JsonRpcTransportFactory::with_root_certificates_pem(&pem).unwrap();
        let card = AgentCard::new("Test", "Test", "1.0")
            .with_default_input_modes(vec!["text/plain".into()])
            .with_default_output_modes(vec!["text/plain".into()]);
        let iface = AgentInterface::new("https://localhost:3443/jsonrpc", "JSONRPC");
        let transport = f.create(&card, &iface).await.unwrap();
        transport.destroy().await.unwrap();
    }

    #[test]
    fn test_parse_jsonrpc_error_no_data() {
        let err = JsonRpcError::new(error_code::TASK_NOT_FOUND, "task not found");
        let a2a_err = parse_jsonrpc_error(err);
        assert_eq!(a2a_err.code, error_code::TASK_NOT_FOUND);
        assert_eq!(a2a_err.message, "task not found");
        assert!(a2a_err.details.is_none());
    }

    #[test]
    fn test_parse_jsonrpc_error_non_array_data() {
        let err =
            JsonRpcError::new(error_code::INTERNAL_ERROR, "err").with_data(json!("just a string"));
        let a2a_err = parse_jsonrpc_error(err);
        assert_eq!(a2a_err.code, error_code::INTERNAL_ERROR);
        assert!(a2a_err.details.is_none());
    }

    #[test]
    fn test_parse_jsonrpc_error_with_error_info() {
        let err =
            JsonRpcError::new(error_code::INTERNAL_ERROR, "task not found: t1").with_data(json!([
                {
                    "@type": errordetails::ERROR_INFO_TYPE,
                    "reason": "TASK_NOT_FOUND",
                    "domain": errordetails::PROTOCOL_DOMAIN,
                    "metadata": {"taskId": "t1"}
                }
            ]));
        let a2a_err = parse_jsonrpc_error(err);
        assert_eq!(a2a_err.code, error_code::TASK_NOT_FOUND);
        assert_eq!(a2a_err.message, "task not found: t1");
        let details = a2a_err.details.unwrap();
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].type_url, errordetails::ERROR_INFO_TYPE);
    }

    #[test]
    fn test_parse_jsonrpc_error_with_bad_request() {
        let err =
            JsonRpcError::new(error_code::INTERNAL_ERROR, "invalid params").with_data(json!([
                {
                    "@type": errordetails::BAD_REQUEST_TYPE,
                    "fieldViolations": [
                        {"field": "message.parts", "description": "required"},
                        {"field": "message.role", "description": "must be user or agent"}
                    ]
                }
            ]));
        let a2a_err = parse_jsonrpc_error(err);
        assert_eq!(a2a_err.code, error_code::INVALID_PARAMS);
        assert!(a2a_err.message.contains("message.parts: required"));
        assert!(
            a2a_err
                .message
                .contains("message.role: must be user or agent")
        );
    }

    #[test]
    fn test_parse_jsonrpc_error_bad_request_does_not_override_explicit_code() {
        let err = JsonRpcError::new(error_code::PARSE_ERROR, "parse error").with_data(json!([
            {
                "@type": errordetails::BAD_REQUEST_TYPE,
                "fieldViolations": [
                    {"field": "body", "description": "invalid json"}
                ]
            }
        ]));
        let a2a_err = parse_jsonrpc_error(err);
        // BadRequest only overrides INTERNAL_ERROR, not other codes
        assert_eq!(a2a_err.code, error_code::PARSE_ERROR);
    }

    #[test]
    fn test_parse_jsonrpc_error_error_info_overrides_bad_request_code() {
        let err = JsonRpcError::new(error_code::INTERNAL_ERROR, "bad params").with_data(json!([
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
        ]));
        let a2a_err = parse_jsonrpc_error(err);
        // ErrorInfo reason takes precedence
        assert_eq!(a2a_err.code, error_code::INVALID_PARAMS);
        assert!(a2a_err.message.contains("task.id: required"));
    }

    #[test]
    fn test_parse_jsonrpc_error_ignores_non_protocol_domain() {
        let err = JsonRpcError::new(error_code::INTERNAL_ERROR, "err").with_data(json!([
            {
                "@type": errordetails::ERROR_INFO_TYPE,
                "reason": "TASK_NOT_FOUND",
                "domain": "other.domain.com",
                "metadata": {}
            }
        ]));
        let a2a_err = parse_jsonrpc_error(err);
        // Should not override code since domain doesn't match
        assert_eq!(a2a_err.code, error_code::INTERNAL_ERROR);
    }

    #[test]
    fn test_parse_jsonrpc_error_bad_request_empty_violations() {
        let err = JsonRpcError::new(error_code::INTERNAL_ERROR, "invalid").with_data(json!([
            {
                "@type": errordetails::BAD_REQUEST_TYPE,
                "fieldViolations": []
            }
        ]));
        let a2a_err = parse_jsonrpc_error(err);
        assert_eq!(a2a_err.code, error_code::INVALID_PARAMS);
        // Message should not be modified when violations are empty
        assert_eq!(a2a_err.message, "invalid");
    }

    // #197: bytes left in the buffer when the stream ends must be
    // interpreted, not dropped — a dropped tail turns a cut stream into an
    // empty, successfully-closed one.

    /// A server that answers a streaming call with a plain JSON-RPC error
    /// envelope and no SSE framing. `send_streaming_message` only routes
    /// away from the SSE parser when `Content-Type` says so, and a
    /// header-less response is deliberately assumed to be a stream — so
    /// this body arrives here and must still surface its error.
    #[tokio::test]
    async fn test_stream_tail_surfaces_a_plain_jsonrpc_error_envelope() {
        let body = serde_json::to_string(&JsonRpcResponse::error(
            JsonRpcId::Number(1),
            JsonRpcError::new(error_code::UNSUPPORTED_OPERATION, "streaming not supported"),
        ))
        .unwrap();

        let items: Vec<_> = parse_sse_stream(byte_stream(vec![body])).collect().await;

        assert_eq!(items.len(), 1, "expected one item, got {items:?}");
        let error = items.into_iter().next().unwrap().unwrap_err();
        assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
        assert_eq!(error.message, "streaming not supported");
    }

    /// The same envelope split across chunks: the tail is assembled before
    /// it is interpreted.
    #[tokio::test]
    async fn test_stream_tail_envelope_split_across_chunks() {
        let body = serde_json::to_string(&JsonRpcResponse::error(
            JsonRpcId::Number(1),
            JsonRpcError::new(error_code::TASK_NOT_FOUND, "task not found"),
        ))
        .unwrap();
        let (head, rest) = body.split_at(body.len() / 2);

        let items: Vec<_> = parse_sse_stream(byte_stream(vec![head.into(), rest.into()]))
            .collect()
            .await;

        assert_eq!(items.len(), 1, "expected one item, got {items:?}");
        assert_eq!(
            items.into_iter().next().unwrap().unwrap_err().code,
            error_code::TASK_NOT_FOUND
        );
    }

    /// A final SSE event the server never terminated with a blank line.
    /// This loses *data*, not just errors, and is why the tail is offered to
    /// the same callback the framed path uses.
    #[tokio::test]
    async fn test_stream_tail_delivers_an_unterminated_final_event() {
        let first = format!(
            "data: {}\n\n",
            serde_json::to_string(&JsonRpcResponse::success(
                JsonRpcId::Number(1),
                serde_json::json!({"task": {"id": "t-1", "contextId": "c-1",
                    "status": {"state": "TASK_STATE_WORKING"}}}),
            ))
            .unwrap()
        );
        // No trailing blank line: the connection closed mid-frame.
        let second = format!(
            "data: {}",
            serde_json::to_string(&JsonRpcResponse::success(
                JsonRpcId::Number(2),
                serde_json::json!({"task": {"id": "t-2", "contextId": "c-1",
                    "status": {"state": "TASK_STATE_COMPLETED"}}}),
            ))
            .unwrap()
        );

        let items: Vec<_> = parse_sse_stream(byte_stream(vec![first, second]))
            .collect()
            .await;

        assert_eq!(items.len(), 2, "the unterminated event must not be dropped");
        assert!(items.iter().all(Result::is_ok), "{items:?}");
    }

    /// The REST binding shares the parser but its events are bare
    /// `StreamResponse` JSON, so the tail has to go through *its* callback
    /// rather than a JSON-RPC envelope parse.
    #[tokio::test]
    async fn test_stream_tail_delivers_an_unterminated_final_event_rest() {
        let event = serde_json::json!({"task": {"id": "t-9", "contextId": "c-9",
            "status": {"state": "TASK_STATE_COMPLETED"}}});
        let body = format!("data: {}", serde_json::to_string(&event).unwrap());

        let items: Vec<_> = parse_sse_stream_rest(byte_stream(vec![body]))
            .collect()
            .await;

        assert_eq!(items.len(), 1, "expected one item, got {items:?}");
        assert!(items.into_iter().next().unwrap().is_ok());
    }

    /// Servers commonly leave a trailing newline after the last event. That
    /// is a clean end, not a cut stream.
    #[tokio::test]
    async fn test_stream_tail_whitespace_ends_cleanly() {
        let body = format!(
            "data: {}\n\n\n",
            serde_json::to_string(&JsonRpcResponse::success(
                JsonRpcId::Number(1),
                serde_json::json!({"task": {"id": "t-1", "contextId": "c-1",
                    "status": {"state": "TASK_STATE_COMPLETED"}}}),
            ))
            .unwrap()
        );

        let items: Vec<_> = parse_sse_stream(byte_stream(vec![body])).collect().await;

        assert_eq!(items.len(), 1, "trailing whitespace must not add an item");
        assert!(items.into_iter().next().unwrap().is_ok());
    }

    /// A tail that is neither an event nor an envelope means the connection
    /// was cut mid-message. Reporting it is the point: ending the stream
    /// silently is the one answer that is always wrong.
    #[tokio::test]
    async fn test_stream_tail_reports_an_unparseable_remainder() {
        let items: Vec<_> = parse_sse_stream(byte_stream(vec!["{\"partial\": ".into()]))
            .collect()
            .await;

        assert_eq!(items.len(), 1, "expected one item, got {items:?}");
        let error = items.into_iter().next().unwrap().unwrap_err();
        assert!(error.message.contains("cut"), "{}", error.message);
    }

    /// An empty stream is still a clean, empty stream.
    #[tokio::test]
    async fn test_stream_tail_empty_stream_yields_nothing() {
        let items: Vec<_> = parse_sse_stream(byte_stream(vec![])).collect().await;
        assert!(items.is_empty(), "{items:?}");
    }

    fn raw_byte_stream(
        chunks: Vec<Vec<u8>>,
    ) -> impl futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static {
        stream::iter(
            chunks
                .into_iter()
                .map(|c| Ok(bytes::Bytes::from(c)))
                .collect::<Vec<_>>(),
        )
    }

    /// A tail cut mid-UTF-8-sequence is reported rather than dropped. The
    /// framed path already reports a bad sequence inside an event; the tail
    /// must not be the quiet exception.
    #[tokio::test]
    async fn test_stream_tail_reports_invalid_utf8() {
        // 0xE2 0x82 starts a 3-byte sequence that never completes.
        let items: Vec<_> = parse_sse_stream(raw_byte_stream(vec![vec![0xE2, 0x82]]))
            .collect()
            .await;

        assert_eq!(items.len(), 1, "expected one item, got {items:?}");
        let error = items.into_iter().next().unwrap().unwrap_err();
        assert!(error.message.contains("UTF-8"), "{}", error.message);
    }

    /// A tail envelope carrying a *result* rather than an error is a normal
    /// event and is delivered as one.
    #[tokio::test]
    async fn test_stream_tail_delivers_an_envelope_result() {
        let body = serde_json::to_string(&JsonRpcResponse::success(
            JsonRpcId::Number(1),
            serde_json::json!({"task": {"id": "t-tail", "contextId": "c-1",
                "status": {"state": "TASK_STATE_COMPLETED"}}}),
        ))
        .unwrap();

        let items: Vec<_> = parse_sse_stream(byte_stream(vec![body])).collect().await;

        assert_eq!(items.len(), 1, "expected one item, got {items:?}");
        match items.into_iter().next().unwrap() {
            Ok(StreamResponse::Task(task)) => assert_eq!(task.id, "t-tail"),
            other => panic!("expected a Task event, got {other:?}"),
        }
    }

    /// A tail envelope whose `result` is well-formed JSON but not a
    /// `StreamResponse` is reported, not silently dropped.
    #[tokio::test]
    async fn test_stream_tail_reports_an_unconvertible_envelope_result() {
        let body = serde_json::to_string(&JsonRpcResponse::success(
            JsonRpcId::Number(1),
            serde_json::json!({"task": true}),
        ))
        .unwrap();

        let items: Vec<_> = parse_sse_stream(byte_stream(vec![body])).collect().await;

        assert_eq!(items.len(), 1, "expected one item, got {items:?}");
        let error = items.into_iter().next().unwrap().unwrap_err();
        assert!(error.message.contains("end of stream"), "{}", error.message);
    }

    /// A status update and a completed task as ProtoJSON, for the skip tests.
    fn known_stream_events() -> (Value, Value) {
        let working = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
            "t1",
            "c1",
            TaskStatus::new(TaskState::Working),
        ));
        let completed =
            StreamResponse::Task(Task::new("t1", "c1", TaskStatus::new(TaskState::Completed)));
        (
            protojson_conv::to_value(&working).unwrap(),
            protojson_conv::to_value(&completed).unwrap(),
        )
    }

    /// One SSE body carrying `payloads`, wrapped in JSON-RPC envelopes or not.
    fn sse_body(payloads: &[Value], jsonrpc: bool) -> String {
        payloads
            .iter()
            .map(|payload| {
                let value = if jsonrpc {
                    serde_json::to_value(JsonRpcResponse::success(
                        JsonRpcId::Number(1),
                        payload.clone(),
                    ))
                    .unwrap()
                } else {
                    payload.clone()
                };
                format!("data: {value}\n\n")
            })
            .collect()
    }

    /// Spec §3.2.3: a payload kind from a later version is skipped, and the
    /// events around it still arrive in order, on both HTTP bindings.
    #[tokio::test]
    async fn test_sse_streams_skip_an_unknown_payload_between_known_events() {
        let (working, completed) = known_stream_events();
        let unknown = json!({"futureEvent": {"taskId": "t1", "note": {"nested": [1, 2]}}});
        for jsonrpc in [true, false] {
            let body = sse_body(
                &[working.clone(), unknown.clone(), completed.clone()],
                jsonrpc,
            );
            let bytes = byte_stream(vec![body]);
            let items: Vec<_> = if jsonrpc {
                parse_sse_stream(bytes)
            } else {
                parse_sse_stream_rest(bytes)
            }
            .collect()
            .await;
            assert_eq!(items.len(), 2, "jsonrpc={jsonrpc}: {items:?}");
            assert!(
                matches!(&items[0], Ok(StreamResponse::StatusUpdate(_))),
                "{items:?}"
            );
            assert!(
                matches!(&items[1], Ok(StreamResponse::Task(task)) if task.status.state == TaskState::Completed),
                "{items:?}"
            );
        }
    }

    /// An unknown payload kind in an unterminated final event, or in a plain
    /// JSON-RPC envelope at the end of the stream, is skipped too.
    #[tokio::test]
    async fn test_stream_tail_skips_an_unknown_payload() {
        let unknown = json!({"futureEvent": {"taskId": "t1"}});
        let envelope = serde_json::to_string(&JsonRpcResponse::success(
            JsonRpcId::Number(1),
            unknown.clone(),
        ))
        .unwrap();
        for body in [envelope.clone(), format!("data: {envelope}")] {
            let items: Vec<_> = parse_sse_stream(byte_stream(vec![body.clone()]))
                .collect()
                .await;
            assert!(items.is_empty(), "{body}: {items:?}");
        }
        let items: Vec<_> = parse_sse_stream_rest(byte_stream(vec![format!("data: {unknown}")]))
            .collect()
            .await;
        assert!(items.is_empty(), "{items:?}");
    }

    /// Not every payload that fails to decode is an unknown kind: an empty
    /// event, a known kind set to null, and a 0.3-style event stay errors.
    #[tokio::test]
    async fn test_sse_streams_report_empty_null_and_legacy_payloads() {
        for payload in [
            json!({}),
            json!({"task": null}),
            json!({"statusUpdate": null, "futureEvent": {}}),
            json!({"kind": "status-update", "taskId": "t1", "status": {}}),
        ] {
            for jsonrpc in [true, false] {
                let bytes = byte_stream(vec![sse_body(std::slice::from_ref(&payload), jsonrpc)]);
                let items: Vec<_> = if jsonrpc {
                    parse_sse_stream(bytes)
                } else {
                    parse_sse_stream_rest(bytes)
                }
                .collect()
                .await;
                assert!(
                    matches!(items.as_slice(), [Err(error)] if error.message.contains("SSE parse error")),
                    "{payload} jsonrpc={jsonrpc}: {items:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_transport_rejects_mismatched_response_id() {
        let response =
            json!({"jsonrpc":"2.0", "id":"another-request", "result": {"ok":true}}).to_string();
        let (endpoint, request_rx) = spawn_jsonrpc_server(response, ResponseId::AsProvided).await;
        let transport =
            JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);
        let result = transport
            .call_value_with_payload(&ServiceParams::new(), "GetTask", json!({}))
            .await;
        let request = request_rx.await.unwrap();
        assert!(request.contains("GetTask"));
        assert_eq!(result.unwrap_err().code, error_code::INVALID_AGENT_RESPONSE);
    }

    #[tokio::test]
    async fn test_transport_rejects_wrong_id_errors_and_null_id_results() {
        for response in [
            json!({"jsonrpc":"2.0", "id":"another-request", "error":{"code":-32001,"message":"not found"}}),
            json!({"jsonrpc":"2.0", "id":null, "result": {"ok":true}}),
        ] {
            let (endpoint, _request_rx) =
                spawn_jsonrpc_server(response.to_string(), ResponseId::AsProvided).await;
            let transport =
                JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);
            let error = transport
                .call_value_with_payload(&ServiceParams::new(), "GetTask", json!({}))
                .await
                .unwrap_err();
            assert_eq!(error.code, error_code::INVALID_AGENT_RESPONSE);
        }
    }

    #[tokio::test]
    async fn test_transport_accepts_null_id_error() {
        let response =
            json!({"jsonrpc":"2.0", "id":null, "error":{"code":-32001,"message":"not found"}});
        let (endpoint, _request_rx) =
            spawn_jsonrpc_server(response.to_string(), ResponseId::AsProvided).await;
        let transport =
            JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);
        let error = transport
            .call_value_with_payload(&ServiceParams::new(), "GetTask", json!({}))
            .await
            .unwrap_err();
        assert_eq!(error.code, -32001);
    }

    #[tokio::test]
    async fn test_stream_preflight_and_delete_reject_wrong_ids() {
        let response = json!({"jsonrpc":"2.0", "id":"another-request", "error":{"code":-32001,"message":"not found"}}).to_string();
        let (endpoint, _request_rx) =
            spawn_jsonrpc_server(response.clone(), ResponseId::AsProvided).await;
        let transport =
            JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);
        let request = SubscribeToTaskRequest::new("t");
        let error = match transport
            .subscribe_to_task(&ServiceParams::new(), &request)
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("unexpected stream"),
        };
        assert_eq!(error.code, error_code::INVALID_AGENT_RESPONSE);

        let (endpoint, _request_rx) = spawn_jsonrpc_server(response, ResponseId::AsProvided).await;
        let transport =
            JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);
        let request = DeleteTaskPushNotificationConfigRequest::new("t", "cfg");
        let error = transport
            .delete_push_config(&ServiceParams::new(), &request)
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::INVALID_AGENT_RESPONSE);
    }

    #[tokio::test]
    async fn test_transport_stream_rejects_mismatched_event_id() {
        let event = json!({"jsonrpc":"2.0", "id":"another-request", "error":{"code":-32001,"message":"not found"}});
        let endpoint =
            spawn_jsonrpc_sse_server(format!("data: {event}\n\n"), ResponseId::AsProvided).await;
        let transport =
            JsonRpcTransport::new(crate::default_reqwest_client(None).unwrap(), endpoint);
        let request = SubscribeToTaskRequest::new("t");
        let mut stream = transport
            .subscribe_to_task(&ServiceParams::new(), &request)
            .await
            .unwrap();
        assert_eq!(
            stream.next().await.unwrap().unwrap_err().code,
            error_code::INVALID_AGENT_RESPONSE
        );
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn test_stream_rejects_mismatched_id_in_event_and_plain_tail() {
        for prefix in ["data: ", ""] {
            let body = format!(
                "{prefix}{{\"jsonrpc\":\"2.0\",\"id\":\"another-request\",\"error\":{{\"code\":-32001,\"message\":\"not found\"}}}}{}",
                if prefix.is_empty() { "" } else { "\n\n" }
            );
            let mut stream = parse_sse_stream_with_id(
                byte_stream(vec![body]),
                Some(JsonRpcId::String("expected".into())),
            );
            let error = stream.next().await.unwrap().unwrap_err();
            assert_eq!(error.code, error_code::INVALID_AGENT_RESPONSE);
        }
    }

    #[tokio::test]
    async fn test_stream_rejects_missing_id_jsonrpc_envelope() {
        let body = "data: {\"jsonrpc\":\"2.0\",\"result\":{}}\n\n".to_owned();
        let mut stream = parse_sse_stream_with_id(
            byte_stream(vec![body]),
            Some(JsonRpcId::String("expected".into())),
        );
        assert!(stream.next().await.unwrap().is_err());
    }

    #[tokio::test]
    async fn test_stream_rejects_malformed_envelope_with_direct_event_fields() {
        for id in [None, Some(json!({"invalid":"id"}))] {
            let mut body = json!({"jsonrpc":"2.0", "task":{"id":"t","contextId":"c","status":{"state":"TASK_STATE_WORKING"}}});
            if let Some(id) = id {
                body["id"] = id;
            }
            let framed = format!("data: {body}\n\n");
            let mut stream = parse_sse_stream_with_id(
                byte_stream(vec![framed]),
                Some(JsonRpcId::String("expected".into())),
            );
            let error = stream.next().await.unwrap().unwrap_err();
            assert_eq!(error.code, error_code::INVALID_AGENT_RESPONSE);
        }
    }

    #[tokio::test]
    async fn test_stream_stops_after_id_mismatch() {
        let wrong =
            json!({"jsonrpc":"2.0", "id":"wrong", "error":{"code":-32001,"message":"not found"}});
        let valid = json!({"jsonrpc":"2.0", "id":"expected", "result":{"task":{"id":"t","contextId":"c","status":{"state":"TASK_STATE_WORKING"}}}});
        let mut stream = parse_sse_stream_with_id(
            byte_stream(vec![format!("data: {wrong}\n\ndata: {valid}\n\n")]),
            Some(JsonRpcId::String("expected".into())),
        );
        assert_eq!(
            stream.next().await.unwrap().unwrap_err().code,
            error_code::INVALID_AGENT_RESPONSE
        );
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn server_invalid_agent_response_does_not_masquerade_as_id_mismatch() {
        let server_error = json!({"jsonrpc":"2.0", "id":"expected", "error":{"code":error_code::INVALID_AGENT_RESPONSE,"message":"executor error"}});
        let valid = json!({"jsonrpc":"2.0", "id":"expected", "result":{"task":{"id":"t","contextId":"c","status":{"state":"TASK_STATE_WORKING"}}}});
        let mut stream = parse_sse_stream_with_id(
            byte_stream(vec![format!("data: {server_error}\n\ndata: {valid}\n\n")]),
            Some(JsonRpcId::String("expected".into())),
        );
        let error = stream.next().await.unwrap().unwrap_err();
        assert_eq!(error.code, error_code::INVALID_AGENT_RESPONSE);
        assert_eq!(error.message, "executor error");
        assert!(matches!(
            stream.next().await,
            Some(Ok(StreamResponse::Task(_)))
        ));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn test_stream_drops_source_immediately_after_id_mismatch() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        struct DropStream {
            dropped: Arc<AtomicBool>,
            sent: bool,
        }
        impl futures::Stream for DropStream {
            type Item = Result<bytes::Bytes, reqwest::Error>;
            fn poll_next(
                mut self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Self::Item>> {
                if self.sent {
                    return std::task::Poll::Pending;
                }
                self.sent = true;
                std::task::Poll::Ready(Some(Ok(bytes::Bytes::from_static(b"data: {\"jsonrpc\":\"2.0\",\"id\":\"wrong\",\"error\":{\"code\":-32001,\"message\":\"not found\"}}\n\n"))))
            }
        }
        impl Drop for DropStream {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let mut stream = parse_sse_stream_with_id(
            DropStream {
                dropped: dropped.clone(),
                sent: false,
            },
            Some(JsonRpcId::String("expected".into())),
        );
        assert_eq!(
            stream.next().await.unwrap().unwrap_err().code,
            error_code::INVALID_AGENT_RESPONSE
        );
        assert!(
            dropped.load(Ordering::SeqCst),
            "source was retained after returning the error"
        );
    }

    /// An envelope with neither result nor error is not a usable event, so
    /// it falls through to the cut-stream report rather than ending quietly.
    #[tokio::test]
    async fn test_stream_tail_empty_envelope_is_reported() {
        let items: Vec<_> =
            parse_sse_stream(byte_stream(vec![r#"{"jsonrpc":"2.0","id":1}"#.into()]))
                .collect()
                .await;

        assert_eq!(items.len(), 1, "expected one item, got {items:?}");
        assert!(items.into_iter().next().unwrap().is_err());
    }

    /// What a server answers a call that opens a downlink with, in the place
    /// of a stream, is the `StreamResponse` it is: the `StreamError` that
    /// rejects the request reaches the caller as itself.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn a_live_call_answered_with_a_result_is_a_downlink_of_one_event() {
        let first = SendMessageRequest::from_artifact_updates(vec![]);
        let first = StreamRequest::new(StreamRequestPayload::Request(first));
        let downlink = |result: Value| {
            let response = json!({"jsonrpc": "2.0", "id": "1", "result": result}).to_string();
            let first = first.clone();
            async move {
                let (endpoint, _request) =
                    spawn_jsonrpc_server(response, ResponseId::EchoRequest).await;
                let client = crate::default_reqwest_client(None).unwrap();
                let transport = JsonRpcTransport::new(client, endpoint);
                transport.downlink(&ServiceParams::new(), &first).await
            }
        };

        let rejection = json!({"error": {"code": "INVALID_ARGUMENT", "message": "no task"}});
        let mut events = downlink(rejection).await.unwrap();
        let rejected = events.next().await.unwrap().unwrap();
        let expected = StreamError::new("INVALID_ARGUMENT").with_message("no task");
        assert_eq!(rejected, StreamResponse::Error(expected));
        assert!(events.next().await.is_none());

        // A kind of answer this client does not know is skipped.
        let mut events = downlink(json!({"later": {}})).await.unwrap();
        assert!(events.next().await.is_none());
    }
}
