// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use std::sync::Arc;

use a2a::*;
use a2a_pb::protojson_conv::{self, ProtoJsonPayload, ProtoJsonPayloadError};
use axum::{
    Json,
    body::Bytes,
    extract::{
        Extension, OriginalUri, Path, Query, Request, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use futures::{StreamExt, stream::BoxStream};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

use crate::handler::{LiveCall, RequestHandler, serve_call, unrecognised};
use crate::middleware::{
    CallContext, add_query_version, extract_service_params, negotiate_version,
};
use crate::sse;

const REST_SEND_MESSAGE_PATH: &str = "/message:send";
const REST_SEND_MESSAGE_LEGACY_PATH: &str = "/message/send";
const REST_STREAM_MESSAGE_PATH: &str = "/message:stream";
const REST_STREAM_MESSAGE_LEGACY_PATH: &str = "/message/stream";
const REST_LIVE_MESSAGE_PATH: &str = "/message:live";
const REST_EXTENDED_AGENT_CARD_PATH: &str = "/extendedAgentCard";
const REST_EXTENDED_AGENT_CARD_LEGACY_PATH: &str = "/agent-card/extended";
const REST_PUSH_CONFIGS_PATH: &str = "/tasks/{id}/pushNotificationConfigs";
const REST_PUSH_CONFIGS_LEGACY_PATH: &str = "/tasks/{id}/push-configs";
const REST_PUSH_CONFIG_PATH: &str = "/tasks/{id}/pushNotificationConfigs/{config_id}";
const REST_PUSH_CONFIG_LEGACY_PATH: &str = "/tasks/{id}/push-configs/{config_id}";
#[derive(Serialize)]
struct RestErrorEnvelope {
    error: RestErrorStatus,
}

#[derive(Serialize)]
struct RestErrorStatus {
    code: u16,
    status: &'static str,
    message: String,
    details: Vec<TypedDetail>,
}

/// Shared state for REST handlers.
pub struct RestState<H: RequestHandler> {
    pub handler: Arc<H>,
}

impl<H: RequestHandler> Clone for RestState<H> {
    fn clone(&self) -> Self {
        RestState {
            handler: self.handler.clone(),
        }
    }
}

/// Create an axum router for the REST/HTTP+JSON protocol binding.
///
/// Every method is served on its plain path and, as the proto's
/// `additional_bindings` require, under `/{tenant}` as well. The tenant
/// routes are always on and answer for any tenant string: the path tenant
/// only reaches the request as `tenant`. The default stack
/// (`DefaultRequestHandler`, `InMemoryTaskStore`) does not isolate tenants,
/// so `GET /acme/tasks/t1` and `GET /other/tasks/t1` return the same task
/// unless the executor or the task store separates them; isolation is the
/// application's job. A gateway rule written for `/tasks/**` also has to
/// match `/{tenant}/tasks/**`.
pub fn rest_router<H: RequestHandler>(handler: Arc<H>) -> axum::Router {
    let state = RestState { handler };
    let negotiate =
        axum::middleware::from_fn_with_state(state.clone(), negotiate_rest_version::<H>);
    axum::Router::new()
        .route(
            REST_SEND_MESSAGE_PATH,
            axum::routing::post(handle_send_message::<H>),
        )
        .route(
            REST_SEND_MESSAGE_LEGACY_PATH,
            axum::routing::post(handle_send_message::<H>),
        )
        .route(
            REST_STREAM_MESSAGE_PATH,
            axum::routing::post(handle_stream_message::<H>),
        )
        .route(
            REST_STREAM_MESSAGE_LEGACY_PATH,
            axum::routing::post(handle_stream_message::<H>),
        )
        .route(
            REST_LIVE_MESSAGE_PATH,
            axum::routing::post(handle_live_message::<H>),
        )
        .route(
            "/tasks/{id}",
            axum::routing::get(handle_get_task_or_subscribe::<H>)
                .post(handle_post_task_action::<H>),
        )
        .route("/tasks", axum::routing::get(handle_list_tasks::<H>))
        .route(
            "/tasks/{id}/cancel",
            axum::routing::post(handle_cancel_task_legacy::<H>),
        )
        .route(
            "/tasks/{id}/subscribe",
            axum::routing::get(handle_subscribe_to_task_legacy::<H>)
                .post(handle_subscribe_to_task_legacy::<H>),
        )
        .route(
            REST_PUSH_CONFIGS_PATH,
            axum::routing::post(handle_create_push_config::<H>).get(handle_list_push_configs::<H>),
        )
        .route(
            REST_PUSH_CONFIGS_LEGACY_PATH,
            axum::routing::post(handle_create_push_config::<H>).get(handle_list_push_configs::<H>),
        )
        .route(
            REST_PUSH_CONFIG_PATH,
            axum::routing::get(handle_get_push_config::<H>).delete(handle_delete_push_config::<H>),
        )
        .route(
            REST_PUSH_CONFIG_LEGACY_PATH,
            axum::routing::get(handle_get_push_config::<H>).delete(handle_delete_push_config::<H>),
        )
        .route(
            REST_EXTENDED_AGENT_CARD_PATH,
            axum::routing::get(handle_get_extended_agent_card::<H>),
        )
        .route(
            REST_EXTENDED_AGENT_CARD_LEGACY_PATH,
            axum::routing::get(handle_get_extended_agent_card::<H>),
        )
        // The proto's `additional_bindings`: every method again under `/{tenant}`.
        .route(
            "/{tenant}/message:send",
            axum::routing::post(handle_send_message::<H>),
        )
        .route(
            "/{tenant}/message:stream",
            axum::routing::post(handle_stream_message::<H>),
        )
        .route(
            "/{tenant}/message:live",
            axum::routing::post(handle_live_message::<H>),
        )
        // The proto binds `:subscribe` to GET only; POST `:subscribe` is the
        // legacy alias of the plain route, kept here too because
        // `handle_post_task_action` serves `:cancel` and `:subscribe` alike.
        .route(
            "/{tenant}/tasks/{id}",
            axum::routing::get(handle_get_task_or_subscribe::<H>)
                .post(handle_post_task_action::<H>),
        )
        .route(
            "/{tenant}/tasks",
            axum::routing::get(handle_list_tasks::<H>),
        )
        .route(
            "/{tenant}/tasks/{id}/pushNotificationConfigs",
            axum::routing::post(handle_create_push_config::<H>).get(handle_list_push_configs::<H>),
        )
        .route(
            "/{tenant}/tasks/{id}/pushNotificationConfigs/{config_id}",
            axum::routing::get(handle_get_push_config::<H>).delete(handle_delete_push_config::<H>),
        )
        .route(
            "/{tenant}/extendedAgentCard",
            axum::routing::get(handle_get_extended_agent_card::<H>),
        )
        .route_layer(negotiate)
        .layer(axum::extract::DefaultBodyLimit::max(
            crate::jsonrpc::MAX_REQUEST_BODY_BYTES,
        ))
        .with_state(state)
}

/// §3.6.2 for every REST operation, ahead of any handler. The handlers read
/// the [`CallContext`] this leaves in the request extensions, so a version
/// given in the query string reaches them too.
async fn negotiate_rest_version<H: RequestHandler>(
    State(state): State<RestState<H>>,
    mut request: Request,
    next: Next,
) -> Response {
    let mut params = extract_service_params(request.headers());
    add_query_version(&mut params, request.uri());
    match negotiate_version(&params, state.handler.supported_versions()) {
        Ok(version) => {
            let ctx = CallContext::new("", params).with_version(version);
            request.extensions_mut().insert(ctx);
            next.run(request).await
        }
        Err(error) => rest_error_response(error),
    }
}

/// The path of a task route; `tenant` is set on its `/{tenant}/…` binding.
#[derive(Deserialize)]
struct TaskPath {
    tenant: Option<String>,
    id: String,
}

/// Recognize only a literal separator in the raw URI, then strip the action
/// from the already-decoded task ID. Encoded colons remain part of the ID.
fn task_id_for_action<'a>(
    uri: &axum::http::Uri,
    decoded_id: &'a str,
    action: &str,
) -> Option<&'a str> {
    let actual_action = uri
        .path()
        .rsplit('/')
        .next()
        .and_then(|segment| segment.rsplit_once(':'))
        .and_then(|(_, action)| percent_decode_str(action).decode_utf8().ok())?;
    if actual_action != action {
        return None;
    }
    decoded_id.strip_suffix(action)?.strip_suffix(':')
}

/// The path of a push-config route; `tenant` is set on its `/{tenant}/…` binding.
#[derive(Deserialize)]
struct PushConfigPath {
    tenant: Option<String>,
    id: String,
    config_id: String,
}

/// The tenant of a request whose body may name one. `body: "*"` maps the
/// fields the path did not capture, so a body tenant next to a path tenant
/// is a conflict unless it is the same value, which the reference clients
/// send; the plain binding takes the body's.
fn reconcile_tenant(
    path: Option<String>,
    body: Option<String>,
) -> Result<Option<String>, Box<axum::response::Response>> {
    match (path, body) {
        (Some(path), Some(body)) if path != body => {
            let violation = FieldViolation::new(
                "tenant".to_string(),
                format!(
                    "tenant in the body ({body}) does not match the tenant in the path ({path})"
                ),
            );
            Err(Box::new(rest_error_response(
                A2AError::invalid_params("invalid request body")
                    .with_details(vec![TypedDetail::bad_request(vec![violation])]),
            )))
        }
        (Some(path), _) => Ok(Some(path)),
        (None, body) => Ok(body),
    }
}

async fn handle_send_message<H: RequestHandler>(
    State(state): State<RestState<H>>,
    // `None` on the plain binding, which has no path parameter; a tenant that
    // fails to decode is a 400 before the handler, as on the task routes.
    tenant: Option<Path<String>>,
    Extension(mut ctx): Extension<CallContext>,
    body: Result<Json<Value>, JsonRejection>,
) -> impl IntoResponse {
    let tenant = tenant.map(|Path(tenant)| tenant);
    let Json(raw_req) = match body {
        Ok(body) => body,
        Err(rejection) => return json_rejection_response(rejection),
    };
    let mut req = match protojson_conv::from_value::<SendMessageRequest>(raw_req) {
        Ok(req) => req,
        Err(e) => return protojson_error_response(e),
    };
    req.tenant = match reconcile_tenant(tenant, req.tenant.take()) {
        Ok(tenant) => tenant,
        Err(response) => return *response,
    };
    ctx.method = methods::SEND_MESSAGE.to_owned();
    match state.handler.send_message(&ctx, req).await {
        Ok(resp) => protojson_json_response(&resp),
        Err(e) => rest_error_response(e),
    }
}

async fn handle_stream_message<H: RequestHandler>(
    State(state): State<RestState<H>>,
    tenant: Option<Path<String>>,
    Extension(mut ctx): Extension<CallContext>,
    body: Result<Json<Value>, JsonRejection>,
) -> impl IntoResponse {
    let tenant = tenant.map(|Path(tenant)| tenant);
    let Json(raw_req) = match body {
        Ok(body) => body,
        Err(rejection) => return json_rejection_response(rejection),
    };
    let mut req = match protojson_conv::from_value::<SendMessageRequest>(raw_req) {
        Ok(req) => req,
        Err(e) => return protojson_error_response(e),
    };
    req.tenant = match reconcile_tenant(tenant, req.tenant.take()) {
        Ok(tenant) => tenant,
        Err(response) => return *response,
    };
    ctx.method = methods::SEND_STREAMING_MESSAGE.to_owned();
    match state.handler.send_streaming_message(&ctx, req).await {
        Ok(stream) => rest_sse(protojson_stream(stream)),
        Err(e) => rest_error_response(e),
    }
}

/// `POST /message:live` (§11.7): the call's payload decides whether it is
/// answered with an event stream or with one `StreamResponse`.
async fn handle_live_message<H: RequestHandler>(
    State(state): State<RestState<H>>,
    tenant: Option<Path<String>>,
    Extension(mut ctx): Extension<CallContext>,
    body: Result<Json<Value>, JsonRejection>,
) -> impl IntoResponse {
    let tenant = tenant.map(|Path(tenant)| tenant);
    let Json(raw_req) = match body {
        Ok(body) => body,
        Err(rejection) => return json_rejection_response(rejection),
    };
    let mut first = match protojson_conv::from_value::<StreamRequest>(raw_req) {
        Ok(first) => Ok(first),
        // No payload, or a kind this server does not know: the request's own.
        Err(ProtoJsonPayloadError::MissingPayload(_)) => Err(unrecognised()),
        Err(e) => return protojson_error_response(e),
    };
    if let Ok(request) = &mut first {
        if let Err(response) = reconcile_live_tenant(tenant, request) {
            return *response;
        }
    }
    ctx.method = methods::SEND_LIVE_MESSAGE.to_owned();
    match serve_call(&*state.handler, &ctx, first).await {
        Ok(LiveCall::Downlink(stream)) => rest_sse(protojson_stream(stream)),
        Ok(LiveCall::Answer(answer)) => protojson_json_response(answer.as_ref()),
        Err(e) => rest_error_response(e),
    }
}

/// [`reconcile_tenant`] for the tenant of a live request, which it names on
/// the stream request and on its payload.
fn reconcile_live_tenant(
    path: Option<String>,
    request: &mut StreamRequest,
) -> Result<(), Box<axum::response::Response>> {
    request.tenant = reconcile_tenant(path.clone(), request.tenant.take())?;
    if let StreamRequestPayload::Request(req) = &mut request.payload {
        req.tenant = reconcile_tenant(path.clone(), req.tenant.take())?;
    }
    if let StreamRequestPayload::Subscribe(req) = &mut request.payload {
        req.tenant = reconcile_tenant(path, req.tenant.take())?;
    }
    Ok(())
}

/// The query of `GET /tasks/{id}`.
#[derive(Deserialize)]
pub struct GetTaskQuery {
    #[serde(default, rename = "historyLength")]
    pub history_length: Option<i32>,

    #[serde(default, rename = "currentGeneration")]
    pub current_generation: Option<i64>,

    #[serde(default)]
    pub view: Option<TaskView>,
}

/// The query of `GET /tasks/{id}:subscribe`.
#[derive(Deserialize)]
struct SubscribeQuery {
    #[serde(default, rename = "lastSeenGeneration")]
    last_seen_generation: Option<i64>,
}

/// The query of `uri` as `T`, or why it is malformed.
fn query_of<T: serde::de::DeserializeOwned>(uri: &axum::http::Uri) -> Result<T, String> {
    Query::try_from_uri(uri)
        .map(|Query(query)| query)
        .map_err(|rejection| rejection.body_text())
}

/// `TASK_VIEW_UNSPECIFIED` is no view, as the other bindings read it.
fn view_or_none(view: Option<TaskView>) -> Option<TaskView> {
    view.filter(|view| *view != TaskView::Unspecified)
}

async fn handle_get_task_inner<H: RequestHandler>(
    state: RestState<H>,
    mut ctx: CallContext,
    TaskPath { tenant, id }: TaskPath,
    query: GetTaskQuery,
) -> axum::response::Response {
    let req = {
        let mut request = GetTaskRequest::new(id);
        request.history_length = query.history_length;
        request.current_generation = query.current_generation;
        request.view = view_or_none(query.view);
        request.tenant = tenant;
        request
    };
    ctx.method = methods::GET_TASK.to_owned();
    match state.handler.get_task(&ctx, req).await {
        Ok(task) => protojson_json_response(&task),
        Err(e) => rest_error_response(e),
    }
}

async fn handle_get_task_or_subscribe<H: RequestHandler>(
    State(state): State<RestState<H>>,
    OriginalUri(original_uri): OriginalUri,
    Path(path): Path<TaskPath>,
    Extension(ctx): Extension<CallContext>,
) -> impl IntoResponse {
    // Check the raw URI before stripping from the decoded ID: an encoded colon
    // belongs to the ID and is not an action separator. Each action reads only
    // its own query parameters.
    if let Some(task_id) = task_id_for_action(&original_uri, &path.id, "subscribe") {
        let query: SubscribeQuery = match query_of(&original_uri) {
            Ok(query) => query,
            Err(error) => return rest_payload_error_response(error),
        };
        let id = task_id.to_string();
        let last_seen = query.last_seen_generation;
        return handle_subscribe_to_task_inner(state, ctx, id, path.tenant, last_seen).await;
    }

    match query_of(&original_uri) {
        Ok(query) => handle_get_task_inner(state, ctx, path, query).await,
        Err(error) => rest_payload_error_response(error),
    }
}

#[derive(Deserialize)]
pub struct ListTasksQuery {
    #[serde(default, rename = "contextId")]
    pub context_id: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default, rename = "pageSize")]
    pub page_size: Option<i32>,
    #[serde(default, rename = "pageToken")]
    pub page_token: Option<String>,
    #[serde(default, rename = "historyLength")]
    pub history_length: Option<i32>,

    #[serde(default, rename = "statusTimestampAfter")]
    pub status_timestamp_after: Option<DateTime<Utc>>,

    #[serde(default, rename = "includeArtifacts")]
    pub include_artifacts: Option<bool>,

    #[serde(default)]
    pub view: Option<TaskView>,
}

async fn handle_list_tasks<H: RequestHandler>(
    State(state): State<RestState<H>>,
    tenant: Option<Path<String>>,
    query: Result<Query<ListTasksQuery>, QueryRejection>,
    Extension(mut ctx): Extension<CallContext>,
) -> impl IntoResponse {
    let tenant = tenant.map(|Path(tenant)| tenant);
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => return rest_payload_error_response(rejection.body_text()),
    };
    let status = match query.status {
        Some(s) => match serde_json::from_value::<TaskState>(serde_json::Value::String(s)) {
            // The proto's default: no filter, as the JSON-RPC and gRPC
            // bindings already read it.
            Ok(TaskState::Unspecified) => None,
            Ok(state) => Some(state),
            Err(_) => {
                return rest_error_response(A2AError::invalid_params("invalid status filter"));
            }
        },
        None => None,
    };
    let req = {
        let mut request = ListTasksRequest::default();
        request.context_id = query.context_id;
        request.status = status;
        request.page_size = query.page_size;
        request.page_token = query.page_token;
        request.history_length = query.history_length;
        request.status_timestamp_after = query.status_timestamp_after;
        request.include_artifacts = query.include_artifacts;
        request.view = view_or_none(query.view);
        request.tenant = tenant;
        request
    };
    ctx.method = methods::LIST_TASKS.to_owned();
    match state.handler.list_tasks(&ctx, req).await {
        Ok(resp) => protojson_json_response(&resp),
        Err(e) => rest_error_response(e),
    }
}

async fn handle_cancel_task_inner<H: RequestHandler>(
    state: RestState<H>,
    mut ctx: CallContext,
    id: String,
    tenant: Option<String>,
    body: Bytes,
) -> axum::response::Response {
    // The binding maps the whole request to the body (`body: "*"`), so its
    // `metadata` arrives there; the path names the task. An empty body is
    // a cancel without metadata.
    let mut req = if body.is_empty() {
        CancelTaskRequest::new(String::new())
    } else {
        match serde_json::from_slice::<Value>(&body)
            .map_err(|e| e.to_string())
            .and_then(|raw| {
                protojson_conv::from_value::<CancelTaskRequest>(raw).map_err(|e| e.to_string())
            }) {
            Ok(req) => req,
            Err(e) => return rest_payload_error_response(e),
        }
    };
    req.id = id;
    req.tenant = match reconcile_tenant(tenant, req.tenant.take()) {
        Ok(tenant) => tenant,
        Err(response) => return *response,
    };
    ctx.method = methods::CANCEL_TASK.to_owned();
    match state.handler.cancel_task(&ctx, req).await {
        Ok(task) => protojson_json_response(&task),
        Err(e) => rest_error_response(e),
    }
}

async fn handle_post_task_action<H: RequestHandler>(
    State(state): State<RestState<H>>,
    OriginalUri(original_uri): OriginalUri,
    Path(TaskPath { tenant, id }): Path<TaskPath>,
    Extension(ctx): Extension<CallContext>,
    body: Bytes,
) -> impl IntoResponse {
    // Distinguish a literal action separator from a colon encoded in the ID.
    if let Some(task_id) = task_id_for_action(&original_uri, &id, "cancel") {
        return handle_cancel_task_inner(state, ctx, task_id.to_string(), tenant, body).await;
    }
    if let Some(task_id) = task_id_for_action(&original_uri, &id, "subscribe") {
        return handle_subscribe_to_task_inner(state, ctx, task_id.to_string(), tenant, None).await;
    }

    rest_error_response(A2AError::invalid_request("unsupported task action"))
}

async fn handle_cancel_task_legacy<H: RequestHandler>(
    State(state): State<RestState<H>>,
    Path(id): Path<String>,
    Extension(ctx): Extension<CallContext>,
    body: Bytes,
) -> impl IntoResponse {
    handle_cancel_task_inner(state, ctx, id, None, body).await
}

async fn handle_subscribe_to_task_inner<H: RequestHandler>(
    state: RestState<H>,
    mut ctx: CallContext,
    id: String,
    tenant: Option<String>,
    last_seen_generation: Option<i64>,
) -> axum::response::Response {
    let req = {
        let mut request = SubscribeToTaskRequest::new(id);
        request.tenant = tenant;
        request.last_seen_generation = last_seen_generation;
        request
    };
    ctx.method = methods::SUBSCRIBE_TO_TASK.to_owned();
    match state.handler.subscribe_to_task(&ctx, req).await {
        Ok(stream) => rest_sse(protojson_stream(stream)),
        Err(e) => rest_error_response(e),
    }
}

async fn handle_subscribe_to_task_legacy<H: RequestHandler>(
    State(state): State<RestState<H>>,
    Path(id): Path<String>,
    Extension(ctx): Extension<CallContext>,
) -> impl IntoResponse {
    handle_subscribe_to_task_inner(state, ctx, id, None, None).await
}

#[derive(Deserialize)]
pub struct ListPushConfigsQuery {
    #[serde(default, rename = "pageSize")]
    pub page_size: Option<i32>,

    #[serde(default, rename = "pageToken")]
    pub page_token: Option<String>,
}

async fn handle_create_push_config<H: RequestHandler>(
    State(state): State<RestState<H>>,
    Path(TaskPath { tenant, id }): Path<TaskPath>,
    Extension(mut ctx): Extension<CallContext>,
    body: Result<Json<Value>, JsonRejection>,
) -> impl IntoResponse {
    let Json(raw_config) = match body {
        Ok(body) => body,
        Err(rejection) => return json_rejection_response(rejection),
    };
    let mut req = match parse_create_push_config_request(id, raw_config) {
        Ok(req) => req,
        Err(e) => return rest_payload_error_response(e),
    };
    req.tenant = match reconcile_tenant(tenant, req.tenant.take()) {
        Ok(tenant) => tenant,
        Err(response) => return *response,
    };
    ctx.method = methods::CREATE_PUSH_CONFIG.to_owned();
    match state.handler.create_push_config(&ctx, req).await {
        Ok(resp) => protojson_json_response(&resp),
        Err(e) => rest_error_response(e),
    }
}

async fn handle_get_push_config<H: RequestHandler>(
    State(state): State<RestState<H>>,
    Path(PushConfigPath {
        tenant,
        id,
        config_id,
    }): Path<PushConfigPath>,
    Extension(mut ctx): Extension<CallContext>,
) -> impl IntoResponse {
    let req = {
        let mut request = GetTaskPushNotificationConfigRequest::new(id, config_id);
        request.tenant = tenant;
        request
    };
    ctx.method = methods::GET_PUSH_CONFIG.to_owned();
    match state.handler.get_push_config(&ctx, req).await {
        Ok(resp) => protojson_json_response(&resp),
        Err(e) => rest_error_response(e),
    }
}

async fn handle_list_push_configs<H: RequestHandler>(
    State(state): State<RestState<H>>,
    Path(TaskPath { tenant, id }): Path<TaskPath>,
    query: Result<Query<ListPushConfigsQuery>, QueryRejection>,
    Extension(mut ctx): Extension<CallContext>,
) -> impl IntoResponse {
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => return rest_payload_error_response(rejection.body_text()),
    };
    let req = {
        let mut request = ListTaskPushNotificationConfigsRequest::new(id);
        request.page_size = query.page_size;
        request.page_token = query.page_token;
        request.tenant = tenant;
        request
    };
    ctx.method = methods::LIST_PUSH_CONFIGS.to_owned();
    match state.handler.list_push_configs(&ctx, req).await {
        Ok(resp) => protojson_json_response(&resp),
        Err(e) => rest_error_response(e),
    }
}

async fn handle_delete_push_config<H: RequestHandler>(
    State(state): State<RestState<H>>,
    Path(PushConfigPath {
        tenant,
        id,
        config_id,
    }): Path<PushConfigPath>,
    Extension(mut ctx): Extension<CallContext>,
) -> impl IntoResponse {
    let req = {
        let mut request = DeleteTaskPushNotificationConfigRequest::new(id, config_id);
        request.tenant = tenant;
        request
    };
    ctx.method = methods::DELETE_PUSH_CONFIG.to_owned();
    match state.handler.delete_push_config(&ctx, req).await {
        // google.protobuf.Empty, as ProtoJSON spells it: a client that
        // parses every success body (a2a-python) needs one.
        Ok(()) => with_content_type(
            Json(Value::Object(Default::default())).into_response(),
            "application/a2a+json",
        ),
        Err(e) => rest_error_response(e),
    }
}

async fn handle_get_extended_agent_card<H: RequestHandler>(
    State(state): State<RestState<H>>,
    tenant: Option<Path<String>>,
    Extension(mut ctx): Extension<CallContext>,
) -> impl IntoResponse {
    let tenant = tenant.map(|Path(tenant)| tenant);
    let req = {
        let mut request = GetExtendedAgentCardRequest::default();
        request.tenant = tenant;
        request
    };
    ctx.method = methods::GET_EXTENDED_AGENT_CARD.to_owned();
    match state.handler.get_extended_agent_card(&ctx, req).await {
        Ok(card) => protojson_json_response(&card),
        Err(e) => rest_error_response(e),
    }
}

fn protojson_json_response<T: ProtoJsonPayload>(value: &T) -> axum::response::Response {
    match protojson_conv::to_value(value) {
        Ok(payload) => with_content_type(Json(payload).into_response(), "application/a2a+json"),
        Err(e) => rest_error_response(crate::sanitized_internal_error(format!(
            "failed to serialize ProtoJSON payload: {e}"
        ))),
    }
}

/// Every HTTP+JSON body names the A2A media type, `application/a2a+json`
/// (§11), not axum's default `application/json`: success and error alike.
fn with_content_type(
    mut response: axum::response::Response,
    content_type: &'static str,
) -> axum::response::Response {
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

fn protojson_stream<T: ProtoJsonPayload + 'static>(
    stream: BoxStream<'static, Result<T, A2AError>>,
) -> BoxStream<'static, Result<Value, A2AError>> {
    Box::pin(stream.map(|item| {
        item.and_then(|value| {
            protojson_conv::to_value(&value).map_err(|e| {
                crate::sanitized_internal_error(format!(
                    "failed to serialize ProtoJSON stream payload: {e}"
                ))
            })
        })
    }))
}

/// Spec §11.6: an error inside an HTTP+JSON stream is an event carrying the
/// same `{"error": google.rpc.Status}` body a non-streaming error has, named
/// `error` as a2a-python's REST server names it and its client expects.
fn rest_sse(stream: BoxStream<'static, Result<Value, A2AError>>) -> axum::response::Response {
    let events = stream.map(|item| item.map_err(|err| rest_error_envelope(err).1));
    sse::sse_from_rest_stream(Box::pin(events)).into_response()
}

fn parse_create_push_config_request(
    task_id: String,
    raw_config: Value,
) -> Result<TaskPushNotificationConfig, String> {
    protojson_conv::from_value::<TaskPushNotificationConfig>(raw_config)
        .map_err(|e| e.to_string())
        .and_then(|mut config| {
            if !config.task_id.is_empty() && config.task_id != task_id {
                Err(format!(
                    "taskId in request body ({}) did not match task id in path ({task_id})",
                    config.task_id
                ))
            } else {
                config.task_id = task_id;
                Ok(config)
            }
        })
}

/// A body over `DefaultBodyLimit` keeps axum's 413; any other body the `Json`
/// extractor rejects is an invalid request body like an undecodable one.
fn json_rejection_response(rejection: JsonRejection) -> axum::response::Response {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return rejection.into_response();
    }
    rest_payload_error_response(rejection.body_text())
}

fn rest_payload_error_response(error: impl std::fmt::Display) -> axum::response::Response {
    rest_violation_response(FieldViolation::new(String::new(), error.to_string()))
}

/// A body that fails ProtoJSON conversion; a field the conversion rejects is
/// named in the violation.
fn protojson_error_response(error: ProtoJsonPayloadError) -> axum::response::Response {
    match error {
        ProtoJsonPayloadError::Invalid(violation) => rest_violation_response(violation),
        error => rest_payload_error_response(error),
    }
}

fn rest_violation_response(violation: FieldViolation) -> axum::response::Response {
    rest_error_response(
        A2AError::invalid_params("invalid request body")
            .with_details(vec![TypedDetail::bad_request(vec![violation])]),
    )
}

fn rest_error_response(err: A2AError) -> axum::response::Response {
    let (status, body) = rest_error_envelope(err);
    // A2A 1.0.1 §11: an HTTP+JSON error body (google.rpc.Status, not an
    // RFC 9457 problem document) is `application/a2a+json` like any other.
    // Every official client reads an error from it: Go and .NET accept
    // either JSON type, and Java, Python and this crate's client parse the
    // body whatever its type.
    with_content_type((status, Json(body)).into_response(), "application/a2a+json")
}

fn rest_error_envelope(err: A2AError) -> (StatusCode, RestErrorEnvelope) {
    let status =
        StatusCode::from_u16(err.http_status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let reason = error_reason(err.code);
    let grpc_status = rest_grpc_status(err.code);

    let mut metadata =
        HashMap::from([("timestamp".to_string(), a2a::format_timestamp(&Utc::now()))]);
    let mut details = Vec::new();

    if let Some(extra) = err.details {
        for detail in extra {
            if detail.type_url == errordetails::ERROR_INFO_TYPE {
                if let Some(Value::Object(meta)) = detail.value.get("metadata") {
                    for (k, v) in meta {
                        if let Some(s) = v.as_str() {
                            metadata.entry(k.clone()).or_insert_with(|| s.to_string());
                        }
                    }
                }
            } else {
                details.push(detail);
            }
        }
    }

    details.push(TypedDetail::error_info(
        reason,
        errordetails::PROTOCOL_DOMAIN,
        Some(metadata),
    ));

    let body = RestErrorEnvelope {
        error: RestErrorStatus {
            code: status.as_u16(),
            status: grpc_status,
            message: err.message,
            details,
        },
    };
    (status, body)
}

fn rest_grpc_status(code: i32) -> &'static str {
    match code {
        error_code::TASK_NOT_FOUND => "NOT_FOUND",
        error_code::METHOD_NOT_FOUND => "UNIMPLEMENTED",
        error_code::TASK_NOT_CANCELABLE
        | error_code::EXTENDED_CARD_NOT_CONFIGURED
        | error_code::EXTENSION_SUPPORT_REQUIRED
        | error_code::PUSH_NOTIFICATION_NOT_SUPPORTED
        | error_code::UNSUPPORTED_OPERATION
        | error_code::VERSION_NOT_SUPPORTED => "FAILED_PRECONDITION",
        error_code::CONTENT_TYPE_NOT_SUPPORTED
        | error_code::PARSE_ERROR
        | error_code::INVALID_REQUEST
        | error_code::INVALID_PARAMS => "INVALID_ARGUMENT",
        error_code::TASK_GENERATION_MISMATCH => "ABORTED",
        _ => "INTERNAL",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::InMemoryPushConfigStore;
    use crate::executor::ExecutorContext;
    use crate::handler::DefaultRequestHandler;
    use crate::task_store::InMemoryTaskStore;
    use a2a_pb::protojson_conv;
    use axum::body::Body;
    use axum::http::Request;
    use futures::stream::BoxStream;
    use http_body_util::BodyExt;

    use crate::test_util::{CapturingHandler, assert_header_captured, install_crypto_provider};
    use tower::ServiceExt;

    struct EchoExecutor;

    impl crate::AgentExecutor for EchoExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let task = Task::new(ctx.task_id.clone(), ctx.context_id.clone(), {
                let mut status = TaskStatus::new(TaskState::Completed);
                status.message = ctx.message;
                status
            });
            Box::pin(futures::stream::once(async move {
                Ok(StreamResponse::Task(task))
            }))
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let task = Task::new(
                ctx.task_id.clone(),
                ctx.context_id.clone(),
                TaskStatus::new(TaskState::Canceled),
            );
            Box::pin(futures::stream::once(async move {
                Ok(StreamResponse::Task(task))
            }))
        }
    }

    fn make_app() -> axum::Router {
        let handler = Arc::new(DefaultRequestHandler::new(
            EchoExecutor,
            InMemoryTaskStore::new(),
        ));
        rest_router(handler)
    }

    fn make_push_app() -> axum::Router {
        install_crypto_provider();
        let handler = Arc::new(
            DefaultRequestHandler::new(EchoExecutor, InMemoryTaskStore::new())
                .with_push_config_store(InMemoryPushConfigStore::new()),
        );
        rest_router(handler)
    }

    #[tokio::test]
    async fn test_client_role_validation_through_rest() {
        for path in [REST_SEND_MESSAGE_PATH, REST_STREAM_MESSAGE_PATH] {
            for role in ["ROLE_AGENT", "ROLE_UNSPECIFIED"] {
                let body = serde_json::json!({
                    "message": {
                        "messageId": "role-validation",
                        "role": role,
                        "parts": [{"text": "hello"}]
                    }
                });
                let req = Request::builder()
                    .header("a2a-version", "1.0")
                    .uri(path)
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap();
                let response = make_app().oneshot(req).await.unwrap();
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                let bytes = response.into_body().collect().await.unwrap().to_bytes();
                let error: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(error["error"]["status"], "INVALID_ARGUMENT");
                assert!(error["error"]["message"].as_str().unwrap().contains(role));
            }
        }
    }

    #[tokio::test]
    async fn test_send_message() {
        let app = make_app();
        let body = serde_json::json!({
            "message": {
                "messageId": "m1",
                "role": "ROLE_USER",
                "parts": [{"text": "hello"}]
            }
        });
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri(REST_SEND_MESSAGE_PATH)
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// `Part.content` is a required oneof and `message` a REQUIRED field in
    /// a2a.proto: a request without either is a 400 whose `BadRequest` names
    /// the field, on `message:send` and `message:stream` alike. A body that
    /// does not decode at all keeps its violation without a field.
    #[tokio::test]
    async fn test_send_message_rejects_a_missing_message_and_a_part_without_content() {
        let cases = [
            (
                serde_json::json!({"message": {
                    "messageId": "m1",
                    "role": "ROLE_USER",
                    "parts": [{"text": "ok"}, {}]
                }}),
                "message.parts[1]",
                "must have one of: text, raw, url, data",
            ),
            (serde_json::json!({}), "message", "is required"),
            // Not a conversion failure: the body is not a SendMessageRequest.
            (
                serde_json::json!({"message": 5}),
                "",
                "ProtoJSON error: invalid type: integer `5`, expected struct lf.a2a.v1.Message",
            ),
        ];
        for path in [REST_SEND_MESSAGE_PATH, REST_STREAM_MESSAGE_PATH] {
            for (body, field, description) in &cases {
                let req = Request::builder()
                    .header("a2a-version", "1.0")
                    .uri(path)
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(body).unwrap()))
                    .unwrap();
                let resp = make_app().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path}");

                let body = resp.into_body().collect().await.unwrap().to_bytes();
                let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let violation = &payload["error"]["details"][0]["fieldViolations"][0];
                assert_eq!(violation["field"], *field, "{path}");
                assert_eq!(violation["description"], *description, "{path}");
            }
        }
    }

    #[tokio::test]
    async fn test_send_message_response_content_type_is_a2a_json() {
        // ACTS REST-CT-001, spec §9: a REST success response's Content-Type
        // is application/a2a+json, not axum's default application/json.
        let app = make_app();
        let body = serde_json::json!({
            "message": {
                "messageId": "m1",
                "role": "ROLE_USER",
                "parts": [{"text": "hello"}]
            }
        });
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri(REST_SEND_MESSAGE_PATH)
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .unwrap()
                .to_str()
                .unwrap(),
            "application/a2a+json"
        );
    }

    #[tokio::test]
    async fn test_rest_error_response_content_type_is_a2a_json() {
        // A2A 1.0.1 §11: errors use the A2A media type, like success bodies.
        let resp = rest_error_response(A2AError::task_not_found("missing"));
        assert_eq!(
            resp.headers()
                .get("content-type")
                .unwrap()
                .to_str()
                .unwrap(),
            "application/a2a+json"
        );
    }

    /// The same through the router, for each way an error is produced: a
    /// handler error (unknown task), an undecodable body, and an
    /// unsupported version. a2a-tck HTTP_JSON-SVC-001.
    #[tokio::test]
    async fn test_routed_errors_are_a2a_json() {
        let requests = [
            Request::builder()
                .header("a2a-version", "1.0")
                .uri("/tasks/nonexistent")
                .method("GET")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .header("a2a-version", "1.0")
                .uri(REST_SEND_MESSAGE_PATH)
                .method("POST")
                .header("content-type", "application/json")
                .body(Body::from("{not json"))
                .unwrap(),
            Request::builder()
                .header("a2a-version", "9.9")
                .uri("/tasks/nonexistent")
                .method("GET")
                .body(Body::empty())
                .unwrap(),
        ];
        for req in requests {
            let uri = req.uri().clone();
            let resp = make_app().oneshot(req).await.unwrap();
            assert!(resp.status().is_client_error(), "{uri}: {}", resp.status());
            assert_eq!(
                resp.headers()
                    .get("content-type")
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "application/a2a+json",
                "{uri}"
            );
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(payload["error"]["code"].is_number(), "{uri}: {payload}");
        }
    }

    #[tokio::test]
    async fn test_send_message_legacy_alias() {
        let app = make_app();
        let body = serde_json::json!({
            "message": {
                "messageId": "m1",
                "role": "ROLE_USER",
                "parts": [{"text": "hello"}]
            }
        });
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri(REST_SEND_MESSAGE_LEGACY_PATH)
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_get_task_not_found() {
        let app = make_app();
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/nonexistent")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_list_tasks_empty() {
        let app = make_app();
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let list_resp =
            protojson_conv::from_str::<ListTasksResponse>(std::str::from_utf8(&body).unwrap())
                .unwrap();
        assert!(list_resp.tasks.is_empty());
    }

    #[tokio::test]
    async fn test_empty_page_token_is_the_first_page_over_rest() {
        for (app, path) in [
            (make_app as fn() -> axum::Router, "/tasks"),
            (make_push_app, "/tasks/t1/pushNotificationConfigs"),
        ] {
            for (query, expected) in [
                ("?pageToken=", StatusCode::OK),
                ("?pageToken=nope", StatusCode::BAD_REQUEST),
            ] {
                let req = Request::builder()
                    .header("a2a-version", "1.0")
                    .uri(format!("{path}{query}"))
                    .method("GET")
                    .body(Body::empty())
                    .unwrap();
                let resp = app().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), expected, "{path}{query}");
            }
        }
    }

    #[tokio::test]
    async fn test_cancel_task_not_found() {
        let app = make_app();
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/nonexistent:cancel")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_cancel_task_working() {
        use crate::TaskStore;
        let store = InMemoryTaskStore::new();
        let task = Task::new("t1", "c1", TaskStatus::new(TaskState::Working));
        store.create(&task).await.unwrap();
        let app = rest_router(Arc::new(DefaultRequestHandler::new(EchoExecutor, store)));
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/t1:cancel")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let task = protojson_conv::from_str::<Task>(std::str::from_utf8(&body).unwrap()).unwrap();
        assert_eq!(task.status.state, TaskState::Canceled);
    }

    #[tokio::test]
    async fn test_create_push_config_not_supported() {
        let app = make_app();
        let body = serde_json::json!({
            "url": "http://example.com/callback"
        });
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/t1/pushNotificationConfigs")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_create_push_config_accepts_raw_config_body() {
        let app = make_push_app();
        let body = serde_json::json!({
            "id": "cfg1",
            "url": "http://example.com/callback"
        });
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/t1/pushNotificationConfigs")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let payload = serde_json::from_slice::<TaskPushNotificationConfig>(&body).unwrap();
        assert_eq!(payload.task_id, "t1");
        assert_eq!(payload.id.as_deref(), Some("cfg1"));
        assert_eq!(payload.url, "http://example.com/callback");
    }

    #[tokio::test]
    async fn test_create_push_config_accepts_flat_request_body() {
        let app = make_push_app();
        let body = serde_json::json!({
            "taskId": "t1",
            "id": "cfg1",
            "url": "http://example.com/callback"
        });
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/t1/pushNotificationConfigs")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let payload = serde_json::from_slice::<TaskPushNotificationConfig>(&body).unwrap();
        assert_eq!(payload.task_id, "t1");
        assert_eq!(payload.id.as_deref(), Some("cfg1"));
        assert_eq!(payload.url, "http://example.com/callback");
    }

    #[tokio::test]
    async fn test_create_push_config_rejects_mismatched_task_id_in_body() {
        let app = make_push_app();
        let body = serde_json::json!({
            "taskId": "other-task",
            "url": "http://example.com/callback"
        });
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/t1/pushNotificationConfigs")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_get_extended_agent_card() {
        let app = make_app();
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri(REST_EXTENDED_AGENT_CARD_PATH)
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_rest_error_response_status_codes() {
        let resp = rest_error_response(A2AError::task_not_found("t1"));
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["error"]["code"], 404);
        assert_eq!(payload["error"]["status"], "NOT_FOUND");
        assert_eq!(payload["error"]["details"][0]["reason"], "TASK_NOT_FOUND");

        let resp = rest_error_response(A2AError::internal("boom"));
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let resp = rest_error_response(A2AError::content_type_not_supported());
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// The shape of the spec's §11.6 example.
    #[tokio::test]
    async fn test_rest_generation_mismatch_is_409_aborted() {
        let resp = rest_error_response(A2AError::task_generation_mismatch("task-abc", 3, 5));
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["error"]["code"], 409);
        assert_eq!(payload["error"]["status"], "ABORTED");
        let info = &payload["error"]["details"][0];
        assert_eq!(info["reason"], "TASK_GENERATION_MISMATCH");
        assert_eq!(info["metadata"]["taskId"], "task-abc");
        assert_eq!(info["metadata"]["expectedGeneration"], "3");
        assert_eq!(info["metadata"]["currentGeneration"], "5");
    }

    #[tokio::test]
    async fn test_rest_error_response_boundary_does_not_rewrite_internal_errors() {
        // The boundary no longer sanitizes: an INTERNAL_ERROR raised by the
        // executor (or any handler-layer fault) keeps its message, because
        // the boundary cannot tell an agent's own failure report from a
        // server fault. Sanitization now happens at the raise site via
        // `sanitized_internal_error`.
        let resp = rest_error_response(A2AError::internal("agent-reported failure detail"));
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["error"]["message"], "agent-reported failure detail");
    }

    #[test]
    fn test_sanitized_internal_error_hides_server_side_detail() {
        let err = crate::sanitized_internal_error("serde fault at /etc/server/keys.pem");
        assert_eq!(err.code, a2a::error_code::INTERNAL_ERROR);
        assert_eq!(err.message, "Internal error");
        assert!(!err.message.contains("/etc/server/keys.pem"));

        // Non-internal errors keep their message (client-validation feedback).
        let resp = rest_error_response(A2AError::task_not_found("t1"));
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// A `ProtoJsonPayload` whose proto and ProtoJSON types disagree, so the
    /// transcode step in `protojson_conv::to_value` always fails.
    struct UnserializablePayload;

    impl protojson_conv::ProtoJsonPayload for UnserializablePayload {
        type Proto = a2a_pb::proto::Task;
        type ProtoJson = a2a_pb::protojson::Task;

        fn to_proto(_value: &Self) -> Self::Proto {
            // An out-of-range enum discriminant survives encoding but fails
            // prost's decode in the transcode step.
            a2a_pb::proto::Task {
                status: Some(a2a_pb::proto::TaskStatus {
                    state: 9999,
                    ..Default::default()
                }),
                ..Default::default()
            }
        }

        fn try_from_proto(
            _value: &Self::Proto,
        ) -> Result<Self, a2a_pb::protojson_conv::ProtoJsonPayloadError> {
            Ok(Self)
        }
    }

    #[test]
    fn test_unserializable_payload_double_round_trips() {
        // Keeps the fixture's decode side exercised; the fault lives in
        // `to_proto`, so `to_value` fails while the type stays constructible.
        let proto = <UnserializablePayload as protojson_conv::ProtoJsonPayload>::to_proto(
            &UnserializablePayload,
        );
        assert!(
            <UnserializablePayload as protojson_conv::ProtoJsonPayload>::try_from_proto(&proto)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn test_serialization_fault_is_sanitized_at_the_raise_site() {
        // A server-side ProtoJSON fault must not leak serializer internals,
        // so the raise site substitutes the generic message while logging the
        // real cause.
        let resp = protojson_json_response(&UnserializablePayload);
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["error"]["message"], "Internal error");
    }

    #[tokio::test]
    async fn test_stream_serialization_fault_is_sanitized_at_the_raise_site() {
        // Same fault on the streaming path: the executor-facing stream yields
        // a sanitized INTERNAL_ERROR rather than the serializer detail.
        let stream: BoxStream<'static, Result<UnserializablePayload, A2AError>> =
            Box::pin(futures::stream::iter(vec![Ok(UnserializablePayload)]));
        let mut mapped = protojson_stream(stream);
        let item = mapped.next().await.expect("one item");
        let err = item.expect_err("transcode must fail");
        assert_eq!(err.code, a2a::error_code::INTERNAL_ERROR);
        assert_eq!(err.message, "Internal error");
    }

    #[tokio::test]
    async fn test_stream_error_event_is_a_google_rpc_status() {
        let stream: BoxStream<'static, Result<Value, A2AError>> =
            Box::pin(futures::stream::iter(vec![
                Ok(serde_json::json!({"statusUpdate": {}})),
                Err(A2AError::task_not_found("t1")),
            ]));
        let body = rest_sse(stream)
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let body = String::from_utf8(body.to_vec()).unwrap();
        let frames: Vec<Value> = body
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        assert_eq!(frames.len(), 2);
        let error = &frames[1]["error"];
        assert_eq!(error["code"], 404);
        assert_eq!(error["status"], "NOT_FOUND");
        assert_eq!(error["details"][0]["reason"], "TASK_NOT_FOUND");
        // The error frame alone is named: a2a-python's REST client reads an
        // unnamed frame as a StreamResponse and drops the error.
        let names: Vec<&str> = body
            .lines()
            .filter_map(|line| line.strip_prefix("event: "))
            .collect();
        assert_eq!(names, vec!["error"], "{body}");
    }

    #[tokio::test]
    async fn test_rest_error_response_merges_error_info_metadata() {
        let existing_info = TypedDetail::error_info(
            "TASK_NOT_FOUND",
            errordetails::PROTOCOL_DOMAIN,
            Some(HashMap::from([("taskId".to_string(), "t99".to_string())])),
        );
        let err = A2AError::task_not_found("t99").with_details(vec![existing_info]);
        let resp = rest_error_response(err);
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let details = payload["error"]["details"].as_array().unwrap();
        // Only one ErrorInfo should be present (merged)
        assert_eq!(details.len(), 1);
        assert_eq!(details[0]["@type"], errordetails::ERROR_INFO_TYPE);
        assert_eq!(details[0]["reason"], "TASK_NOT_FOUND");
        // Merged metadata should contain both taskId and timestamp
        assert_eq!(details[0]["metadata"]["taskId"], "t99");
        assert!(details[0]["metadata"]["timestamp"].is_string());
    }

    /// The ErrorInfo timestamp is a wire timestamp (§5.6.1): `Z`, not the
    /// `+00:00` that chrono's `to_rfc3339` writes.
    #[tokio::test]
    async fn test_rest_error_info_timestamp_uses_the_z_designator() {
        let resp = rest_error_response(A2AError::task_not_found("t1"));
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let timestamp = payload["error"]["details"][0]["metadata"]["timestamp"]
            .as_str()
            .unwrap();
        assert!(timestamp.ends_with('Z'), "{timestamp}");
        assert!(timestamp.parse::<DateTime<Utc>>().is_ok());
    }

    #[tokio::test]
    async fn test_rest_error_response_preserves_non_error_info_details() {
        let bad_req =
            TypedDetail::bad_request(vec![FieldViolation::new("message.parts", "required")]);
        let err = A2AError::invalid_params("bad request").with_details(vec![bad_req]);
        let resp = rest_error_response(err);
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let details = payload["error"]["details"].as_array().unwrap();
        // BadRequest detail + auto-generated ErrorInfo
        assert_eq!(details.len(), 2);
        assert_eq!(details[0]["@type"], errordetails::BAD_REQUEST_TYPE);
        assert_eq!(details[0]["fieldViolations"][0]["field"], "message.parts");
        assert_eq!(details[1]["@type"], errordetails::ERROR_INFO_TYPE);
        assert_eq!(details[1]["reason"], "INVALID_PARAMS");
    }

    #[tokio::test]
    async fn test_rest_payload_error_response() {
        let resp = rest_payload_error_response("missing field 'parts'");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            payload["error"]["message"].as_str().unwrap(),
            "invalid request body"
        );
        let details = payload["error"]["details"].as_array().unwrap();
        // BadRequest detail + ErrorInfo
        assert_eq!(details.len(), 2);
        assert_eq!(details[0]["@type"], errordetails::BAD_REQUEST_TYPE);
        assert_eq!(
            details[0]["fieldViolations"][0]["description"],
            "missing field 'parts'"
        );
        assert_eq!(details[1]["@type"], errordetails::ERROR_INFO_TYPE);
        assert_eq!(details[1]["reason"], "INVALID_PARAMS");
    }

    #[tokio::test]
    async fn test_subscribe_to_task_not_found() {
        let app = make_app();
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/nonexistent:subscribe")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert!(resp.status().is_client_error());
    }

    #[tokio::test]
    async fn test_stream_message() {
        let app = make_app();
        let body = serde_json::json!({
            "message": {
                "messageId": "m1",
                "role": "ROLE_USER",
                "parts": [{"text": "hello"}]
            }
        });
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri(REST_STREAM_MESSAGE_PATH)
            .method("POST")
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_get_push_config_not_found() {
        let app = make_app();
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/t1/pushNotificationConfigs/cfg1")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        // Push not supported → bad request
        assert!(resp.status().is_client_error());
    }

    #[tokio::test]
    async fn test_list_push_configs() {
        let app = make_push_app();
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/t1/pushNotificationConfigs")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let payload =
            serde_json::from_slice::<ListTaskPushNotificationConfigsResponse>(&body).unwrap();
        assert!(payload.configs.is_empty());
    }

    #[tokio::test]
    async fn test_delete_push_config() {
        let app = make_app();
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/t1/pushNotificationConfigs/cfg1")
            .method("DELETE")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert!(resp.status().is_client_error());
    }

    #[tokio::test]
    async fn test_delete_push_config_with_store_returns_ok() {
        let app = make_push_app();
        let create_body = serde_json::json!({
            "id": "cfg1",
            "url": "http://example.com/callback"
        });
        let create_req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/t1/pushNotificationConfigs")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&create_body).unwrap()))
            .unwrap();
        let create_resp = app.clone().oneshot(create_req).await.unwrap();
        assert_eq!(create_resp.status(), StatusCode::OK);

        let delete_req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/t1/pushNotificationConfigs/cfg1")
            .method("DELETE")
            .body(Body::empty())
            .unwrap();
        let delete_resp = app.clone().oneshot(delete_req).await.unwrap();
        assert_eq!(delete_resp.status(), StatusCode::OK);
        // google.protobuf.Empty in ProtoJSON: `{}`, typed like every other
        // success, so a client that parses the body gets a document.
        assert_eq!(
            delete_resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/a2a+json"
        );
        let body = delete_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({})
        );

        let list_req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/t1/pushNotificationConfigs")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let list_resp = app.oneshot(list_req).await.unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let body = list_resp.into_body().collect().await.unwrap().to_bytes();
        let payload =
            serde_json::from_slice::<ListTaskPushNotificationConfigsResponse>(&body).unwrap();
        assert!(payload.configs.is_empty());
    }

    #[tokio::test]
    async fn test_list_tasks_with_query_params() {
        let app = make_app();
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks?contextId=c1&pageSize=5&pageToken=&historyLength=3&includeArtifacts=true&statusTimestampAfter=2025-01-01T00:00:00Z")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// The 1.1 query fields reach the handler; `TASK_VIEW_UNSPECIFIED` is no
    /// view. GetTask and subscribe share a route, and each ignores the other's
    /// parameters, even malformed ones.
    #[tokio::test]
    async fn test_1_1_query_fields_reach_the_handler() {
        for (uri, method, expected) in [
            (
                "/tasks/t1?currentGeneration=3&view=TASK_VIEW_SUMMARY",
                "get_task",
                (Some(3), Some(TaskView::Summary)),
            ),
            (
                "/tasks/t1?view=TASK_VIEW_UNSPECIFIED",
                "get_task",
                (None, None),
            ),
            (
                "/tasks?view=TASK_VIEW_FULL",
                "list_tasks",
                (None, Some(TaskView::Full)),
            ),
            (
                "/tasks/t1:subscribe?lastSeenGeneration=7&view=TASK_VIEW_PARTIAL&currentGeneration=x",
                "subscribe_to_task",
                (Some(7), None),
            ),
            ("/tasks/t1?lastSeenGeneration=x", "get_task", (None, None)),
        ] {
            let (handler, _) = CapturingHandler::new();
            let req = Request::builder()
                .uri(uri)
                .header("a2a-version", "1.0")
                .body(Body::empty())
                .unwrap();
            let resp = rest_router(handler.clone()).oneshot(req).await.unwrap();
            let _ = resp.into_body().collect().await.unwrap();
            assert_eq!(
                handler.take_generation_and_view(method),
                Some(expected),
                "{uri}"
            );
        }

        for (uri, method) in [
            ("/tasks/t1?view=TASK_VIEW_PARTIAL", "get_task"),
            (
                "/tasks/t1:subscribe?lastSeenGeneration=x",
                "subscribe_to_task",
            ),
        ] {
            let (handler, _) = CapturingHandler::new();
            let req = Request::builder()
                .uri(uri)
                .header("a2a-version", "1.0")
                .body(Body::empty())
                .unwrap();
            let resp = rest_router(handler.clone()).oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(handler.take_generation_and_view(method), None, "{uri}");
        }
    }

    /// A send's `taskView` reaches the handler, as do the query views above.
    #[tokio::test]
    async fn test_task_view_of_a_send_reaches_the_handler() {
        let message = r#""message":{"messageId":"m1","role":"ROLE_USER","parts":[{"text":"hi"}]}"#;
        for (uri, called, view, expected) in [
            (
                REST_SEND_MESSAGE_PATH,
                "send_message",
                "TASK_VIEW_SUMMARY",
                Some(TaskView::Summary),
            ),
            (
                REST_STREAM_MESSAGE_PATH,
                "send_streaming_message",
                "TASK_VIEW_FULL",
                Some(TaskView::Full),
            ),
            (
                REST_SEND_MESSAGE_PATH,
                "send_message",
                "TASK_VIEW_UNSPECIFIED",
                None,
            ),
        ] {
            let (handler, _) = CapturingHandler::supporting(&[A2AVersion::V1_0, A2AVersion::V1_1]);
            let body = format!(r#"{{{message},"configuration":{{"taskView":"{view}"}}}}"#);
            let req = Request::builder()
                .uri(uri)
                .method("POST")
                .header("content-type", "application/json")
                .header("a2a-version", "1.1")
                .body(Body::from(body))
                .unwrap();
            let resp = rest_router(handler.clone()).oneshot(req).await.unwrap();
            let _ = resp.into_body().collect().await.unwrap();
            let captured = handler
                .take_generation_and_view(called)
                .map(|(_, view)| view);
            assert_eq!(captured, Some(expected), "{uri} {view}");
        }
    }

    /// Following `nextPageToken` visits every task once; a token the server
    /// did not issue is a 400.
    #[tokio::test]
    async fn test_list_tasks_walks_pages_by_cursor() {
        let app = make_app();
        for n in 0..3 {
            let body = serde_json::json!({
                "message": {"messageId": format!("m{n}"), "role": "ROLE_USER", "parts": [{"text": "hi"}]}
            });
            let req = Request::builder()
                .header("a2a-version", "1.0")
                .uri(REST_SEND_MESSAGE_PATH)
                .method("POST")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap();
            assert_eq!(
                app.clone().oneshot(req).await.unwrap().status(),
                StatusCode::OK
            );
        }

        let mut seen = Vec::new();
        let mut token = String::new();
        loop {
            let req = Request::builder()
                .header("a2a-version", "1.0")
                .uri(format!("/tasks?pageSize=2&pageToken={token}"))
                .method("GET")
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let payload: ListTasksResponse =
                protojson_conv::from_value(serde_json::from_slice(&body).unwrap()).unwrap();
            seen.extend(payload.tasks.into_iter().map(|t| t.id));
            if payload.next_page_token.is_empty() {
                break;
            }
            token = payload.next_page_token;
        }
        let mut unique = seen.clone();
        unique.sort();
        unique.dedup();
        assert_eq!((seen.len(), unique.len()), (3, 3), "{seen:?}");

        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks?pageToken=2")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.oneshot(req).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }

    /// `TASK_STATE_UNSPECIFIED` is the proto's default for an unset
    /// `status`: no filter, as the other bindings treat it, not a filter
    /// no task can match.
    #[tokio::test]
    async fn test_list_tasks_status_unspecified_is_no_filter() {
        let app = make_app();
        let body = serde_json::json!({
            "message": {"messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "hello"}]}
        });
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri(REST_SEND_MESSAGE_PATH)
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::OK
        );

        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks?status=TASK_STATE_UNSPECIFIED")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["totalSize"], 1, "{payload}");
    }

    #[tokio::test]
    async fn test_list_tasks_invalid_status_returns_bad_request() {
        let app = make_app();
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks?status=invalid")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["error"]["message"], "invalid status filter");
    }

    #[tokio::test]
    async fn test_send_message_propagates_headers_as_service_params() {
        let (handler, captured) = CapturingHandler::new();
        let app = rest_router(handler);

        let body = serde_json::json!({
            "message": {
                "messageId": "m1",
                "role": "ROLE_USER",
                "parts": [{"text": "hi"}]
            }
        });
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri(REST_SEND_MESSAGE_PATH)
            .method("POST")
            .header("content-type", "application/json")
            .header("authorization", "Bearer test-token-abc")
            .header("x-tenant-id", "acme")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let _ = app.oneshot(req).await.unwrap();

        assert_header_captured(
            &captured,
            "send_message",
            "authorization",
            "Bearer test-token-abc",
        );
        assert_header_captured(&captured, "send_message", "x-tenant-id", "acme");
    }

    /// A live call whose body is not JSON fails like any other, and a handler
    /// that does not serve live messaging refuses both kinds of call.
    #[tokio::test]
    async fn test_live_calls_that_cannot_be_served_fail_as_a2a_json() {
        let (handler, _) = CapturingHandler::new();
        let message = r#"{"role":"ROLE_USER","messageId":"m","taskId":"t","parts":[]}"#;
        let uplink = format!(r#"{{"request":{{"message":{message}}}}}"#);
        let calls = [
            ("{not json", 400),
            (r#"{"subscribe":{"id":"t"}}"#, 501),
            (uplink.as_str(), 501),
        ];
        for (body, status) in calls {
            let req = Request::builder()
                .header("a2a-version", "1.0")
                .uri(REST_LIVE_MESSAGE_PATH)
                .method("POST")
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap();
            let resp = rest_router(handler.clone()).oneshot(req).await.unwrap();
            assert_eq!(resp.status(), status, "{body}");
            let content_type = resp.headers().get("content-type").unwrap();
            assert_eq!(content_type, "application/a2a+json", "{body}");
        }
    }

    #[tokio::test]
    async fn test_stream_message_propagates_headers_as_service_params() {
        let (handler, captured) = CapturingHandler::new();
        let app = rest_router(handler);

        let body = serde_json::json!({
            "message": {
                "messageId": "m1",
                "role": "ROLE_USER",
                "parts": [{"text": "hi"}]
            }
        });
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri(REST_STREAM_MESSAGE_PATH)
            .method("POST")
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .header("authorization", "Bearer streaming-token")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        // Drain the SSE body to ensure the handler has been fully driven.
        let _ = resp.into_body().collect().await.unwrap().to_bytes();

        assert_header_captured(
            &captured,
            "send_streaming_message",
            "authorization",
            "Bearer streaming-token",
        );
    }

    #[tokio::test]
    async fn test_get_task_propagates_headers_as_service_params() {
        let (handler, captured) = CapturingHandler::new();
        let app = rest_router(handler);
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/some-id")
            .method("GET")
            .header("authorization", "Bearer get-task-token")
            .header("x-tenant-id", "acme")
            .body(Body::empty())
            .unwrap();
        let _ = app.oneshot(req).await.unwrap();
        assert_header_captured(
            &captured,
            "get_task",
            "authorization",
            "Bearer get-task-token",
        );
        assert_header_captured(&captured, "get_task", "x-tenant-id", "acme");
    }

    #[tokio::test]
    async fn test_list_tasks_propagates_headers_as_service_params() {
        let (handler, captured) = CapturingHandler::new();
        let app = rest_router(handler);
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks")
            .method("GET")
            .header("authorization", "Bearer list-tasks-token")
            .body(Body::empty())
            .unwrap();
        let _ = app.oneshot(req).await.unwrap();
        assert_header_captured(
            &captured,
            "list_tasks",
            "authorization",
            "Bearer list-tasks-token",
        );
    }

    #[tokio::test]
    async fn test_cancel_task_propagates_headers_as_service_params() {
        let (handler, captured) = CapturingHandler::new();
        let app = rest_router(handler);
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/some-id:cancel")
            .method("POST")
            .header("authorization", "Bearer cancel-token")
            .body(Body::empty())
            .unwrap();
        let _ = app.oneshot(req).await.unwrap();
        assert_header_captured(
            &captured,
            "cancel_task",
            "authorization",
            "Bearer cancel-token",
        );
    }

    #[tokio::test]
    async fn test_cancel_task_legacy_propagates_headers_as_service_params() {
        // /tasks/{id}/cancel routes through handle_cancel_task_legacy.
        let (handler, captured) = CapturingHandler::new();
        let app = rest_router(handler);
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/some-id/cancel")
            .method("POST")
            .header("authorization", "Bearer cancel-legacy-token")
            .body(Body::empty())
            .unwrap();
        let _ = app.oneshot(req).await.unwrap();
        assert_header_captured(
            &captured,
            "cancel_task",
            "authorization",
            "Bearer cancel-legacy-token",
        );
    }

    #[tokio::test]
    async fn test_create_push_config_propagates_headers_as_service_params() {
        let (handler, captured) = CapturingHandler::new();
        let app = rest_router(handler);
        let body = serde_json::json!({
            "id": "cfg1",
            "url": "http://example.com/callback"
        });
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/t1/pushNotificationConfigs")
            .method("POST")
            .header("content-type", "application/json")
            .header("authorization", "Bearer push-create-token")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let _ = app.oneshot(req).await.unwrap();
        assert_header_captured(
            &captured,
            "create_push_config",
            "authorization",
            "Bearer push-create-token",
        );
    }

    #[tokio::test]
    async fn test_list_push_configs_propagates_headers_as_service_params() {
        let (handler, captured) = CapturingHandler::new();
        let app = rest_router(handler);
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/t1/pushNotificationConfigs")
            .method("GET")
            .header("authorization", "Bearer push-list-token")
            .body(Body::empty())
            .unwrap();
        let _ = app.oneshot(req).await.unwrap();
        assert_header_captured(
            &captured,
            "list_push_configs",
            "authorization",
            "Bearer push-list-token",
        );
    }

    #[tokio::test]
    async fn test_get_push_config_propagates_headers_as_service_params() {
        let (handler, captured) = CapturingHandler::new();
        let app = rest_router(handler);
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/t1/pushNotificationConfigs/cfg1")
            .method("GET")
            .header("authorization", "Bearer push-get-token")
            .body(Body::empty())
            .unwrap();
        let _ = app.oneshot(req).await.unwrap();
        assert_header_captured(
            &captured,
            "get_push_config",
            "authorization",
            "Bearer push-get-token",
        );
    }

    #[tokio::test]
    async fn test_delete_push_config_propagates_headers_as_service_params() {
        let (handler, captured) = CapturingHandler::new();
        let app = rest_router(handler);
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/t1/pushNotificationConfigs/cfg1")
            .method("DELETE")
            .header("authorization", "Bearer push-delete-token")
            .body(Body::empty())
            .unwrap();
        let _ = app.oneshot(req).await.unwrap();
        assert_header_captured(
            &captured,
            "delete_push_config",
            "authorization",
            "Bearer push-delete-token",
        );
    }

    #[tokio::test]
    async fn test_get_extended_agent_card_propagates_headers_as_service_params() {
        let (handler, captured) = CapturingHandler::new();
        let app = rest_router(handler);
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri(REST_EXTENDED_AGENT_CARD_PATH)
            .method("GET")
            .header("authorization", "Bearer card-token")
            .body(Body::empty())
            .unwrap();
        let _ = app.oneshot(req).await.unwrap();
        assert_header_captured(
            &captured,
            "get_extended_agent_card",
            "authorization",
            "Bearer card-token",
        );
    }

    #[tokio::test]
    async fn test_subscribe_to_task_propagates_headers_as_service_params() {
        let (handler, captured) = CapturingHandler::new();
        let app = rest_router(handler);
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/some-id:subscribe")
            .method("GET")
            .header("authorization", "Bearer subscribe-token")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let _ = resp.into_body().collect().await.unwrap().to_bytes();
        assert_header_captured(
            &captured,
            "subscribe_to_task",
            "authorization",
            "Bearer subscribe-token",
        );
    }

    #[tokio::test]
    async fn test_subscribe_to_task_legacy_propagates_headers_as_service_params() {
        // /tasks/{id}/subscribe routes through handle_subscribe_to_task_legacy.
        let (handler, captured) = CapturingHandler::new();
        let app = rest_router(handler);
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri("/tasks/some-id/subscribe")
            .method("GET")
            .header("authorization", "Bearer subscribe-legacy-token")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let _ = resp.into_body().collect().await.unwrap().to_bytes();
        assert_header_captured(
            &captured,
            "subscribe_to_task",
            "authorization",
            "Bearer subscribe-legacy-token",
        );
    }

    #[tokio::test]
    async fn test_get_task_with_history_length() {
        // First create a task, then get it with historyLength
        let app = make_app();
        // Create task via send_message
        let body = serde_json::json!({
            "message": {
                "messageId": "m1",
                "role": "ROLE_USER",
                "parts": [{"text": "hello"}]
            }
        });
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri(REST_SEND_MESSAGE_PATH)
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp_body = resp.into_body().collect().await.unwrap().to_bytes();
        let send_resp: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        let task_id = send_resp["task"]["id"].as_str().unwrap();

        let app = make_app();
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri(format!("/tasks/{}?historyLength=5", task_id))
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        // Each make_app() creates a new store, so this will be not found
        assert!(resp.status() == StatusCode::OK || resp.status() == StatusCode::NOT_FOUND);
    }

    /// The REST binding is bounded by the same limit as JSON-RPC: an
    /// oversized body is rejected at the framework boundary, before any
    /// handler runs.
    #[tokio::test]
    async fn test_request_body_over_the_limit_is_rejected() {
        let app = make_app();
        let oversized = Body::from("x".repeat(crate::jsonrpc::MAX_REQUEST_BODY_BYTES + 1));
        let req = Request::builder()
            .header("a2a-version", "1.0")
            .uri(REST_SEND_MESSAGE_PATH)
            .method("POST")
            .header("content-type", "application/json")
            .body(oversized)
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    async fn send_message_with_version(uri: &str, version: Option<&str>) -> Response {
        let body = serde_json::json!({
            "message": {"messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "hi"}]}
        });
        let mut req = Request::builder()
            .uri(uri)
            .method("POST")
            .header("content-type", "application/json");
        if let Some(version) = version {
            req = req.header("a2a-version", version);
        }
        let req = req.body(Body::from(body.to_string())).unwrap();
        make_app().oneshot(req).await.unwrap()
    }

    async fn assert_version_not_supported(resp: Response) {
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            payload["error"]["status"], "FAILED_PRECONDITION",
            "{payload}"
        );
        assert_eq!(
            payload["error"]["details"][0]["reason"], "VERSION_NOT_SUPPORTED",
            "{payload}"
        );
    }

    #[tokio::test]
    async fn test_unsupported_a2a_version_is_rejected() {
        // §3.6.2, §6.4: same rejection as JSON-RPC, in REST's error shape.
        let resp = send_message_with_version(REST_SEND_MESSAGE_PATH, Some("99.0")).await;
        assert_version_not_supported(resp).await;
    }

    #[tokio::test]
    async fn test_missing_a2a_version_is_rejected() {
        // §3.6.2: an absent A2A-Version is "0.3", which this server does not
        // implement -- on every route, not only SendMessage.
        let resp = send_message_with_version(REST_SEND_MESSAGE_PATH, None).await;
        assert_version_not_supported(resp).await;

        let req = Request::builder()
            .uri("/tasks/t1")
            .body(Body::empty())
            .unwrap();
        assert_version_not_supported(make_app().oneshot(req).await.unwrap()).await;
    }

    #[tokio::test]
    async fn test_a2a_version_query_parameter_is_accepted() {
        // §3.6.1: a client MAY send the version as a request parameter.
        let uri = format!("{REST_SEND_MESSAGE_PATH}?A2A-Version=1.0");
        let resp = send_message_with_version(&uri, None).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let uri = format!("{REST_SEND_MESSAGE_PATH}?A2A-Version=99.0");
        assert_version_not_supported(send_message_with_version(&uri, None).await).await;
    }

    /// §3.6.2: a 1.1 request is refused until the handler serves 1.1. Then
    /// the negotiated version reaches the handler, from the header or from
    /// the query string, which used to be checked and then dropped.
    #[tokio::test]
    async fn test_version_negotiation_reaches_the_handler() {
        let get = |handler: Arc<CapturingHandler>, uri: &str, header: Option<&str>| {
            let mut req = Request::builder().uri(uri);
            if let Some(version) = header {
                req = req.header("a2a-version", version);
            }
            let req = req.body(Body::empty()).unwrap();
            async move { rest_router(handler).oneshot(req).await.unwrap() }
        };

        let (default, _) = CapturingHandler::new();
        assert_version_not_supported(get(default.clone(), "/tasks/t1", Some("1.1")).await).await;
        assert_eq!(default.take_context("get_task"), None);

        let (both, captured) = CapturingHandler::supporting(&[A2AVersion::V1_0, A2AVersion::V1_1]);
        for (uri, header, version) in [
            ("/tasks/t1", Some("1.1"), A2AVersion::V1_1),
            ("/tasks/t1?A2A-Version=1.1", None, A2AVersion::V1_1),
            ("/tasks/t1?A2A-Version=1.1", Some("1.0"), A2AVersion::V1_0),
        ] {
            let resp = get(both.clone(), uri, header).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri} {header:?}");
            assert_eq!(
                both.take_context("get_task"),
                Some((methods::GET_TASK.to_owned(), version)),
                "{uri} {header:?}"
            );
        }
        assert_header_captured(&captured, "get_task", "a2a-version", "1.0");
    }

    /// Input axum rejects before a handler runs gets the google.rpc.Status
    /// body and the `application/a2a+json` media type of every other REST
    /// error (§11.6), not axum's plain-text rejection.
    #[tokio::test]
    async fn test_extractor_rejections_answer_google_rpc_status() {
        let requests = [
            Request::builder()
                .uri("/tasks/t1?historyLength=abc")
                .method("GET")
                .header("a2a-version", "1.0")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .uri("/tasks?pageSize=x")
                .method("GET")
                .header("a2a-version", "1.0")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .uri(REST_SEND_MESSAGE_PATH)
                .method("POST")
                .header("a2a-version", "1.0")
                .header("content-type", "application/json")
                .body(Body::from("{"))
                .unwrap(),
            Request::builder()
                .uri(REST_SEND_MESSAGE_PATH)
                .method("POST")
                .header("a2a-version", "1.0")
                .body(Body::from("{}"))
                .unwrap(),
            Request::builder()
                .uri(REST_STREAM_MESSAGE_PATH)
                .method("POST")
                .header("a2a-version", "1.0")
                .header("content-type", "application/json")
                .body(Body::from("{"))
                .unwrap(),
            Request::builder()
                .uri("/tasks/t1/pushNotificationConfigs")
                .method("POST")
                .header("a2a-version", "1.0")
                .header("content-type", "application/json")
                .body(Body::from("{"))
                .unwrap(),
            Request::builder()
                .uri("/tasks/t1/pushNotificationConfigs?pageSize=x")
                .method("GET")
                .header("a2a-version", "1.0")
                .body(Body::empty())
                .unwrap(),
        ];
        for req in requests {
            let target = req.uri().to_string();
            let resp = make_app().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{target}");
            assert_eq!(
                resp.headers().get("content-type").unwrap(),
                "application/a2a+json",
                "{target}"
            );
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"]["code"], 400, "{target}");
            assert_eq!(body["error"]["status"], "INVALID_ARGUMENT", "{target}");
        }
    }

    /// Leaves each task WORKING, and records the metadata of the cancel it
    /// is asked to run.
    struct CancelMetadataExecutor(Arc<std::sync::Mutex<Option<HashMap<String, Value>>>>);

    fn status_stream(
        ctx: ExecutorContext,
        state: TaskState,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let update = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
            ctx.task_id,
            ctx.context_id,
            TaskStatus::new(state),
        ));
        Box::pin(futures::stream::once(async move { Ok(update) }))
    }

    impl crate::AgentExecutor for CancelMetadataExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            status_stream(ctx, TaskState::Working)
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            *self.0.lock().unwrap() = ctx.metadata.clone();
            status_stream(ctx, TaskState::Canceled)
        }
    }

    /// CancelTask maps the whole request to the body, so its metadata reaches
    /// the executor on both cancel paths; an empty body still cancels.
    #[tokio::test]
    async fn test_cancel_task_passes_body_metadata_to_the_executor() {
        for (action, body, expected) in [
            (":cancel", r#"{"metadata":{"reason":"user"}}"#, Some("user")),
            (
                "/cancel",
                r#"{"metadata":{"reason":"legacy"}}"#,
                Some("legacy"),
            ),
            (":cancel", "", None),
        ] {
            let seen = Arc::new(std::sync::Mutex::new(None));
            let app = rest_router(Arc::new(DefaultRequestHandler::new(
                CancelMetadataExecutor(seen.clone()),
                InMemoryTaskStore::new(),
            )));
            let send = serde_json::json!({
                "message": {"messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "hi"}]},
                "configuration": {"returnImmediately": true}
            });
            let req = Request::builder()
                .uri(REST_SEND_MESSAGE_PATH)
                .method("POST")
                .header("a2a-version", "1.0")
                .header("content-type", "application/json")
                .body(Body::from(send.to_string()))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            let sent = resp.into_body().collect().await.unwrap().to_bytes();
            let sent: Value = serde_json::from_slice(&sent).unwrap();
            let id = sent["task"]["id"].as_str().unwrap().to_owned();

            let uri = format!("/tasks/{id}{action}");
            let req = Request::builder()
                .uri(&uri)
                .method("POST")
                .header("a2a-version", "1.0")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{uri} {body}");
            let reason = seen
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|metadata| metadata.get("reason").cloned());
            assert_eq!(reason, expected.map(Value::from), "{uri} {body}");
        }
    }

    #[tokio::test]
    async fn test_cancel_task_rejects_a_body_that_is_not_a_request() {
        let req = Request::builder()
            .uri("/tasks/t1:cancel")
            .method("POST")
            .header("a2a-version", "1.0")
            .header("content-type", "application/json")
            .body(Body::from("{"))
            .unwrap();
        let resp = make_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// Every method is served on its proto `/{tenant}/…` binding as well, and
    /// the path tenant reaches the request; the plain binding has none.
    #[tokio::test]
    async fn test_every_method_is_routed_under_a_tenant() {
        let (handler, _) = CapturingHandler::new();
        let app = rest_router(handler.clone());
        let send = r#"{"message":{"messageId":"m1","role":"ROLE_USER","parts":[{"text":"hi"}]}}"#;
        let config = r#"{"url":"https://example.com/cb"}"#;
        for (method, uri, body, called, tenant) in [
            (
                "POST",
                "/acme/message:send",
                send,
                "send_message",
                Some("acme"),
            ),
            (
                "POST",
                "/acme/message:stream",
                send,
                "send_streaming_message",
                Some("acme"),
            ),
            ("GET", "/acme/tasks/t1", "", "get_task", Some("acme")),
            ("GET", "/acme/tasks", "", "list_tasks", Some("acme")),
            (
                "POST",
                "/acme/tasks/t1:cancel",
                "",
                "cancel_task",
                Some("acme"),
            ),
            (
                "GET",
                "/acme/tasks/t1:subscribe",
                "",
                "subscribe_to_task",
                Some("acme"),
            ),
            (
                "POST",
                "/acme/tasks/t1:subscribe",
                "",
                "subscribe_to_task",
                Some("acme"),
            ),
            (
                "POST",
                "/acme/tasks/t1/pushNotificationConfigs",
                config,
                "create_push_config",
                Some("acme"),
            ),
            (
                "GET",
                "/acme/tasks/t1/pushNotificationConfigs/c1",
                "",
                "get_push_config",
                Some("acme"),
            ),
            (
                "GET",
                "/acme/tasks/t1/pushNotificationConfigs",
                "",
                "list_push_configs",
                Some("acme"),
            ),
            (
                "DELETE",
                "/acme/tasks/t1/pushNotificationConfigs/c1",
                "",
                "delete_push_config",
                Some("acme"),
            ),
            (
                "GET",
                "/acme/extendedAgentCard",
                "",
                "get_extended_agent_card",
                Some("acme"),
            ),
            ("POST", REST_SEND_MESSAGE_PATH, send, "send_message", None),
        ] {
            let req = Request::builder()
                .uri(uri)
                .method(method)
                .header("a2a-version", "1.0")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                handler.take_tenant(called),
                Some(tenant.map(str::to_owned)),
                "{method} {uri}"
            );
        }
    }

    /// A tenant that fails to decode is a 400 on every route, like a task id
    /// that fails to decode, and never runs as the default tenant.
    #[tokio::test]
    async fn test_an_undecodable_tenant_is_rejected() {
        let (handler, _) = CapturingHandler::new();
        let app = rest_router(handler.clone());
        let send = r#"{"message":{"messageId":"m1","role":"ROLE_USER","parts":[{"text":"hi"}]}}"#;
        for (method, uri, body, called) in [
            ("POST", "/%FF/message:send", send, "send_message"),
            (
                "POST",
                "/%FF/message:stream",
                send,
                "send_streaming_message",
            ),
            ("GET", "/%FF/tasks", "", "list_tasks"),
            ("GET", "/%FF/tasks/t1", "", "get_task"),
            (
                "GET",
                "/%FF/extendedAgentCard",
                "",
                "get_extended_agent_card",
            ),
        ] {
            let req = Request::builder()
                .uri(uri)
                .method(method)
                .header("a2a-version", "1.0")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{method} {uri}");
            assert_eq!(handler.take_tenant(called), None, "{method} {uri}");
        }
    }

    /// A path tenant reaches the handler, also beside the same tenant in the
    /// body; a different body tenant is a 400 that names the field; the plain
    /// binding takes the body's.
    #[tokio::test]
    async fn test_path_and_body_tenant() {
        let (handler, _) = CapturingHandler::new();
        let app = rest_router(handler.clone());
        let send = r#"{"message":{"messageId":"m1","role":"ROLE_USER","parts":[{"text":"hi"}]}}"#;
        let send_acme = r#"{"tenant":"acme","message":{"messageId":"m1","role":"ROLE_USER","parts":[{"text":"hi"}]}}"#;
        let send_body = r#"{"tenant":"body","message":{"messageId":"m1","role":"ROLE_USER","parts":[{"text":"hi"}]}}"#;
        let cancel_acme = r#"{"tenant":"acme"}"#;
        let cancel_body = r#"{"tenant":"body"}"#;
        let config_acme = r#"{"tenant":"acme","url":"https://example.com/cb"}"#;
        let config_body = r#"{"tenant":"body","url":"https://example.com/cb"}"#;
        // `None`: a 400 and no handler call.
        for (uri, body, called, tenant) in [
            ("/acme/message:send", send, "send_message", Some("acme")),
            (
                "/acme/message:send",
                send_acme,
                "send_message",
                Some("acme"),
            ),
            ("/acme/message:send", send_body, "send_message", None),
            (
                REST_SEND_MESSAGE_PATH,
                send_body,
                "send_message",
                Some("body"),
            ),
            (
                "/acme/message:stream",
                send_acme,
                "send_streaming_message",
                Some("acme"),
            ),
            (
                "/acme/message:stream",
                send_body,
                "send_streaming_message",
                None,
            ),
            (
                REST_STREAM_MESSAGE_PATH,
                send_body,
                "send_streaming_message",
                Some("body"),
            ),
            ("/acme/tasks/t1:cancel", "", "cancel_task", Some("acme")),
            (
                "/acme/tasks/t1:cancel",
                cancel_acme,
                "cancel_task",
                Some("acme"),
            ),
            ("/acme/tasks/t1:cancel", cancel_body, "cancel_task", None),
            ("/tasks/t1:cancel", cancel_body, "cancel_task", Some("body")),
            (
                "/acme/tasks/t1/pushNotificationConfigs",
                config_acme,
                "create_push_config",
                Some("acme"),
            ),
            (
                "/acme/tasks/t1/pushNotificationConfigs",
                config_body,
                "create_push_config",
                None,
            ),
            (
                "/tasks/t1/pushNotificationConfigs",
                config_body,
                "create_push_config",
                Some("body"),
            ),
        ] {
            let req = Request::builder()
                .uri(uri)
                .method("POST")
                .header("a2a-version", "1.0")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status() == StatusCode::BAD_REQUEST,
                tenant.is_none(),
                "POST {uri} {body}"
            );
            assert_eq!(
                handler.take_tenant(called),
                tenant.map(|tenant| Some(tenant.to_owned())),
                "POST {uri} {body}"
            );
        }

        let req = Request::builder()
            .uri("/acme/tasks/t1:cancel")
            .method("POST")
            .header("a2a-version", "1.0")
            .header("content-type", "application/json")
            .body(Body::from(cancel_body))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let violation = &payload["error"]["details"][0]["fieldViolations"][0];
        assert_eq!(violation["field"], "tenant");
        assert_eq!(
            violation["description"],
            "tenant in the body (body) does not match the tenant in the path (acme)"
        );
    }
}

#[cfg(test)]
mod encoded_task_action_regression {
    use super::*;
    use crate::executor::ExecutorContext;
    use crate::handler::DefaultRequestHandler;
    use crate::task_store::InMemoryTaskStore;
    use crate::test_util::CapturingHandler;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    struct CustomTaskIdExecutor {
        state: TaskState,
    }

    impl crate::AgentExecutor for CustomTaskIdExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let task = Task::new(
                "foo:subscribe",
                ctx.context_id,
                TaskStatus::new(self.state.clone()),
            );
            Box::pin(futures::stream::once(async move {
                Ok(StreamResponse::Task(task))
            }))
        }

        fn cancel(
            &self,
            _ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            Box::pin(futures::stream::empty())
        }
    }

    #[tokio::test]
    async fn get_task_with_encoded_colon_emitted_by_executor() {
        let app = rest_router(Arc::new(DefaultRequestHandler::new(
            CustomTaskIdExecutor {
                state: TaskState::Completed,
            },
            InMemoryTaskStore::new(),
        )));
        let message = serde_json::json!({ "message": {
            "messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "hello"}]
        }});
        let request = Request::builder()
            .method("POST")
            .uri("/message:send")
            .header("a2a-version", "1.0")
            .header("content-type", "application/json")
            .body(Body::from(message.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body["task"]["id"], "foo:subscribe");

        let request = Request::builder()
            .uri("/tasks/foo%3Asubscribe")
            .header("a2a-version", "1.0")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body["id"], "foo:subscribe");
    }

    #[tokio::test]
    async fn cancel_task_with_encoded_colon_emitted_by_executor() {
        use crate::task_store::TaskStore;

        let store = InMemoryTaskStore::new();
        store
            .create(&Task::new(
                "foo",
                "unrelated",
                TaskStatus::new(TaskState::InputRequired),
            ))
            .await
            .unwrap();
        let app = rest_router(Arc::new(DefaultRequestHandler::new(
            CustomTaskIdExecutor {
                state: TaskState::InputRequired,
            },
            store,
        )));
        let message = serde_json::json!({ "message": {
            "messageId": "m-cancel", "role": "ROLE_USER", "parts": [{"text": "hello"}]
        }});
        let request = Request::builder()
            .method("POST")
            .uri("/message:send")
            .header("a2a-version", "1.0")
            .header("content-type", "application/json")
            .body(Body::from(message.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body["task"]["id"], "foo:subscribe");

        let request = Request::builder()
            .method("POST")
            .uri("/tasks/foo%3Asubscribe:cancel")
            .header("a2a-version", "1.0")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body["id"], "foo:subscribe");
        assert_eq!(body["status"]["state"], "TASK_STATE_CANCELED");

        for (uri, id, state) in [
            (
                "/tasks/foo%3Asubscribe",
                "foo:subscribe",
                "TASK_STATE_CANCELED",
            ),
            ("/tasks/foo", "foo", "TASK_STATE_INPUT_REQUIRED"),
        ] {
            let request = Request::builder()
                .uri(uri)
                .header("a2a-version", "1.0")
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body: Value =
                serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(body["id"], id);
            assert_eq!(body["status"]["state"], state);
        }
    }

    #[tokio::test]
    async fn encoded_action_suffix_is_part_of_id() {
        for (uri, id) in [
            ("/tasks/foo%3Asubscribe", "foo:subscribe"),
            ("/tasks/foo%3As%75bscribe", "foo:subscribe"),
            ("/tasks/foo%3asubscribe?historyLength=1", "foo:subscribe"),
            ("/tasks/foo%253Asubscribe", "foo%3Asubscribe"),
        ] {
            let (handler, _) = CapturingHandler::new();
            let req = Request::builder()
                .uri(uri)
                .header("a2a-version", "1.0")
                .body(Body::empty())
                .unwrap();
            let _ = rest_router(handler.clone()).oneshot(req).await.unwrap();
            assert!(
                handler.take_tenant("get_task").is_some(),
                "{uri}: not dispatched to get_task"
            );
            assert_eq!(handler.take_id("get_task").as_deref(), Some(id));
            assert!(
                handler.take_tenant("subscribe_to_task").is_none(),
                "{uri}: dispatched to subscribe"
            );
        }
    }

    #[tokio::test]
    async fn unencoded_action_suffix_subscribes() {
        for (uri, id) in [
            ("/tasks/foo:subscribe", "foo"),
            ("/tasks/foo:s%75bscribe", "foo"),
            ("/tasks/foo%3Asubscribe:s%75bscribe", "foo:subscribe"),
            ("/tasks/foo%3Asubscribe:subscribe", "foo:subscribe"),
            (
                "/tenant/tasks/foo%3Asubscribe:subscribe?x=y",
                "foo:subscribe",
            ),
        ] {
            let (handler, _) = CapturingHandler::new();
            let req = Request::builder()
                .uri(uri)
                .header("a2a-version", "1.0")
                .body(Body::empty())
                .unwrap();
            let _ = rest_router(handler.clone()).oneshot(req).await.unwrap();
            assert!(
                handler.take_tenant("subscribe_to_task").is_some(),
                "{uri}: not dispatched to subscribe"
            );
            assert_eq!(handler.take_id("subscribe_to_task").as_deref(), Some(id));
        }
    }

    #[tokio::test]
    async fn post_encoded_action_suffix_does_not_cancel_other_task() {
        for uri in [
            "/tasks/foo%3Acancel",
            "/tasks/foo%3Ac%61ncel",
            "/tenant/tasks/foo%3acancel?x=y",
            "/tasks/foo%253Acancel",
        ] {
            let (handler, _) = CapturingHandler::new();
            let req = Request::builder()
                .method("POST")
                .uri(uri)
                .header("a2a-version", "1.0")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap();
            let _ = rest_router(handler.clone()).oneshot(req).await.unwrap();
            assert!(
                handler.take_tenant("cancel_task").is_none(),
                "{uri}: incorrectly cancelled a different task"
            );
        }
    }

    #[tokio::test]
    async fn post_literal_action_suffix_cancels() {
        for (uri, id) in [
            ("/tasks/foo:cancel", "foo"),
            ("/tasks/foo:c%61ncel", "foo"),
            ("/tenant/tasks/foo%3Acancel:c%61ncel?x=y", "foo:cancel"),
            ("/tenant/tasks/foo%3Acancel:cancel?x=y", "foo:cancel"),
        ] {
            let (handler, _) = CapturingHandler::new();
            let req = Request::builder()
                .method("POST")
                .uri(uri)
                .header("a2a-version", "1.0")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap();
            let _ = rest_router(handler.clone()).oneshot(req).await.unwrap();
            assert!(
                handler.take_tenant("cancel_task").is_some(),
                "{uri}: not dispatched to cancel"
            );
            assert_eq!(handler.take_id("cancel_task").as_deref(), Some(id));
        }
    }

    #[tokio::test]
    async fn post_subscribe_requires_literal_suffix_and_preserves_id() {
        for (uri, expected) in [
            ("/tasks/foo%3Asubscribe", None),
            ("/tasks/foo%253Asubscribe", None),
            ("/tasks/foo:s%75bscribe", Some("foo")),
            (
                "/tasks/foo%3Asubscribe:subscribe?x=y",
                Some("foo:subscribe"),
            ),
        ] {
            let (handler, _) = CapturingHandler::new();
            let req = Request::builder()
                .method("POST")
                .uri(uri)
                .header("a2a-version", "1.0")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap();
            let _ = rest_router(handler.clone()).oneshot(req).await.unwrap();
            assert_eq!(
                handler.take_id("subscribe_to_task").as_deref(),
                expected,
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn routing_works_under_nested_base_path() {
        for (uri, method, id) in [
            (
                "/a2a/tasks/foo%3Asubscribe?x=:subscribe",
                "get_task",
                "foo:subscribe",
            ),
            (
                "/a2a/tasks/foo%3Asubscribe:subscribe",
                "subscribe_to_task",
                "foo:subscribe",
            ),
        ] {
            let (handler, _) = CapturingHandler::new();
            let app = axum::Router::new().nest("/a2a", rest_router(handler.clone()));
            let req = Request::builder()
                .uri(uri)
                .header("a2a-version", "1.0")
                .body(Body::empty())
                .unwrap();
            let _ = app.oneshot(req).await.unwrap();
            assert_eq!(handler.take_id(method).as_deref(), Some(id), "{uri}");
        }
    }
}
