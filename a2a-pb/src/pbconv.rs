// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Conversion functions between native `a2a` types and proto-generated types.
//!
//! These functions handle the mapping between the hand-written serde types
//! in the `a2a` crate and the prost-generated types from `a2a.proto`.
//!
//! The 1.0 fields that 1.1 deprecates are still read and written, beside
//! their replacements.
#![allow(deprecated)]

use crate::proto;
use a2a::A2AError;
use a2a::FieldViolation;
use a2a::agent_card::*;
use a2a::event::*;
use a2a::types::*;
use prost_types;
use serde_json::Value;
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Struct / Value / Timestamp helpers
// ---------------------------------------------------------------------------

/// Convert a `serde_json::Value` map to a `prost_types::Struct`.
pub fn to_proto_struct(value: &HashMap<String, Value>) -> prost_types::Struct {
    prost_types::Struct {
        fields: value
            .iter()
            .map(|(k, v)| (k.clone(), json_value_to_proto_value(v)))
            .collect(),
    }
}

/// Convert a `prost_types::Struct` to a `serde_json::Value` map.
pub fn from_proto_struct(s: &prost_types::Struct) -> HashMap<String, Value> {
    s.fields
        .iter()
        .map(|(k, v)| (k.clone(), proto_value_to_json_value(v)))
        .collect()
}

/// Convert a `serde_json::Value` to `prost_types::Value`.
pub fn json_value_to_proto_value(v: &Value) -> prost_types::Value {
    use prost_types::value::Kind;
    prost_types::Value {
        kind: Some(match v {
            Value::Null => Kind::NullValue(0),
            Value::Bool(b) => Kind::BoolValue(*b),
            Value::Number(n) => Kind::NumberValue(n.as_f64().unwrap_or(0.0)),
            Value::String(s) => Kind::StringValue(s.clone()),
            Value::Array(arr) => Kind::ListValue(prost_types::ListValue {
                values: arr.iter().map(json_value_to_proto_value).collect(),
            }),
            Value::Object(map) => Kind::StructValue(prost_types::Struct {
                fields: map
                    .iter()
                    .map(|(k, v)| (k.clone(), json_value_to_proto_value(v)))
                    .collect(),
            }),
        }),
    }
}

/// Convert a `prost_types::Value` to `serde_json::Value`.
pub fn proto_value_to_json_value(v: &prost_types::Value) -> Value {
    use prost_types::value::Kind;
    match &v.kind {
        Some(Kind::NullValue(_)) => Value::Null,
        Some(Kind::BoolValue(b)) => Value::Bool(*b),
        Some(Kind::NumberValue(n)) => json_number(*n).map(Value::Number).unwrap_or(Value::Null),
        Some(Kind::StringValue(s)) => Value::String(s.clone()),
        Some(Kind::ListValue(list)) => {
            Value::Array(list.values.iter().map(proto_value_to_json_value).collect())
        }
        Some(Kind::StructValue(s)) => {
            let map: serde_json::Map<String, Value> = s
                .fields
                .iter()
                .map(|(k, v)| (k.clone(), proto_value_to_json_value(v)))
                .collect();
            Value::Object(map)
        }
        None => Value::Null,
    }
}

/// `google.protobuf.Value` holds every number as a double, so an integer such
/// as `3600` arrives as `3600.0`. A whole number within ±2^53, where a double
/// is exact, is given back as an integer so it still deserializes into one.
fn json_number(n: f64) -> Option<serde_json::Number> {
    const MAX_EXACT_INTEGER: f64 = 9_007_199_254_740_992.0;
    if n.fract() == 0.0 && n.abs() <= MAX_EXACT_INTEGER {
        Some((n as i64).into())
    } else {
        serde_json::Number::from_f64(n)
    }
}

/// Lowest `seconds` a `google.protobuf.Timestamp` may carry: `0001-01-01T00:00:00Z`.
const PROTO_TIMESTAMP_MIN_SECONDS: i64 = -62_135_596_800;
/// Highest `seconds` a `google.protobuf.Timestamp` may carry: `9999-12-31T23:59:59Z`.
const PROTO_TIMESTAMP_MAX_SECONDS: i64 = 253_402_300_799;

/// Convert `chrono::DateTime<Utc>` to `prost_types::Timestamp`.
///
/// Returns `None` when `dt` falls outside the range `google.protobuf.Timestamp`
/// is defined for (`0001-01-01T00:00:00Z` .. `9999-12-31T23:59:59.999999999Z`).
/// `chrono::DateTime` represents a wider range; passing such a value through
/// unconditionally produces protojson this crate's own deserializer then
/// rejects, so it is rejected here rather than converted.
/// ([`from_proto_timestamp`] is also fallible, but only on chrono's own
/// wider bounds, so a wire timestamp outside the protobuf range is still
/// accepted rather than rejected symmetrically.)
pub fn to_proto_timestamp(dt: &chrono::DateTime<chrono::Utc>) -> Option<prost_types::Timestamp> {
    let seconds = dt.timestamp();
    if !(PROTO_TIMESTAMP_MIN_SECONDS..=PROTO_TIMESTAMP_MAX_SECONDS).contains(&seconds) {
        return None;
    }
    Some(prost_types::Timestamp {
        seconds,
        nanos: dt.timestamp_subsec_nanos() as i32,
    })
}

/// Convert `prost_types::Timestamp` to `chrono::DateTime<Utc>`.
pub fn from_proto_timestamp(ts: &prost_types::Timestamp) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::from_timestamp(ts.seconds, ts.nanos as u32)
}

fn opt_metadata_to_proto(meta: &Option<HashMap<String, Value>>) -> Option<prost_types::Struct> {
    meta.as_ref().map(to_proto_struct)
}

fn opt_metadata_from_proto(s: &Option<prost_types::Struct>) -> Option<HashMap<String, Value>> {
    s.as_ref().map(from_proto_struct)
}

// ---------------------------------------------------------------------------
// Invalid content
// ---------------------------------------------------------------------------
//
// A conversion from proto that finds a required field unset returns the field
// as a `FieldViolation` whose `field` is the JSON path from the message being
// converted (`message.parts[0]`). It is not an `A2AError` yet, because what it
// means depends on the reader: see `invalid_request` and `invalid_response`.

/// The error a server answers when a request fails conversion: the caller
/// sent the field, so it is `INVALID_PARAMS`.
pub fn invalid_request(violation: FieldViolation) -> A2AError {
    A2AError::invalid_params(describe(&violation))
}

/// The error a client reports when a response fails conversion: the request
/// was fine and the peer answered with invalid content, so it is
/// `INTERNAL_ERROR`, the code the JSON-RPC and HTTP+JSON clients give a
/// response they cannot decode. Only the code is shared: those clients word
/// the message themselves.
pub fn invalid_response(violation: FieldViolation) -> A2AError {
    A2AError::internal(format!("invalid response: {}", describe(&violation)))
}

/// `field: description`, or the description alone for the converted message
/// itself.
pub(crate) fn describe(violation: &FieldViolation) -> String {
    if violation.field.is_empty() {
        violation.description.clone()
    } else {
        format!("{}: {}", violation.field, violation.description)
    }
}

fn required(field: &str) -> FieldViolation {
    FieldViolation::new(field, "is required")
}

/// Moves a violation found inside `field` under that field's path.
fn within(field: impl std::fmt::Display, inner: FieldViolation) -> FieldViolation {
    FieldViolation::new(
        if inner.field.is_empty() {
            field.to_string()
        } else {
            format!("{field}.{}", inner.field)
        },
        inner.description,
    )
}

/// Converts a repeated field, naming the element a violation was found in.
fn each<P, T>(
    field: &str,
    items: &[P],
    convert: impl Fn(&P) -> Result<T, FieldViolation>,
) -> Result<Vec<T>, FieldViolation> {
    items
        .iter()
        .enumerate()
        .map(|(index, item)| convert(item).map_err(|v| within(format!("{field}[{index}]"), v)))
        .collect()
}

fn empty_to_none(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn non_positive_to_none(value: Option<i32>) -> Option<i32> {
    value.filter(|value| *value > 0)
}

/// A generation of 0 is one the sender does not implement (spec §3.2.7).
fn zero_to_none(value: i64) -> Option<i64> {
    (value != 0).then_some(value)
}

// ---------------------------------------------------------------------------
// TaskView
// ---------------------------------------------------------------------------

pub fn to_proto_task_view(v: Option<TaskView>) -> i32 {
    match v {
        Some(TaskView::Full) => proto::TaskView::Full as i32,
        Some(TaskView::Summary) => proto::TaskView::Summary as i32,
        // Unset, and a view added after this conversion: the default applies.
        _ => proto::TaskView::Unspecified as i32,
    }
}

/// An unknown view, like an rc `timeline_length` read as one, is no view.
pub fn from_proto_task_view(v: i32) -> Option<TaskView> {
    match proto::TaskView::try_from(v) {
        Ok(proto::TaskView::Full) => Some(TaskView::Full),
        Ok(proto::TaskView::Summary) => Some(TaskView::Summary),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Role
// ---------------------------------------------------------------------------

pub fn to_proto_role(r: &Role) -> i32 {
    match r {
        Role::Unspecified => proto::Role::Unspecified as i32,
        Role::User => proto::Role::User as i32,
        Role::Agent => proto::Role::Agent as i32,
        // A role added after this conversion has no proto value yet.
        _ => proto::Role::Unspecified as i32,
    }
}

pub fn from_proto_role(v: i32) -> Role {
    match proto::Role::try_from(v) {
        Ok(proto::Role::User) => Role::User,
        Ok(proto::Role::Agent) => Role::Agent,
        _ => Role::Unspecified,
    }
}

// ---------------------------------------------------------------------------
// TaskState
// ---------------------------------------------------------------------------

pub fn to_proto_task_state(s: &TaskState) -> i32 {
    match s {
        TaskState::Unspecified => proto::TaskState::Unspecified as i32,
        TaskState::Submitted => proto::TaskState::Submitted as i32,
        TaskState::Working => proto::TaskState::Working as i32,
        TaskState::Completed => proto::TaskState::Completed as i32,
        TaskState::Failed => proto::TaskState::Failed as i32,
        TaskState::Canceled => proto::TaskState::Canceled as i32,
        TaskState::InputRequired => proto::TaskState::InputRequired as i32,
        TaskState::Rejected => proto::TaskState::Rejected as i32,
        TaskState::AuthRequired => proto::TaskState::AuthRequired as i32,
        // A state added after this conversion has no proto value yet.
        _ => proto::TaskState::Unspecified as i32,
    }
}

pub fn from_proto_task_state(v: i32) -> TaskState {
    match proto::TaskState::try_from(v) {
        Ok(proto::TaskState::Submitted) => TaskState::Submitted,
        Ok(proto::TaskState::Working) => TaskState::Working,
        Ok(proto::TaskState::Completed) => TaskState::Completed,
        Ok(proto::TaskState::Failed) => TaskState::Failed,
        Ok(proto::TaskState::Canceled) => TaskState::Canceled,
        Ok(proto::TaskState::InputRequired) => TaskState::InputRequired,
        Ok(proto::TaskState::Rejected) => TaskState::Rejected,
        Ok(proto::TaskState::AuthRequired) => TaskState::AuthRequired,
        _ => TaskState::Unspecified,
    }
}

// ---------------------------------------------------------------------------
// Part
// ---------------------------------------------------------------------------

pub fn to_proto_part(p: &Part) -> proto::Part {
    let content = match &p.content {
        PartContent::Text(t) => Some(proto::part::Content::Text(t.clone())),
        PartContent::Raw(r) => Some(proto::part::Content::Raw(r.clone())),
        PartContent::Url(u) => Some(proto::part::Content::Url(u.clone())),
        PartContent::Data(d) => Some(proto::part::Content::Data(json_value_to_proto_value(d))),
        // Content added after this conversion has no proto form yet.
        _ => None,
    };
    proto::Part {
        content,
        filename: p.filename.clone().unwrap_or_default(),
        media_type: p.media_type.clone().unwrap_or_default(),
        metadata: opt_metadata_to_proto(&p.metadata),
    }
}

/// `Part.content` is a required oneof, so a part that carries none is
/// invalid, as it is for a2a-go and for the native `Part` deserializer, not
/// an empty text part.
pub fn from_proto_part(p: &proto::Part) -> Result<Part, FieldViolation> {
    let content = match &p.content {
        Some(proto::part::Content::Text(t)) => PartContent::Text(t.clone()),
        Some(proto::part::Content::Raw(r)) => PartContent::Raw(r.clone()),
        Some(proto::part::Content::Url(u)) => PartContent::Url(u.clone()),
        Some(proto::part::Content::Data(d)) => PartContent::Data(proto_value_to_json_value(d)),
        None => {
            return Err(FieldViolation::new(
                "",
                "must have one of: text, raw, url, data",
            ));
        }
    };
    let mut part = Part::new(content);
    part.filename = empty_to_none(&p.filename);
    part.media_type = empty_to_none(&p.media_type);
    part.metadata = opt_metadata_from_proto(&p.metadata);
    Ok(part)
}

// ---------------------------------------------------------------------------
// Message
// ---------------------------------------------------------------------------

pub fn to_proto_message(m: &Message) -> proto::Message {
    proto::Message {
        message_id: m.message_id.clone(),
        context_id: m.context_id.clone().unwrap_or_default(),
        task_id: m.task_id.clone().unwrap_or_default(),
        role: to_proto_role(&m.role),
        parts: m.parts.iter().map(to_proto_part).collect(),
        metadata: opt_metadata_to_proto(&m.metadata),
        extensions: m.extensions.clone().unwrap_or_default(),
        reference_task_ids: m.reference_task_ids.clone().unwrap_or_default(),
    }
}

pub fn from_proto_message(m: &proto::Message) -> Result<Message, FieldViolation> {
    let mut message = Message::new(
        from_proto_role(m.role),
        each("parts", &m.parts, from_proto_part)?,
    )
    .with_message_id(m.message_id.clone());
    message.context_id = empty_to_none(&m.context_id);
    message.task_id = empty_to_none(&m.task_id);
    message.metadata = opt_metadata_from_proto(&m.metadata);
    message.extensions = if m.extensions.is_empty() {
        None
    } else {
        Some(m.extensions.clone())
    };
    message.reference_task_ids = if m.reference_task_ids.is_empty() {
        None
    } else {
        Some(m.reference_task_ids.clone())
    };
    Ok(message)
}

// ---------------------------------------------------------------------------
// TaskStatus
// ---------------------------------------------------------------------------

pub fn to_proto_task_status(s: &TaskStatus) -> proto::TaskStatus {
    proto::TaskStatus {
        state: to_proto_task_state(&s.state),
        message: s.message.as_ref().map(to_proto_message),
        timestamp: s.timestamp.as_ref().and_then(to_proto_timestamp),
    }
}

pub fn from_proto_task_status(s: &proto::TaskStatus) -> Result<TaskStatus, FieldViolation> {
    let mut status = TaskStatus::new(from_proto_task_state(s.state));
    status.message = s
        .message
        .as_ref()
        .map(from_proto_message)
        .transpose()
        .map_err(|v| within("message", v))?;
    status.timestamp = s.timestamp.as_ref().and_then(from_proto_timestamp);
    Ok(status)
}

// ---------------------------------------------------------------------------
// Artifact
// ---------------------------------------------------------------------------

pub fn to_proto_artifact(a: &Artifact) -> proto::Artifact {
    proto::Artifact {
        artifact_id: a.artifact_id.clone(),
        name: a.name.clone().unwrap_or_default(),
        description: a.description.clone().unwrap_or_default(),
        parts: a.parts.iter().map(to_proto_part).collect(),
        metadata: opt_metadata_to_proto(&a.metadata),
        extensions: a.extensions.clone().unwrap_or_default(),
        start_generation: a.start_generation.unwrap_or_default(),
        end_generation: a.end_generation.unwrap_or_default(),
        role: a.role.as_ref().map(to_proto_role).unwrap_or_default(),
        updated_at: a.updated_at.as_ref().and_then(to_proto_timestamp),
    }
}

pub fn from_proto_artifact(a: &proto::Artifact) -> Result<Artifact, FieldViolation> {
    let mut artifact = Artifact::new(
        a.artifact_id.clone(),
        each("parts", &a.parts, from_proto_part)?,
    );
    artifact.name = empty_to_none(&a.name);
    artifact.description = empty_to_none(&a.description);
    artifact.metadata = opt_metadata_from_proto(&a.metadata);
    artifact.extensions = if a.extensions.is_empty() {
        None
    } else {
        Some(a.extensions.clone())
    };
    artifact.role = match from_proto_role(a.role) {
        Role::Unspecified => None,
        role => Some(role),
    };
    artifact.start_generation = zero_to_none(a.start_generation);
    artifact.end_generation = zero_to_none(a.end_generation);
    artifact.updated_at = a.updated_at.as_ref().and_then(from_proto_timestamp);
    Ok(artifact)
}

// ---------------------------------------------------------------------------
// TimelineEntry
// ---------------------------------------------------------------------------

pub fn to_proto_timeline_entry(e: &TimelineEntry) -> proto::TimelineEntry {
    proto::TimelineEntry {
        entry: match &e.entry {
            TimelineEntryKind::Message(m) => {
                Some(proto::timeline_entry::Entry::Message(to_proto_message(m)))
            }
            TimelineEntryKind::Status(s) => Some(proto::timeline_entry::Entry::Status(
                to_proto_task_status(s),
            )),
            // A kind added after this conversion has no proto form yet.
            _ => None,
        },
        generation: e.generation.unwrap_or_default(),
        timestamp: e.timestamp.as_ref().and_then(to_proto_timestamp),
    }
}

/// `None` for an entry of a kind this crate does not know, which a reader
/// skips (spec §3.2.8).
pub fn from_proto_timeline_entry(
    e: &proto::TimelineEntry,
) -> Result<Option<TimelineEntry>, FieldViolation> {
    let kind = match &e.entry {
        Some(proto::timeline_entry::Entry::Message(m)) => {
            TimelineEntryKind::Message(from_proto_message(m).map_err(|v| within("message", v))?)
        }
        Some(proto::timeline_entry::Entry::Status(s)) => {
            TimelineEntryKind::Status(from_proto_task_status(s).map_err(|v| within("status", v))?)
        }
        None => return Ok(None),
    };
    let mut entry = TimelineEntry::new(kind);
    entry.generation = zero_to_none(e.generation);
    entry.timestamp = e.timestamp.as_ref().and_then(from_proto_timestamp);
    Ok(Some(entry))
}

// ---------------------------------------------------------------------------
// Task
// ---------------------------------------------------------------------------

pub fn to_proto_task(t: &Task) -> proto::Task {
    proto::Task {
        id: t.id.clone(),
        context_id: t.context_id.clone(),
        status: Some(to_proto_task_status(&t.status)),
        artifacts: t
            .artifacts
            .as_ref()
            .map(|a| a.iter().map(to_proto_artifact).collect())
            .unwrap_or_default(),
        history: t
            .history
            .as_ref()
            .map(|h| h.iter().map(to_proto_message).collect())
            .unwrap_or_default(),
        metadata: opt_metadata_to_proto(&t.metadata),
        timeline: t
            .timeline
            .as_ref()
            .map(|entries| entries.iter().map(to_proto_timeline_entry).collect())
            .unwrap_or_default(),
        generation: t.generation.unwrap_or_default(),
        updated_at: t.updated_at.as_ref().and_then(to_proto_timestamp),
        created_at: t.created_at.as_ref().and_then(to_proto_timestamp),
    }
}

pub fn from_proto_task(t: &proto::Task) -> Result<Task, FieldViolation> {
    let mut task = Task::new(
        t.id.clone(),
        t.context_id.clone(),
        t.status
            .as_ref()
            .map(from_proto_task_status)
            .transpose()
            .map_err(|v| within("status", v))?
            .unwrap_or(TaskStatus::new(TaskState::Unspecified)),
    );
    task.artifacts = if t.artifacts.is_empty() {
        None
    } else {
        Some(each("artifacts", &t.artifacts, from_proto_artifact)?)
    };
    task.history = if t.history.is_empty() {
        None
    } else {
        Some(each("history", &t.history, from_proto_message)?)
    };
    task.metadata = opt_metadata_from_proto(&t.metadata);
    let timeline: Vec<_> = each("timeline", &t.timeline, from_proto_timeline_entry)?
        .into_iter()
        .flatten()
        .collect();
    // Empty once unknown entries are skipped is no timeline.
    task.timeline = (!timeline.is_empty()).then_some(timeline);
    task.generation = zero_to_none(t.generation);
    task.created_at = t.created_at.as_ref().and_then(from_proto_timestamp);
    task.updated_at = t.updated_at.as_ref().and_then(from_proto_timestamp);
    Ok(task)
}

// ---------------------------------------------------------------------------
// AuthenticationInfo
// ---------------------------------------------------------------------------

pub fn to_proto_authentication_info(a: &AuthenticationInfo) -> proto::AuthenticationInfo {
    proto::AuthenticationInfo {
        scheme: a.scheme.clone(),
        credentials: a.credentials.clone().unwrap_or_default(),
    }
}

pub fn from_proto_authentication_info(a: &proto::AuthenticationInfo) -> AuthenticationInfo {
    let mut auth = AuthenticationInfo::new(a.scheme.clone());
    auth.credentials = empty_to_none(&a.credentials);
    auth
}

// ---------------------------------------------------------------------------
// PushNotificationConfig / TaskPushNotificationConfig
// ---------------------------------------------------------------------------

pub fn to_proto_task_push_notification_config(
    c: &TaskPushNotificationConfig,
) -> proto::TaskPushNotificationConfig {
    proto::TaskPushNotificationConfig {
        tenant: c.tenant.clone().unwrap_or_default(),
        id: c.id.clone().unwrap_or_default(),
        task_id: c.task_id.clone(),
        url: c.url.clone(),
        token: c.token.clone().unwrap_or_default(),
        authentication: c.authentication.as_ref().map(to_proto_authentication_info),
        protocol_version: c.protocol_version.clone().unwrap_or_default(),
    }
}

pub fn from_proto_task_push_notification_config(
    c: &proto::TaskPushNotificationConfig,
) -> TaskPushNotificationConfig {
    let mut config = TaskPushNotificationConfig::new(c.task_id.clone(), c.url.clone());
    config.id = empty_to_none(&c.id);
    config.token = empty_to_none(&c.token);
    config.authentication = c
        .authentication
        .as_ref()
        .map(from_proto_authentication_info);
    config.tenant = empty_to_none(&c.tenant);
    config.protocol_version = empty_to_none(&c.protocol_version);
    config
}

// ---------------------------------------------------------------------------
// SendMessageConfiguration
// ---------------------------------------------------------------------------

pub fn to_proto_send_message_configuration(
    c: &SendMessageConfiguration,
) -> proto::SendMessageConfiguration {
    proto::SendMessageConfiguration {
        accepted_output_modes: c.accepted_output_modes.clone().unwrap_or_default(),
        task_push_notification_config: c
            .task_push_notification_config
            .as_ref()
            .map(to_proto_task_push_notification_config),
        history_length: c.history_length,
        return_immediately: c.return_immediately.unwrap_or(false),
        if_generation_match: c.if_generation_match,
        task_view: to_proto_task_view(c.task_view),
    }
}

pub fn from_proto_send_message_configuration(
    c: &proto::SendMessageConfiguration,
) -> SendMessageConfiguration {
    let mut configuration = SendMessageConfiguration::default();
    configuration.accepted_output_modes = if c.accepted_output_modes.is_empty() {
        None
    } else {
        Some(c.accepted_output_modes.clone())
    };
    configuration.task_push_notification_config = c
        .task_push_notification_config
        .as_ref()
        .map(from_proto_task_push_notification_config);
    configuration.history_length = c.history_length;
    configuration.return_immediately = if c.return_immediately {
        Some(true)
    } else {
        None
    };
    configuration.if_generation_match = c.if_generation_match;
    configuration.task_view = from_proto_task_view(c.task_view);
    configuration
}

// ---------------------------------------------------------------------------
// Request types
// ---------------------------------------------------------------------------

pub fn to_proto_send_message_request(r: &SendMessageRequest) -> proto::SendMessageRequest {
    proto::SendMessageRequest {
        tenant: r.tenant.clone().unwrap_or_default(),
        message: r.message.as_ref().map(to_proto_message),
        configuration: r
            .configuration
            .as_ref()
            .map(to_proto_send_message_configuration),
        metadata: opt_metadata_to_proto(&r.metadata),
        artifact_updates: r
            .artifact_updates
            .iter()
            .flatten()
            .map(to_proto_task_artifact_update_event)
            .collect(),
    }
}

/// `message` may be absent only when `artifact_updates` are sent (A2A 1.1):
/// otherwise a request without one is invalid, as it is for a2a-go, not a
/// request to send an empty user message.
pub fn from_proto_send_message_request(
    r: &proto::SendMessageRequest,
) -> Result<SendMessageRequest, FieldViolation> {
    let mut request = match &r.message {
        Some(message) => {
            SendMessageRequest::new(from_proto_message(message).map_err(|v| within("message", v))?)
        }
        None if r.artifact_updates.is_empty() => return Err(required("message")),
        None => SendMessageRequest::from_artifact_updates(Vec::new()),
    };
    request.tenant = empty_to_none(&r.tenant);
    request.configuration = r
        .configuration
        .as_ref()
        .map(from_proto_send_message_configuration);
    request.metadata = opt_metadata_from_proto(&r.metadata);
    request.artifact_updates = if r.artifact_updates.is_empty() {
        None
    } else {
        Some(each(
            "artifactUpdates",
            &r.artifact_updates,
            from_proto_task_artifact_update_event,
        )?)
    };
    Ok(request)
}

pub fn to_proto_get_task_request(r: &GetTaskRequest) -> proto::GetTaskRequest {
    proto::GetTaskRequest {
        tenant: r.tenant.clone().unwrap_or_default(),
        id: r.id.clone(),
        history_length: r.history_length,
        current_generation: r.current_generation,
        view: to_proto_task_view(r.view),
    }
}

pub fn from_proto_get_task_request(r: &proto::GetTaskRequest) -> GetTaskRequest {
    let mut request = GetTaskRequest::new(r.id.clone());
    request.tenant = empty_to_none(&r.tenant);
    request.history_length = r.history_length;
    request.current_generation = r.current_generation;
    request.view = from_proto_task_view(r.view);
    request
}

pub fn to_proto_list_tasks_request(r: &ListTasksRequest) -> proto::ListTasksRequest {
    proto::ListTasksRequest {
        tenant: r.tenant.clone().unwrap_or_default(),
        context_id: r.context_id.clone().unwrap_or_default(),
        status: r.status.as_ref().map(to_proto_task_state).unwrap_or(0),
        page_size: r.page_size,
        page_token: r.page_token.clone().unwrap_or_default(),
        history_length: r.history_length,
        status_timestamp_after: r
            .status_timestamp_after
            .as_ref()
            .and_then(to_proto_timestamp),
        include_artifacts: r.include_artifacts,
        view: to_proto_task_view(r.view),
    }
}

pub fn from_proto_list_tasks_request(r: &proto::ListTasksRequest) -> ListTasksRequest {
    let mut request = ListTasksRequest::default();
    request.tenant = empty_to_none(&r.tenant);
    request.context_id = empty_to_none(&r.context_id);
    request.status = if r.status == 0 {
        None
    } else {
        Some(from_proto_task_state(r.status))
    };
    request.page_size = non_positive_to_none(r.page_size);
    request.page_token = empty_to_none(&r.page_token);
    request.history_length = r.history_length;
    request.status_timestamp_after = r
        .status_timestamp_after
        .as_ref()
        .and_then(from_proto_timestamp);
    request.include_artifacts = r.include_artifacts;
    request.view = from_proto_task_view(r.view);
    request
}

pub fn to_proto_list_tasks_response(r: &ListTasksResponse) -> proto::ListTasksResponse {
    proto::ListTasksResponse {
        tasks: r.tasks.iter().map(to_proto_task).collect(),
        next_page_token: r.next_page_token.clone(),
        page_size: r.page_size,
        total_size: r.total_size,
    }
}

pub fn from_proto_list_tasks_response(
    r: &proto::ListTasksResponse,
) -> Result<ListTasksResponse, FieldViolation> {
    Ok(ListTasksResponse::new(
        each("tasks", &r.tasks, from_proto_task)?,
        r.next_page_token.clone(),
        r.page_size,
        r.total_size,
    ))
}

pub fn to_proto_cancel_task_request(r: &CancelTaskRequest) -> proto::CancelTaskRequest {
    proto::CancelTaskRequest {
        tenant: r.tenant.clone().unwrap_or_default(),
        id: r.id.clone(),
        metadata: opt_metadata_to_proto(&r.metadata),
    }
}

pub fn from_proto_cancel_task_request(r: &proto::CancelTaskRequest) -> CancelTaskRequest {
    let mut request = CancelTaskRequest::new(r.id.clone());
    request.tenant = empty_to_none(&r.tenant);
    request.metadata = opt_metadata_from_proto(&r.metadata);
    request
}

pub fn to_proto_subscribe_to_task_request(
    r: &SubscribeToTaskRequest,
) -> proto::SubscribeToTaskRequest {
    proto::SubscribeToTaskRequest {
        tenant: r.tenant.clone().unwrap_or_default(),
        id: r.id.clone(),
        last_seen_generation: r.last_seen_generation,
    }
}

pub fn from_proto_subscribe_to_task_request(
    r: &proto::SubscribeToTaskRequest,
) -> SubscribeToTaskRequest {
    let mut request = SubscribeToTaskRequest::new(r.id.clone());
    request.tenant = empty_to_none(&r.tenant);
    request.last_seen_generation = r.last_seen_generation;
    request
}

pub fn to_proto_get_extended_agent_card_request(
    r: &GetExtendedAgentCardRequest,
) -> proto::GetExtendedAgentCardRequest {
    proto::GetExtendedAgentCardRequest {
        tenant: r.tenant.clone().unwrap_or_default(),
    }
}

pub fn from_proto_get_extended_agent_card_request(
    r: &proto::GetExtendedAgentCardRequest,
) -> GetExtendedAgentCardRequest {
    let mut request = GetExtendedAgentCardRequest::default();
    request.tenant = empty_to_none(&r.tenant);
    request
}

// ---------------------------------------------------------------------------
// Push notification request types
// ---------------------------------------------------------------------------

pub fn to_proto_get_task_push_notification_config_request(
    r: &GetTaskPushNotificationConfigRequest,
) -> proto::GetTaskPushNotificationConfigRequest {
    proto::GetTaskPushNotificationConfigRequest {
        tenant: r.tenant.clone().unwrap_or_default(),
        task_id: r.task_id.clone(),
        id: r.id.clone(),
    }
}

pub fn from_proto_get_task_push_notification_config_request(
    r: &proto::GetTaskPushNotificationConfigRequest,
) -> GetTaskPushNotificationConfigRequest {
    let mut request = GetTaskPushNotificationConfigRequest::new(r.task_id.clone(), r.id.clone());
    request.tenant = empty_to_none(&r.tenant);
    request
}

pub fn to_proto_delete_task_push_notification_config_request(
    r: &DeleteTaskPushNotificationConfigRequest,
) -> proto::DeleteTaskPushNotificationConfigRequest {
    proto::DeleteTaskPushNotificationConfigRequest {
        tenant: r.tenant.clone().unwrap_or_default(),
        task_id: r.task_id.clone(),
        id: r.id.clone(),
    }
}

pub fn from_proto_delete_task_push_notification_config_request(
    r: &proto::DeleteTaskPushNotificationConfigRequest,
) -> DeleteTaskPushNotificationConfigRequest {
    let mut request = DeleteTaskPushNotificationConfigRequest::new(r.task_id.clone(), r.id.clone());
    request.tenant = empty_to_none(&r.tenant);
    request
}

pub fn to_proto_list_task_push_notification_configs_request(
    r: &ListTaskPushNotificationConfigsRequest,
) -> proto::ListTaskPushNotificationConfigsRequest {
    proto::ListTaskPushNotificationConfigsRequest {
        tenant: r.tenant.clone().unwrap_or_default(),
        task_id: r.task_id.clone(),
        page_size: r.page_size.unwrap_or(0),
        page_token: r.page_token.clone().unwrap_or_default(),
    }
}

pub fn from_proto_list_task_push_notification_configs_request(
    r: &proto::ListTaskPushNotificationConfigsRequest,
) -> ListTaskPushNotificationConfigsRequest {
    let mut request = ListTaskPushNotificationConfigsRequest::new(r.task_id.clone());
    request.tenant = empty_to_none(&r.tenant);
    request.page_size = if r.page_size == 0 {
        None
    } else {
        Some(r.page_size)
    };
    request.page_token = empty_to_none(&r.page_token);
    request
}

pub fn to_proto_list_task_push_notification_configs_response(
    r: &ListTaskPushNotificationConfigsResponse,
) -> proto::ListTaskPushNotificationConfigsResponse {
    proto::ListTaskPushNotificationConfigsResponse {
        configs: r
            .configs
            .iter()
            .map(to_proto_task_push_notification_config)
            .collect(),
        next_page_token: r.next_page_token.clone().unwrap_or_default(),
    }
}

pub fn from_proto_list_task_push_notification_configs_response(
    r: &proto::ListTaskPushNotificationConfigsResponse,
) -> ListTaskPushNotificationConfigsResponse {
    let mut response = ListTaskPushNotificationConfigsResponse::new(
        r.configs
            .iter()
            .map(from_proto_task_push_notification_config)
            .collect(),
    );
    response.next_page_token = empty_to_none(&r.next_page_token);
    response
}

// ---------------------------------------------------------------------------
// SendMessageResponse
// ---------------------------------------------------------------------------

pub fn to_proto_send_message_response(r: &SendMessageResponse) -> proto::SendMessageResponse {
    let payload = match r {
        SendMessageResponse::Task(t) => Some(proto::send_message_response::Payload::Task(
            to_proto_task(t),
        )),
        SendMessageResponse::Message(m) => Some(proto::send_message_response::Payload::Message(
            to_proto_message(m),
        )),
        // A response added after this conversion has no proto form yet.
        _ => None,
    };
    proto::SendMessageResponse { payload }
}

pub fn from_proto_send_message_response(
    r: &proto::SendMessageResponse,
) -> Result<Option<SendMessageResponse>, FieldViolation> {
    Ok(match &r.payload {
        Some(proto::send_message_response::Payload::Task(t)) => Some(SendMessageResponse::Task(
            from_proto_task(t).map_err(|v| within("task", v))?,
        )),
        Some(proto::send_message_response::Payload::Message(m)) => Some(
            SendMessageResponse::Message(from_proto_message(m).map_err(|v| within("message", v))?),
        ),
        None => None,
    })
}

// ---------------------------------------------------------------------------
// StreamResponse events
// ---------------------------------------------------------------------------

pub fn to_proto_task_status_update_event(
    e: &TaskStatusUpdateEvent,
) -> proto::TaskStatusUpdateEvent {
    proto::TaskStatusUpdateEvent {
        task_id: e.task_id.clone(),
        context_id: e.context_id.clone(),
        status: Some(to_proto_task_status(&e.status)),
        metadata: opt_metadata_to_proto(&e.metadata),
        generation: e.generation.unwrap_or_default(),
        timestamp: e.timestamp.as_ref().and_then(to_proto_timestamp),
    }
}

pub fn from_proto_task_status_update_event(
    e: &proto::TaskStatusUpdateEvent,
) -> Result<TaskStatusUpdateEvent, FieldViolation> {
    let mut event = TaskStatusUpdateEvent::new(
        e.task_id.clone(),
        e.context_id.clone(),
        e.status
            .as_ref()
            .map(from_proto_task_status)
            .transpose()
            .map_err(|v| within("status", v))?
            .unwrap_or(TaskStatus::new(TaskState::Unspecified)),
    );
    event.metadata = opt_metadata_from_proto(&e.metadata);
    event.generation = zero_to_none(e.generation);
    event.timestamp = e.timestamp.as_ref().and_then(from_proto_timestamp);
    Ok(event)
}

pub fn to_proto_task_artifact_update_event(
    e: &TaskArtifactUpdateEvent,
) -> proto::TaskArtifactUpdateEvent {
    proto::TaskArtifactUpdateEvent {
        task_id: e.task_id.clone(),
        context_id: e.context_id.clone(),
        artifact: Some(to_proto_artifact(&e.artifact)),
        append: e.append.unwrap_or(false),
        last_chunk: e.last_chunk.unwrap_or(false),
        metadata: opt_metadata_to_proto(&e.metadata),
        generation: e.generation.unwrap_or_default(),
    }
}

pub fn from_proto_task_artifact_update_event(
    e: &proto::TaskArtifactUpdateEvent,
) -> Result<TaskArtifactUpdateEvent, FieldViolation> {
    let mut event = TaskArtifactUpdateEvent::new(
        e.task_id.clone(),
        e.context_id.clone(),
        e.artifact
            .as_ref()
            .map(from_proto_artifact)
            .transpose()
            .map_err(|v| within("artifact", v))?
            .unwrap_or(Artifact::new(String::new(), vec![])),
    );
    event.append = if e.append { Some(true) } else { None };
    event.last_chunk = if e.last_chunk { Some(true) } else { None };
    event.metadata = opt_metadata_from_proto(&e.metadata);
    event.generation = zero_to_none(e.generation);
    Ok(event)
}

pub fn to_proto_task_message_update_event(
    e: &TaskMessageUpdateEvent,
) -> proto::TaskMessageUpdateEvent {
    proto::TaskMessageUpdateEvent {
        task_id: e.task_id.clone(),
        context_id: e.context_id.clone(),
        message: Some(to_proto_message(&e.message)),
        metadata: opt_metadata_to_proto(&e.metadata),
        generation: e.generation.unwrap_or_default(),
        timestamp: e.timestamp.as_ref().and_then(to_proto_timestamp),
    }
}

pub fn from_proto_task_message_update_event(
    e: &proto::TaskMessageUpdateEvent,
) -> Result<TaskMessageUpdateEvent, FieldViolation> {
    let mut event = TaskMessageUpdateEvent::new(
        e.task_id.clone(),
        e.context_id.clone(),
        e.message
            .as_ref()
            .ok_or_else(|| required("message"))
            .and_then(|message| from_proto_message(message).map_err(|v| within("message", v)))?,
    );
    event.metadata = opt_metadata_from_proto(&e.metadata);
    event.generation = zero_to_none(e.generation);
    event.timestamp = e.timestamp.as_ref().and_then(from_proto_timestamp);
    Ok(event)
}

pub fn to_proto_stream_error(e: &StreamError) -> proto::StreamError {
    proto::StreamError {
        task_id: e.task_id.clone().unwrap_or_default(),
        code: e.code.clone(),
        message: e.message.clone().unwrap_or_default(),
        reference_id: e.reference_id.clone().unwrap_or_default(),
        metadata: opt_metadata_to_proto(&e.metadata),
    }
}

pub fn from_proto_stream_error(e: &proto::StreamError) -> StreamError {
    let mut error = StreamError::new(e.code.clone());
    error.task_id = empty_to_none(&e.task_id);
    error.message = empty_to_none(&e.message);
    error.reference_id = empty_to_none(&e.reference_id);
    error.metadata = opt_metadata_from_proto(&e.metadata);
    error
}

pub fn to_proto_stream_response(r: &StreamResponse) -> proto::StreamResponse {
    let payload = match r {
        StreamResponse::Task(t) => Some(proto::stream_response::Payload::Task(to_proto_task(t))),
        StreamResponse::Message(m) => Some(proto::stream_response::Payload::Message(
            to_proto_message(m),
        )),
        StreamResponse::StatusUpdate(s) => Some(proto::stream_response::Payload::StatusUpdate(
            to_proto_task_status_update_event(s),
        )),
        StreamResponse::ArtifactUpdate(a) => Some(proto::stream_response::Payload::ArtifactUpdate(
            to_proto_task_artifact_update_event(a),
        )),
        StreamResponse::MessageUpdate(m) => Some(proto::stream_response::Payload::MessageUpdate(
            to_proto_task_message_update_event(m),
        )),
        StreamResponse::Error(e) => Some(proto::stream_response::Payload::Error(
            to_proto_stream_error(e),
        )),
        // An event added after this conversion has no proto form yet.
        _ => None,
    };
    proto::StreamResponse { payload }
}

pub fn from_proto_stream_response(
    r: &proto::StreamResponse,
) -> Result<Option<StreamResponse>, FieldViolation> {
    Ok(match &r.payload {
        Some(proto::stream_response::Payload::Task(t)) => Some(StreamResponse::Task(
            from_proto_task(t).map_err(|v| within("task", v))?,
        )),
        Some(proto::stream_response::Payload::Message(m)) => Some(StreamResponse::Message(
            from_proto_message(m).map_err(|v| within("message", v))?,
        )),
        Some(proto::stream_response::Payload::StatusUpdate(s)) => {
            Some(StreamResponse::StatusUpdate(
                from_proto_task_status_update_event(s).map_err(|v| within("statusUpdate", v))?,
            ))
        }
        Some(proto::stream_response::Payload::ArtifactUpdate(a)) => {
            Some(StreamResponse::ArtifactUpdate(
                from_proto_task_artifact_update_event(a)
                    .map_err(|v| within("artifactUpdate", v))?,
            ))
        }
        Some(proto::stream_response::Payload::MessageUpdate(m)) => {
            Some(StreamResponse::MessageUpdate(
                from_proto_task_message_update_event(m).map_err(|v| within("messageUpdate", v))?,
            ))
        }
        Some(proto::stream_response::Payload::Error(e)) => {
            Some(StreamResponse::Error(from_proto_stream_error(e)))
        }
        None => None,
    })
}

// ---------------------------------------------------------------------------
// StreamRequest
// ---------------------------------------------------------------------------

pub fn to_proto_stream_request(r: &StreamRequest) -> proto::StreamRequest {
    let payload = match &r.payload {
        StreamRequestPayload::Request(request) => Some(proto::stream_request::Payload::Request(
            to_proto_send_message_request(request),
        )),
        StreamRequestPayload::Subscribe(subscribe) => {
            Some(proto::stream_request::Payload::Subscribe(
                to_proto_subscribe_to_task_request(subscribe),
            ))
        }
        // A payload added after this conversion has no proto form yet.
        _ => None,
    };
    proto::StreamRequest {
        tenant: r.tenant.clone().unwrap_or_default(),
        payload,
    }
}

/// `None` for a request without a payload this crate knows.
pub fn from_proto_stream_request(
    r: &proto::StreamRequest,
) -> Result<Option<StreamRequest>, FieldViolation> {
    let payload = match &r.payload {
        Some(proto::stream_request::Payload::Request(request)) => StreamRequestPayload::Request(
            from_proto_send_message_request(request).map_err(|v| within("request", v))?,
        ),
        Some(proto::stream_request::Payload::Subscribe(subscribe)) => {
            StreamRequestPayload::Subscribe(from_proto_subscribe_to_task_request(subscribe))
        }
        None => return Ok(None),
    };
    let mut request = StreamRequest::new(payload);
    request.tenant = empty_to_none(&r.tenant);
    Ok(Some(request))
}

// ---------------------------------------------------------------------------
// AgentCard and related types
// ---------------------------------------------------------------------------

pub fn to_proto_agent_interface(i: &AgentInterface) -> proto::AgentInterface {
    proto::AgentInterface {
        url: i.wire_url(),
        protocol_binding: i.protocol_binding.clone(),
        tenant: i.tenant.clone().unwrap_or_default(),
        protocol_version: i.protocol_version.clone(),
    }
}

pub fn from_proto_agent_interface(i: &proto::AgentInterface) -> AgentInterface {
    let mut iface = AgentInterface::new(i.url.clone(), i.protocol_binding.clone());
    iface.protocol_version = i.protocol_version.clone();
    iface.tenant = empty_to_none(&i.tenant);
    iface
}

pub fn to_proto_agent_provider(p: &AgentProvider) -> proto::AgentProvider {
    proto::AgentProvider {
        organization: p.organization.clone(),
        url: p.url.clone(),
    }
}

pub fn from_proto_agent_provider(p: &proto::AgentProvider) -> AgentProvider {
    AgentProvider::new(p.organization.clone(), p.url.clone())
}

pub fn to_proto_agent_extension(e: &AgentExtension) -> proto::AgentExtension {
    proto::AgentExtension {
        uri: e.uri.clone(),
        description: e.description.clone().unwrap_or_default(),
        required: e.required.unwrap_or(false),
        params: e.params.as_ref().map(to_proto_struct),
    }
}

pub fn from_proto_agent_extension(e: &proto::AgentExtension) -> AgentExtension {
    let mut extension = AgentExtension::new(e.uri.clone());
    extension.description = empty_to_none(&e.description);
    extension.required = if e.required { Some(true) } else { None };
    extension.params = opt_metadata_from_proto(&e.params);
    extension
}

pub fn to_proto_agent_capabilities(c: &AgentCapabilities) -> proto::AgentCapabilities {
    proto::AgentCapabilities {
        streaming: c.streaming,
        push_notifications: c.push_notifications,
        extensions: c
            .extensions
            .as_ref()
            .map(|exts| exts.iter().map(to_proto_agent_extension).collect())
            .unwrap_or_default(),
        extended_agent_card: c.extended_agent_card,
        user_artifacts: c.user_artifacts,
    }
}

pub fn from_proto_agent_capabilities(c: &proto::AgentCapabilities) -> AgentCapabilities {
    let mut capabilities = AgentCapabilities::default();
    capabilities.streaming = c.streaming;
    capabilities.push_notifications = c.push_notifications;
    capabilities.extensions = if c.extensions.is_empty() {
        None
    } else {
        Some(
            c.extensions
                .iter()
                .map(from_proto_agent_extension)
                .collect(),
        )
    };
    capabilities.extended_agent_card = c.extended_agent_card;
    capabilities.user_artifacts = c.user_artifacts;
    capabilities
}

pub fn to_proto_agent_skill(s: &AgentSkill) -> proto::AgentSkill {
    proto::AgentSkill {
        id: s.id.clone(),
        name: s.name.clone(),
        description: s.description.clone(),
        tags: s.tags.clone(),
        examples: s.examples.clone().unwrap_or_default(),
        input_modes: s.input_modes.clone().unwrap_or_default(),
        output_modes: s.output_modes.clone().unwrap_or_default(),
        security_requirements: s
            .security_requirements
            .as_ref()
            .map(|reqs| reqs.iter().map(to_proto_security_requirement).collect())
            .unwrap_or_default(),
    }
}

pub fn from_proto_agent_skill(s: &proto::AgentSkill) -> AgentSkill {
    let mut skill = AgentSkill::new(
        s.id.clone(),
        s.name.clone(),
        s.description.clone(),
        s.tags.clone(),
    );
    skill.examples = if s.examples.is_empty() {
        None
    } else {
        Some(s.examples.clone())
    };
    skill.input_modes = if s.input_modes.is_empty() {
        None
    } else {
        Some(s.input_modes.clone())
    };
    skill.output_modes = if s.output_modes.is_empty() {
        None
    } else {
        Some(s.output_modes.clone())
    };
    skill.security_requirements = if s.security_requirements.is_empty() {
        None
    } else {
        Some(
            s.security_requirements
                .iter()
                .map(from_proto_security_requirement)
                .collect(),
        )
    };
    skill
}

pub fn to_proto_agent_card_signature(s: &AgentCardSignature) -> proto::AgentCardSignature {
    proto::AgentCardSignature {
        protected: s.protected.clone(),
        signature: s.signature.clone(),
        header: s.header.as_ref().map(to_proto_struct),
    }
}

pub fn from_proto_agent_card_signature(s: &proto::AgentCardSignature) -> AgentCardSignature {
    let mut agent_card_signature =
        AgentCardSignature::new(s.protected.clone(), s.signature.clone());
    agent_card_signature.header = opt_metadata_from_proto(&s.header);
    agent_card_signature
}

// ---------------------------------------------------------------------------
// SecurityScheme
// ---------------------------------------------------------------------------

pub fn to_proto_security_scheme(s: &SecurityScheme) -> proto::SecurityScheme {
    let scheme = match s {
        SecurityScheme::ApiKey(ak) => Some(proto::security_scheme::Scheme::ApiKeySecurityScheme(
            proto::ApiKeySecurityScheme {
                description: ak.description.clone().unwrap_or_default(),
                location: ak.location.clone(),
                name: ak.name.clone(),
            },
        )),
        SecurityScheme::HttpAuth(ha) => Some(
            proto::security_scheme::Scheme::HttpAuthSecurityScheme(proto::HttpAuthSecurityScheme {
                description: ha.description.clone().unwrap_or_default(),
                scheme: ha.scheme.clone(),
                bearer_format: ha.bearer_format.clone().unwrap_or_default(),
            }),
        ),
        SecurityScheme::OAuth2(oa) => Some(proto::security_scheme::Scheme::Oauth2SecurityScheme(
            proto::OAuth2SecurityScheme {
                description: oa.description.clone().unwrap_or_default(),
                flows: Some(to_proto_oauth_flows(&oa.flows)),
                oauth2_metadata_url: oa.oauth2_metadata_url.clone().unwrap_or_default(),
            },
        )),
        SecurityScheme::OpenIdConnect(oi) => {
            Some(proto::security_scheme::Scheme::OpenIdConnectSecurityScheme(
                proto::OpenIdConnectSecurityScheme {
                    description: oi.description.clone().unwrap_or_default(),
                    open_id_connect_url: oi.open_id_connect_url.clone(),
                },
            ))
        }
        SecurityScheme::MutualTls(mt) => Some(proto::security_scheme::Scheme::MtlsSecurityScheme(
            proto::MutualTlsSecurityScheme {
                description: mt.description.clone().unwrap_or_default(),
            },
        )),
        // A variant added after this conversion has no proto form yet.
        _ => None,
    };
    proto::SecurityScheme { scheme }
}

pub fn from_proto_security_scheme(s: &proto::SecurityScheme) -> Option<SecurityScheme> {
    match &s.scheme {
        Some(proto::security_scheme::Scheme::ApiKeySecurityScheme(ak)) => {
            Some(SecurityScheme::ApiKey({
                let mut scheme = ApiKeySecurityScheme::new(ak.location.clone(), ak.name.clone());
                scheme.description = empty_to_none(&ak.description);
                scheme
            }))
        }
        Some(proto::security_scheme::Scheme::HttpAuthSecurityScheme(ha)) => {
            Some(SecurityScheme::HttpAuth({
                let mut http_auth_security_scheme = HttpAuthSecurityScheme::new(ha.scheme.clone());
                http_auth_security_scheme.description = empty_to_none(&ha.description);
                http_auth_security_scheme.bearer_format = empty_to_none(&ha.bearer_format);
                http_auth_security_scheme
            }))
        }
        Some(proto::security_scheme::Scheme::Oauth2SecurityScheme(oa)) => {
            Some(SecurityScheme::OAuth2({
                let mut scheme = OAuth2SecurityScheme::new(
                    oa.flows
                        .as_ref()
                        .and_then(from_proto_oauth_flows)
                        .unwrap_or(OAuthFlows::ClientCredentials(
                            ClientCredentialsOAuthFlow::new(String::new(), HashMap::new()),
                        )),
                );
                scheme.description = empty_to_none(&oa.description);
                scheme.oauth2_metadata_url = empty_to_none(&oa.oauth2_metadata_url);
                scheme
            }))
        }
        Some(proto::security_scheme::Scheme::OpenIdConnectSecurityScheme(oi)) => {
            Some(SecurityScheme::OpenIdConnect({
                let mut scheme = OpenIdConnectSecurityScheme::new(oi.open_id_connect_url.clone());
                scheme.description = empty_to_none(&oi.description);
                scheme
            }))
        }
        Some(proto::security_scheme::Scheme::MtlsSecurityScheme(mt)) => {
            Some(SecurityScheme::MutualTls({
                let mut scheme = MutualTlsSecurityScheme::default();
                scheme.description = empty_to_none(&mt.description);
                scheme
            }))
        }
        None => None,
    }
}

// ---------------------------------------------------------------------------
// SecurityRequirement
// ---------------------------------------------------------------------------

pub fn to_proto_security_requirement(r: &SecurityRequirement) -> proto::SecurityRequirement {
    proto::SecurityRequirement {
        schemes: r
            .iter()
            .map(|(k, v)| (k.clone(), proto::StringList { list: v.clone() }))
            .collect(),
    }
}

pub fn from_proto_security_requirement(r: &proto::SecurityRequirement) -> SecurityRequirement {
    r.schemes
        .iter()
        .map(|(k, v)| (k.clone(), v.list.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// OAuthFlows
// ---------------------------------------------------------------------------

pub fn to_proto_oauth_flows(f: &OAuthFlows) -> proto::OAuthFlows {
    let flow = match f {
        OAuthFlows::AuthorizationCode(ac) => Some(proto::o_auth_flows::Flow::AuthorizationCode(
            proto::AuthorizationCodeOAuthFlow {
                authorization_url: ac.authorization_url.clone(),
                token_url: ac.token_url.clone(),
                refresh_url: ac.refresh_url.clone().unwrap_or_default(),
                scopes: ac.scopes.clone(),
                pkce_required: ac.pkce_required.unwrap_or(false),
            },
        )),
        OAuthFlows::ClientCredentials(cc) => Some(proto::o_auth_flows::Flow::ClientCredentials(
            proto::ClientCredentialsOAuthFlow {
                token_url: cc.token_url.clone(),
                refresh_url: cc.refresh_url.clone().unwrap_or_default(),
                scopes: cc.scopes.clone(),
            },
        )),
        OAuthFlows::DeviceCode(dc) => Some(proto::o_auth_flows::Flow::DeviceCode(
            proto::DeviceCodeOAuthFlow {
                device_authorization_url: dc.device_authorization_url.clone(),
                token_url: dc.token_url.clone(),
                refresh_url: dc.refresh_url.clone().unwrap_or_default(),
                scopes: dc.scopes.clone(),
            },
        )),
        OAuthFlows::Implicit(im) => Some(proto::o_auth_flows::Flow::Implicit(
            proto::ImplicitOAuthFlow {
                authorization_url: im.authorization_url.clone(),
                refresh_url: im.refresh_url.clone().unwrap_or_default(),
                scopes: im.scopes.clone(),
            },
        )),
        OAuthFlows::Password(pw) => Some(proto::o_auth_flows::Flow::Password(
            proto::PasswordOAuthFlow {
                token_url: pw.token_url.clone(),
                refresh_url: pw.refresh_url.clone().unwrap_or_default(),
                scopes: pw.scopes.clone(),
            },
        )),
        // A variant added after this conversion has no proto form yet.
        _ => None,
    };
    proto::OAuthFlows { flow }
}

pub fn from_proto_oauth_flows(f: &proto::OAuthFlows) -> Option<OAuthFlows> {
    match &f.flow {
        Some(proto::o_auth_flows::Flow::AuthorizationCode(ac)) => {
            Some(OAuthFlows::AuthorizationCode({
                let mut flow = AuthorizationCodeOAuthFlow::new(
                    ac.authorization_url.clone(),
                    ac.token_url.clone(),
                    ac.scopes.clone(),
                );
                flow.refresh_url = empty_to_none(&ac.refresh_url);
                flow.pkce_required = if ac.pkce_required { Some(true) } else { None };
                flow
            }))
        }
        Some(proto::o_auth_flows::Flow::ClientCredentials(cc)) => {
            Some(OAuthFlows::ClientCredentials({
                let mut flow =
                    ClientCredentialsOAuthFlow::new(cc.token_url.clone(), cc.scopes.clone());
                flow.refresh_url = empty_to_none(&cc.refresh_url);
                flow
            }))
        }
        Some(proto::o_auth_flows::Flow::DeviceCode(dc)) => Some(OAuthFlows::DeviceCode({
            let mut flow = DeviceCodeOAuthFlow::new(
                dc.device_authorization_url.clone(),
                dc.token_url.clone(),
                dc.scopes.clone(),
            );
            flow.refresh_url = empty_to_none(&dc.refresh_url);
            flow
        })),
        Some(proto::o_auth_flows::Flow::Implicit(im)) => Some(OAuthFlows::Implicit({
            let mut flow = ImplicitOAuthFlow::new(im.authorization_url.clone(), im.scopes.clone());
            flow.refresh_url = empty_to_none(&im.refresh_url);
            flow
        })),
        Some(proto::o_auth_flows::Flow::Password(pw)) => Some(OAuthFlows::Password({
            let mut flow = PasswordOAuthFlow::new(pw.token_url.clone(), pw.scopes.clone());
            flow.refresh_url = empty_to_none(&pw.refresh_url);
            flow
        })),
        None => None,
    }
}

// ---------------------------------------------------------------------------
// AgentCard
// ---------------------------------------------------------------------------

pub fn to_proto_agent_card(c: &AgentCard) -> proto::AgentCard {
    proto::AgentCard {
        name: c.name.clone(),
        description: c.description.clone(),
        version: c.version.clone(),
        supported_interfaces: c
            .supported_interfaces
            .iter()
            .map(to_proto_agent_interface)
            .collect(),
        provider: c.provider.as_ref().map(to_proto_agent_provider),
        documentation_url: c.documentation_url.clone(),
        capabilities: Some(to_proto_agent_capabilities(&c.capabilities)),
        security_schemes: c
            .security_schemes
            .as_ref()
            .map(|ss| {
                ss.iter()
                    .map(|(k, v)| (k.clone(), to_proto_security_scheme(v)))
                    .collect()
            })
            .unwrap_or_default(),
        security_requirements: c
            .security_requirements
            .as_ref()
            .map(|reqs| reqs.iter().map(to_proto_security_requirement).collect())
            .unwrap_or_default(),
        default_input_modes: c.default_input_modes.clone(),
        default_output_modes: c.default_output_modes.clone(),
        skills: c.skills.iter().map(to_proto_agent_skill).collect(),
        signatures: c
            .signatures
            .as_ref()
            .map(|sigs| sigs.iter().map(to_proto_agent_card_signature).collect())
            .unwrap_or_default(),
        icon_url: c.icon_url.clone(),
    }
}

pub fn from_proto_agent_card(c: &proto::AgentCard) -> AgentCard {
    let mut card = AgentCard::new(c.name.clone(), c.description.clone(), c.version.clone())
        .with_supported_interfaces(
            c.supported_interfaces
                .iter()
                .map(from_proto_agent_interface)
                .collect(),
        )
        .with_capabilities(
            c.capabilities
                .as_ref()
                .map(from_proto_agent_capabilities)
                .unwrap_or_default(),
        )
        .with_default_input_modes(c.default_input_modes.clone())
        .with_default_output_modes(c.default_output_modes.clone())
        .with_skills(c.skills.iter().map(from_proto_agent_skill).collect());
    card.provider = c.provider.as_ref().map(from_proto_agent_provider);
    card.documentation_url = c.documentation_url.clone();
    card.icon_url = c.icon_url.clone();
    card.security_schemes = if c.security_schemes.is_empty() {
        None
    } else {
        Some(
            c.security_schemes
                .iter()
                .filter_map(|(k, v)| from_proto_security_scheme(v).map(|ss| (k.clone(), ss)))
                .collect(),
        )
    };
    card.security_requirements = if c.security_requirements.is_empty() {
        None
    } else {
        Some(
            c.security_requirements
                .iter()
                .map(from_proto_security_requirement)
                .collect(),
        )
    };
    card.signatures = if c.signatures.is_empty() {
        None
    } else {
        Some(
            c.signatures
                .iter()
                .map(from_proto_agent_card_signature)
                .collect(),
        )
    };
    card
}

// ---------------------------------------------------------------------------
// TaskPushNotificationConfig
// ---------------------------------------------------------------------------

pub fn to_proto_create_task_push_notification_config_request(
    r: &TaskPushNotificationConfig,
) -> proto::TaskPushNotificationConfig {
    to_proto_task_push_notification_config(r)
}

pub fn from_proto_create_task_push_notification_config_request(
    r: &proto::TaskPushNotificationConfig,
) -> TaskPushNotificationConfig {
    from_proto_task_push_notification_config(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_role_roundtrip() {
        for role in [Role::Unspecified, Role::User, Role::Agent] {
            let proto_val = to_proto_role(&role);
            let back = from_proto_role(proto_val);
            assert_eq!(role, back);
        }
    }

    #[test]
    fn test_task_state_roundtrip() {
        let states = [
            TaskState::Unspecified,
            TaskState::Submitted,
            TaskState::Working,
            TaskState::Completed,
            TaskState::Failed,
            TaskState::Canceled,
            TaskState::InputRequired,
            TaskState::Rejected,
            TaskState::AuthRequired,
        ];
        for state in states {
            let proto_val = to_proto_task_state(&state);
            let back = from_proto_task_state(proto_val);
            assert_eq!(state, back);
        }
    }

    #[test]
    fn test_part_text_roundtrip() {
        let part = Part::text("hello world");
        let proto_part = to_proto_part(&part);
        let back = from_proto_part(&proto_part).unwrap();
        assert_eq!(part, back);
    }

    #[test]
    fn test_part_raw_roundtrip() {
        let part = Part::raw(vec![1, 2, 3, 4]);
        let proto_part = to_proto_part(&part);
        let back = from_proto_part(&proto_part).unwrap();
        assert_eq!(part, back);
    }

    #[test]
    fn test_part_with_metadata() {
        let mut meta = HashMap::new();
        meta.insert("key".to_string(), Value::String("value".to_string()));
        let part = Part::text("hello")
            .with_filename("test.txt")
            .with_media_type("text/plain")
            .with_metadata(meta);
        let proto_part = to_proto_part(&part);
        let back = from_proto_part(&proto_part).unwrap();
        assert_eq!(part, back);
    }

    #[test]
    fn test_message_roundtrip() {
        let msg = Message::new(Role::User, vec![Part::text("hello")])
            .with_message_id("msg-1")
            .with_context_id("ctx-1")
            .with_task_id("task-1")
            .with_extensions(vec!["ext-1".to_string()]);
        let proto_msg = to_proto_message(&msg);
        let back = from_proto_message(&proto_msg).unwrap();
        assert_eq!(msg, back);
    }

    #[test]
    fn test_task_roundtrip() {
        let task = Task::new(
            "task-1",
            "ctx-1",
            TaskStatus::new(TaskState::Working)
                .with_message(Message::new(Role::Agent, vec![Part::text("processing")])),
        )
        .with_artifacts(vec![
            Artifact::new("art-1", vec![Part::text("output")]).with_name("result"),
        ]);
        let proto_task = to_proto_task(&task);
        let back = from_proto_task(&proto_task).unwrap();
        // Compare fields individually since Message has random message_id
        assert_eq!(task.id, back.id);
        assert_eq!(task.context_id, back.context_id);
        assert_eq!(task.status.state, back.status.state);
        assert!(back.artifacts.is_some());
    }

    #[test]
    fn test_stream_response_roundtrip() {
        let sr = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
            "t1",
            "c1",
            TaskStatus::new(TaskState::Completed),
        ));
        let proto_sr = to_proto_stream_response(&sr);
        let back = from_proto_stream_response(&proto_sr).unwrap().unwrap();
        assert!(matches!(back, StreamResponse::StatusUpdate(_)));
    }

    #[test]
    fn test_send_message_response_task_roundtrip() {
        let resp =
            SendMessageResponse::Task(Task::new("t1", "c1", TaskStatus::new(TaskState::Submitted)));
        let proto_resp = to_proto_send_message_response(&resp);
        let back = from_proto_send_message_response(&proto_resp)
            .unwrap()
            .unwrap();
        assert!(matches!(back, SendMessageResponse::Task(_)));
    }

    #[test]
    fn test_security_scheme_apikey_roundtrip() {
        let ss = SecurityScheme::ApiKey(
            ApiKeySecurityScheme::new("header", "X-API-Key").with_description("API key auth"),
        );
        let proto_ss = to_proto_security_scheme(&ss);
        let back = from_proto_security_scheme(&proto_ss).unwrap();
        assert_eq!(ss, back);
    }

    #[test]
    fn test_agent_card_roundtrip() {
        let card = AgentCard::new("Test Agent", "Test", "1.0.0")
            .with_supported_interfaces(vec![AgentInterface::new(
                "http://localhost:3000",
                "JSONRPC",
            )])
            .with_default_input_modes(vec!["text/plain".to_string()])
            .with_default_output_modes(vec!["text/plain".to_string()])
            .with_skills(vec![AgentSkill::new(
                "echo",
                "Echo",
                "Echoes back",
                vec!["echo".to_string()],
            )]);
        let proto_card = to_proto_agent_card(&card);
        let back = from_proto_agent_card(&proto_card);
        assert_eq!(card, back);
    }

    #[test]
    fn test_struct_roundtrip() {
        let mut map = HashMap::new();
        map.insert("str".to_string(), Value::String("hello".to_string()));
        map.insert("num".to_string(), serde_json::json!(42));
        map.insert("negative".to_string(), serde_json::json!(-7));
        map.insert("fraction".to_string(), serde_json::json!(4.5));
        map.insert("bool".to_string(), Value::Bool(true));
        map.insert("null".to_string(), Value::Null);
        let proto_s = to_proto_struct(&map);
        let back = from_proto_struct(&proto_s);
        assert_eq!(map, back);
    }

    #[test]
    fn test_push_notification_config_roundtrip() {
        let tpnc = TaskPushNotificationConfig::new("task-1", "https://example.com/webhook")
            .with_tenant("tenant-1")
            .with_id("config-1")
            .with_token("tok-123")
            .with_authentication(AuthenticationInfo::new("Bearer").with_credentials("secret"));
        let proto_tpnc = to_proto_task_push_notification_config(&tpnc);
        let back = from_proto_task_push_notification_config(&proto_tpnc);
        assert_eq!(tpnc, back);
    }

    #[test]
    fn test_send_message_request_roundtrip() {
        let req = SendMessageRequest::new(
            Message::new(Role::User, vec![Part::text("hello")])
                .with_message_id("m1")
                .with_context_id("ctx")
                .with_task_id("t1")
                .with_reference_task_ids(vec!["ref1".to_string()]),
        )
        .with_configuration(
            SendMessageConfiguration::default()
                .with_accepted_output_modes(vec!["text/plain".to_string()])
                .with_task_push_notification_config(
                    TaskPushNotificationConfig::new(String::new(), "http://push.example.com")
                        .with_id("pnc-1")
                        .with_token("tok")
                        .with_authentication(
                            AuthenticationInfo::new("Bearer").with_credentials("secret"),
                        ),
                )
                .with_history_length(5)
                .with_return_immediately(true),
        )
        .with_tenant("my-tenant");
        let proto = to_proto_send_message_request(&req);
        let back = from_proto_send_message_request(&proto).unwrap();
        assert_eq!(req.tenant, back.tenant);
        assert_eq!(
            req.message.unwrap().message_id,
            back.message.unwrap().message_id
        );
        assert_eq!(
            req.configuration.as_ref().unwrap().accepted_output_modes,
            back.configuration.as_ref().unwrap().accepted_output_modes
        );
        assert_eq!(
            req.configuration.as_ref().unwrap().history_length,
            back.configuration.as_ref().unwrap().history_length
        );
        assert_eq!(
            req.configuration.as_ref().unwrap().return_immediately,
            back.configuration.as_ref().unwrap().return_immediately
        );
    }

    #[test]
    fn test_send_message_request_minimal() {
        let proto = proto::SendMessageRequest {
            tenant: String::new(),
            message: Some(proto::Message::default()),
            configuration: None,
            metadata: None,
            ..Default::default()
        };
        let back = from_proto_send_message_request(&proto).unwrap();
        assert!(back.tenant.is_none());
        assert!(back.message.unwrap().parts.is_empty());
        assert!(back.configuration.is_none());
    }

    #[test]
    fn test_send_message_request_without_a_message_is_rejected() {
        let violation =
            from_proto_send_message_request(&proto::SendMessageRequest::default()).unwrap_err();
        assert_eq!(violation.field, "message");
        assert_eq!(violation.description, "is required");
    }

    // A2A 1.1: artifact updates to an existing task may come with no message.
    #[test]
    fn test_send_message_request_with_only_artifact_updates() {
        let update =
            TaskArtifactUpdateEvent::new("t1", "c1", Artifact::new("a1", vec![Part::text("x")]));
        let req = SendMessageRequest::from_artifact_updates(vec![update]);
        let proto = to_proto_send_message_request(&req);
        assert!(proto.message.is_none());
        assert_eq!(proto.artifact_updates.len(), 1);
        assert_eq!(from_proto_send_message_request(&proto).unwrap(), req);
    }

    #[test]
    fn test_get_task_request_roundtrip() {
        let req = GetTaskRequest::new("t1")
            .with_history_length(10)
            .with_tenant("ten");
        let proto = to_proto_get_task_request(&req);
        let back = from_proto_get_task_request(&proto);
        assert_eq!(req, back);
    }

    #[test]
    fn test_list_tasks_request_roundtrip() {
        let req = ListTasksRequest::default()
            .with_context_id("ctx-1")
            .with_status(TaskState::Working)
            .with_page_size(10)
            .with_page_token("token")
            .with_history_length(5)
            .with_include_artifacts(true)
            .with_tenant("my-tenant");
        let proto = to_proto_list_tasks_request(&req);
        let back = from_proto_list_tasks_request(&proto);
        assert_eq!(req.context_id, back.context_id);
        assert_eq!(req.status, back.status);
        assert_eq!(req.page_size, back.page_size);
        assert_eq!(req.page_token, back.page_token);
        assert_eq!(req.history_length, back.history_length);
        assert_eq!(req.include_artifacts, back.include_artifacts);
        assert_eq!(req.tenant, back.tenant);
    }

    #[test]
    fn test_from_proto_list_tasks_request_treats_zero_page_size_as_unset() {
        let proto = proto::ListTasksRequest {
            tenant: String::new(),
            context_id: "ctx-1".to_string(),
            status: 0,
            page_size: Some(0),
            page_token: String::new(),
            history_length: None,
            status_timestamp_after: None,
            include_artifacts: Some(false),
            ..Default::default()
        };

        let back = from_proto_list_tasks_request(&proto);
        assert_eq!(back.context_id.as_deref(), Some("ctx-1"));
        assert_eq!(back.page_size, None);
    }

    #[test]
    fn test_list_tasks_response_roundtrip() {
        let resp = ListTasksResponse::new(
            vec![Task::new("t1", "c1", TaskStatus::new(TaskState::Completed))],
            "next",
            10,
            1,
        );
        let proto = to_proto_list_tasks_response(&resp);
        let back = from_proto_list_tasks_response(&proto).unwrap();
        assert_eq!(resp.tasks.len(), back.tasks.len());
        assert_eq!(resp.next_page_token, back.next_page_token);
        assert_eq!(resp.page_size, back.page_size);
        assert_eq!(resp.total_size, back.total_size);
    }

    #[test]
    fn test_cancel_task_request_roundtrip() {
        let mut meta = HashMap::new();
        meta.insert("reason".to_string(), Value::String("user".to_string()));
        let req = CancelTaskRequest::new("t1")
            .with_metadata(meta)
            .with_tenant("ten");
        let proto = to_proto_cancel_task_request(&req);
        let back = from_proto_cancel_task_request(&proto);
        assert_eq!(req, back);
    }

    #[test]
    fn test_subscribe_to_task_request_roundtrip() {
        let req = SubscribeToTaskRequest::new("t1").with_tenant("ten");
        let proto = to_proto_subscribe_to_task_request(&req);
        let back = from_proto_subscribe_to_task_request(&proto);
        assert_eq!(req, back);
    }

    #[test]
    fn test_get_extended_agent_card_request_roundtrip() {
        let req = GetExtendedAgentCardRequest::default().with_tenant("ten");
        let proto = to_proto_get_extended_agent_card_request(&req);
        let back = from_proto_get_extended_agent_card_request(&proto);
        assert_eq!(req, back);
    }

    #[test]
    fn test_get_push_notification_config_request_roundtrip() {
        let req = GetTaskPushNotificationConfigRequest::new("t1", "cfg1").with_tenant("ten");
        let proto = to_proto_get_task_push_notification_config_request(&req);
        let back = from_proto_get_task_push_notification_config_request(&proto);
        assert_eq!(req, back);
    }

    #[test]
    fn test_delete_push_notification_config_request_roundtrip() {
        let req = DeleteTaskPushNotificationConfigRequest::new("t1", "cfg1").with_tenant("ten");
        let proto = to_proto_delete_task_push_notification_config_request(&req);
        let back = from_proto_delete_task_push_notification_config_request(&proto);
        assert_eq!(req, back);
    }

    #[test]
    fn test_list_push_notification_configs_request_roundtrip() {
        let req = ListTaskPushNotificationConfigsRequest::new("t1")
            .with_page_size(5)
            .with_page_token("tok")
            .with_tenant("ten");
        let proto = to_proto_list_task_push_notification_configs_request(&req);
        let back = from_proto_list_task_push_notification_configs_request(&proto);
        assert_eq!(req, back);
    }

    #[test]
    fn test_list_push_notification_configs_response_roundtrip() {
        let resp = ListTaskPushNotificationConfigsResponse::new(vec![
            TaskPushNotificationConfig::new("t1", "http://x.com").with_id("c1"),
        ])
        .with_next_page_token("next");
        let proto = to_proto_list_task_push_notification_configs_response(&resp);
        let back = from_proto_list_task_push_notification_configs_response(&proto);
        assert_eq!(resp.configs.len(), back.configs.len());
        assert_eq!(resp.next_page_token, back.next_page_token);
    }

    #[test]
    fn test_send_message_response_message_roundtrip() {
        let msg = Message::new(Role::Agent, vec![Part::text("hi")]);
        let resp = SendMessageResponse::Message(msg);
        let proto = to_proto_send_message_response(&resp);
        let back = from_proto_send_message_response(&proto).unwrap().unwrap();
        assert!(matches!(back, SendMessageResponse::Message(_)));
    }

    #[test]
    fn test_send_message_response_none() {
        let proto = proto::SendMessageResponse { payload: None };
        assert!(from_proto_send_message_response(&proto).unwrap().is_none());
    }

    #[test]
    fn test_stream_response_task_roundtrip() {
        let task = Task::new("t1", "c1", TaskStatus::new(TaskState::Completed));
        let sr = StreamResponse::Task(task);
        let proto = to_proto_stream_response(&sr);
        let back = from_proto_stream_response(&proto).unwrap().unwrap();
        assert!(matches!(back, StreamResponse::Task(_)));
    }

    #[test]
    fn test_stream_response_message_roundtrip() {
        let msg = Message::new(Role::Agent, vec![Part::text("hi")]);
        let sr = StreamResponse::Message(msg);
        let proto = to_proto_stream_response(&sr);
        let back = from_proto_stream_response(&proto).unwrap().unwrap();
        assert!(matches!(back, StreamResponse::Message(_)));
    }

    #[test]
    fn test_stream_response_artifact_update_roundtrip() {
        let sr = StreamResponse::ArtifactUpdate(
            TaskArtifactUpdateEvent::new(
                "t1",
                "c1",
                Artifact::new("a1", vec![Part::text("data")])
                    .with_name("file")
                    .with_extensions(vec!["ext-1".to_string()]),
            )
            .with_append(true)
            .with_last_chunk(true),
        );
        let proto = to_proto_stream_response(&sr);
        let back = from_proto_stream_response(&proto).unwrap().unwrap();
        assert!(matches!(back, StreamResponse::ArtifactUpdate(_)));
    }

    #[test]
    fn test_stream_response_none() {
        let proto = proto::StreamResponse { payload: None };
        assert!(from_proto_stream_response(&proto).unwrap().is_none());
    }

    #[test]
    fn test_security_scheme_http_auth_roundtrip() {
        let ss = SecurityScheme::HttpAuth(
            HttpAuthSecurityScheme::new("bearer")
                .with_description("Bearer token")
                .with_bearer_format("JWT"),
        );
        let proto = to_proto_security_scheme(&ss);
        let back = from_proto_security_scheme(&proto).unwrap();
        assert_eq!(ss, back);
    }

    #[test]
    fn test_security_scheme_openid_roundtrip() {
        let ss = SecurityScheme::OpenIdConnect(OpenIdConnectSecurityScheme::new(
            "https://example.com/.well-known/openid",
        ));
        let proto = to_proto_security_scheme(&ss);
        let back = from_proto_security_scheme(&proto).unwrap();
        assert_eq!(ss, back);
    }

    #[test]
    fn test_security_scheme_mtls_roundtrip() {
        let ss =
            SecurityScheme::MutualTls(MutualTlsSecurityScheme::default().with_description("mTLS"));
        let proto = to_proto_security_scheme(&ss);
        let back = from_proto_security_scheme(&proto).unwrap();
        assert_eq!(ss, back);
    }

    #[test]
    fn test_security_scheme_none() {
        let proto = proto::SecurityScheme { scheme: None };
        assert!(from_proto_security_scheme(&proto).is_none());
    }

    #[test]
    fn test_oauth_flows_authorization_code_roundtrip() {
        let flows = OAuthFlows::AuthorizationCode(
            AuthorizationCodeOAuthFlow::new(
                "https://auth.example.com",
                "https://token.example.com",
                {
                    let mut s = HashMap::new();
                    s.insert("read".to_string(), "Read access".to_string());
                    s
                },
            )
            .with_refresh_url("https://refresh.example.com")
            .with_pkce_required(true),
        );
        let proto = to_proto_oauth_flows(&flows);
        let back = from_proto_oauth_flows(&proto).unwrap();
        assert_eq!(flows, back);
    }

    #[test]
    fn test_oauth_flows_client_credentials_roundtrip() {
        let flows = OAuthFlows::ClientCredentials(ClientCredentialsOAuthFlow::new(
            "https://token.example.com",
            HashMap::new(),
        ));
        let proto = to_proto_oauth_flows(&flows);
        let back = from_proto_oauth_flows(&proto).unwrap();
        assert_eq!(flows, back);
    }

    #[test]
    fn test_oauth_flows_device_code_roundtrip() {
        let flows = OAuthFlows::DeviceCode(DeviceCodeOAuthFlow::new(
            "https://device.example.com",
            "https://token.example.com",
            HashMap::new(),
        ));
        let proto = to_proto_oauth_flows(&flows);
        let back = from_proto_oauth_flows(&proto).unwrap();
        assert_eq!(flows, back);
    }

    #[test]
    fn test_oauth_flows_implicit_roundtrip() {
        let flows = OAuthFlows::Implicit(ImplicitOAuthFlow::new(
            "https://auth.example.com",
            HashMap::new(),
        ));
        let proto = to_proto_oauth_flows(&flows);
        let back = from_proto_oauth_flows(&proto).unwrap();
        assert_eq!(flows, back);
    }

    #[test]
    fn test_oauth_flows_password_roundtrip() {
        let flows = OAuthFlows::Password(PasswordOAuthFlow::new(
            "https://token.example.com",
            HashMap::new(),
        ));
        let proto = to_proto_oauth_flows(&flows);
        let back = from_proto_oauth_flows(&proto).unwrap();
        assert_eq!(flows, back);
    }

    #[test]
    fn test_oauth_flows_none() {
        let proto = proto::OAuthFlows { flow: None };
        assert!(from_proto_oauth_flows(&proto).is_none());
    }

    #[test]
    fn test_security_scheme_oauth2_roundtrip() {
        let ss = SecurityScheme::OAuth2(
            OAuth2SecurityScheme::new(OAuthFlows::ClientCredentials(
                ClientCredentialsOAuthFlow::new("https://token.example.com", HashMap::new()),
            ))
            .with_description("OAuth2")
            .with_oauth2_metadata_url("https://meta.example.com"),
        );
        let proto = to_proto_security_scheme(&ss);
        let back = from_proto_security_scheme(&proto).unwrap();
        assert_eq!(ss, back);
    }

    #[test]
    fn test_agent_skill_with_all_fields() {
        let skill = AgentSkill::new("s1", "Skill", "A skill", vec!["tag1".to_string()])
            .with_examples(vec!["example1".to_string()])
            .with_input_modes(vec!["text/plain".to_string()])
            .with_output_modes(vec!["application/json".to_string()])
            .with_security_requirements(vec![{
                let mut r = HashMap::new();
                r.insert("api_key".to_string(), vec!["read".to_string()]);
                r
            }]);
        let proto = to_proto_agent_skill(&skill);
        let back = from_proto_agent_skill(&proto);
        assert_eq!(skill, back);
    }

    #[test]
    fn test_agent_extension_roundtrip() {
        let ext = AgentExtension::new("https://ext.example.com")
            .with_description("An extension")
            .with_required(true)
            .with_params({
                let mut m = HashMap::new();
                m.insert("key".to_string(), Value::String("val".to_string()));
                m
            });
        let proto = to_proto_agent_extension(&ext);
        let back = from_proto_agent_extension(&proto);
        assert_eq!(ext, back);
    }

    #[test]
    fn test_agent_capabilities_with_extensions() {
        let caps = AgentCapabilities::default()
            .with_streaming(true)
            .with_push_notifications(true)
            .with_extensions(vec![AgentExtension::new("ext://1")])
            .with_extended_agent_card(true);
        let proto = to_proto_agent_capabilities(&caps);
        let back = from_proto_agent_capabilities(&proto);
        assert_eq!(caps, back);
    }

    #[test]
    fn test_agent_card_with_security_and_signatures() {
        let card = AgentCard::new("Secure Agent", "Agent with security", "2.0")
            .with_supported_interfaces(vec![AgentInterface::new("http://localhost", "JSONRPC")])
            .with_default_input_modes(vec!["text/plain".to_string()])
            .with_default_output_modes(vec!["text/plain".to_string()])
            .with_provider(AgentProvider::new("ACME", "https://acme.com"))
            .with_documentation_url("https://docs.acme.com")
            .with_icon_url("https://acme.com/icon.png")
            .with_security_schemes({
                let mut m = HashMap::new();
                m.insert(
                    "api_key".to_string(),
                    SecurityScheme::ApiKey(ApiKeySecurityScheme::new("header", "X-Key")),
                );
                m
            })
            .with_security_requirements(vec![{
                let mut r = HashMap::new();
                r.insert("api_key".to_string(), vec![]);
                r
            }])
            .with_signatures(vec![AgentCardSignature::new(
                "eyJ0eXAiOiJKV1QifQ",
                "abc123",
            )]);
        let proto = to_proto_agent_card(&card);
        let back = from_proto_agent_card(&proto);
        assert_eq!(card, back);
    }

    #[test]
    fn test_timestamp_roundtrip() {
        use chrono::Utc;
        let now = Utc::now();
        let proto = to_proto_timestamp(&now).expect("current time is within proto range");
        let back = from_proto_timestamp(&proto).unwrap();
        // Compare to microsecond level (proto loses sub-nanosecond)
        assert_eq!(now.timestamp(), back.timestamp());
    }

    #[test]
    fn test_to_proto_timestamp_rejects_out_of_range() {
        // Regression for #261: a chrono value beyond google.protobuf.Timestamp's
        // range must not silently convert into unparseable protojson.
        let too_late = chrono::DateTime::from_timestamp(300_000_000_000, 0).unwrap();
        assert!(to_proto_timestamp(&too_late).is_none());
        // Both inclusive boundaries still convert.
        let max = chrono::DateTime::from_timestamp(PROTO_TIMESTAMP_MAX_SECONDS, 0).unwrap();
        let min = chrono::DateTime::from_timestamp(PROTO_TIMESTAMP_MIN_SECONDS, 0).unwrap();
        assert!(to_proto_timestamp(&max).is_some());
        assert!(to_proto_timestamp(&min).is_some());
        // One second past each boundary must be rejected (off-by-one guard).
        let past_max =
            chrono::DateTime::from_timestamp(PROTO_TIMESTAMP_MAX_SECONDS + 1, 0).unwrap();
        let past_min =
            chrono::DateTime::from_timestamp(PROTO_TIMESTAMP_MIN_SECONDS - 1, 0).unwrap();
        assert!(to_proto_timestamp(&past_max).is_none());
        assert!(to_proto_timestamp(&past_min).is_none());
    }

    #[test]
    fn test_task_status_out_of_range_timestamp_roundtrips() {
        // The exact class of value fuzz target 2 (#238) surfaced: an out-of-range
        // status timestamp must drop to None rather than yield a TaskStatus that
        // this crate can serialize but not read back.
        let ts = {
            let mut status = TaskStatus::new(TaskState::Working);
            status.timestamp = chrono::DateTime::from_timestamp(4_650_000_000_000, 0);
            status
        };
        assert!(ts.timestamp.is_some(), "chrono represents the wide value");
        let proto = to_proto_task_status(&ts);
        assert!(
            proto.timestamp.is_none(),
            "out-of-range timestamp is dropped, not emitted"
        );
        let back = from_proto_task_status(&proto).unwrap();
        assert!(back.timestamp.is_none());
    }

    #[test]
    fn test_task_status_with_timestamp() {
        let ts = {
            let mut status = TaskStatus::new(TaskState::Completed)
                .with_message(Message::new(Role::Agent, vec![Part::text("done")]));
            status.timestamp = chrono::DateTime::from_timestamp(1700000000, 0);
            status
        };
        let proto = to_proto_task_status(&ts);
        let back = from_proto_task_status(&proto).unwrap();
        assert_eq!(ts.state, back.state);
        assert!(back.timestamp.is_some());
        assert!(back.message.is_some());
    }

    #[test]
    fn test_task_with_history() {
        let task = Task::new("t1", "c1", TaskStatus::new(TaskState::Completed))
            .with_history(vec![
                Message::new(Role::User, vec![Part::text("q")]),
                Message::new(Role::Agent, vec![Part::text("a")]),
            ])
            .with_metadata({
                let mut m = HashMap::new();
                m.insert("k".to_string(), Value::Bool(true));
                m
            });
        let proto = to_proto_task(&task);
        let back = from_proto_task(&proto).unwrap();
        assert!(back.history.is_some());
        assert_eq!(back.history.unwrap().len(), 2);
        assert!(back.metadata.is_some());
    }

    #[test]
    fn test_part_url_roundtrip() {
        let part = Part::url("https://example.com/file.txt");
        let proto = to_proto_part(&part);
        let back = from_proto_part(&proto).unwrap();
        assert_eq!(part, back);
    }

    #[test]
    fn test_part_data_roundtrip() {
        let data = serde_json::json!({"nested": [1, 2, 3], "ratio": 0.5});
        let part = Part::data(data);
        let proto = to_proto_part(&part);
        let back = from_proto_part(&proto).unwrap();
        assert_eq!(part, back);
    }

    #[test]
    fn test_part_none_content() {
        let proto = proto::Part {
            content: None,
            filename: String::new(),
            media_type: String::new(),
            metadata: None,
        };
        let violation = from_proto_part(&proto).unwrap_err();
        assert_eq!(violation.field, "");
        assert_eq!(
            violation.description,
            "must have one of: text, raw, url, data"
        );
    }

    fn empty_part_message() -> proto::Message {
        proto::Message {
            message_id: "m1".to_string(),
            parts: vec![to_proto_part(&Part::text("ok")), proto::Part::default()],
            ..Default::default()
        }
    }

    fn valid_message() -> proto::Message {
        to_proto_message(&Message::new(Role::Agent, vec![Part::text("ok")]))
    }

    /// A part without content is rejected wherever it is nested, and the
    /// violation names it by its JSON path from the converted message.
    #[test]
    fn test_part_without_content_is_named_by_its_path() {
        let bad = empty_part_message;
        let task = |task: proto::Task| proto::Task {
            id: "t1".to_string(),
            ..task
        };
        let in_history = task(proto::Task {
            history: vec![valid_message(), bad()],
            ..Default::default()
        });
        let in_artifact = task(proto::Task {
            artifacts: vec![proto::Artifact {
                artifact_id: "a1".to_string(),
                parts: vec![proto::Part::default()],
                ..Default::default()
            }],
            ..Default::default()
        });
        let in_status = task(proto::Task {
            status: Some(proto::TaskStatus {
                message: Some(bad()),
                ..Default::default()
            }),
            ..Default::default()
        });
        let field = |result: Result<(), FieldViolation>| result.unwrap_err().field;

        assert_eq!(field(from_proto_message(&bad()).map(drop)), "parts[1]");
        assert_eq!(
            field(from_proto_task(&in_history).map(drop)),
            "history[1].parts[1]"
        );
        assert_eq!(
            field(from_proto_task(&in_artifact).map(drop)),
            "artifacts[0].parts[0]"
        );
        assert_eq!(
            field(from_proto_task(&in_status).map(drop)),
            "status.message.parts[1]"
        );
        assert_eq!(
            field(
                from_proto_send_message_request(&proto::SendMessageRequest {
                    message: Some(bad()),
                    ..Default::default()
                })
                .map(drop)
            ),
            "message.parts[1]"
        );
        assert_eq!(
            field(
                from_proto_list_tasks_response(&proto::ListTasksResponse {
                    tasks: vec![proto::Task::default(), in_history.clone()],
                    ..Default::default()
                })
                .map(drop)
            ),
            "tasks[1].history[1].parts[1]"
        );

        use proto::send_message_response::Payload as Sent;
        for (payload, path) in [
            (
                Sent::Task(in_artifact.clone()),
                "task.artifacts[0].parts[0]",
            ),
            (Sent::Message(bad()), "message.parts[1]"),
        ] {
            let response = proto::SendMessageResponse {
                payload: Some(payload),
            };
            assert_eq!(
                field(from_proto_send_message_response(&response).map(drop)),
                path
            );
        }

        use proto::stream_response::Payload as Event;
        for (payload, path) in [
            (
                Event::Task(in_status.clone()),
                "task.status.message.parts[1]",
            ),
            (Event::Message(bad()), "message.parts[1]"),
            (
                Event::StatusUpdate(proto::TaskStatusUpdateEvent {
                    status: in_status.status.clone(),
                    ..Default::default()
                }),
                "statusUpdate.status.message.parts[1]",
            ),
            (
                Event::ArtifactUpdate(proto::TaskArtifactUpdateEvent {
                    artifact: Some(in_artifact.artifacts[0].clone()),
                    ..Default::default()
                }),
                "artifactUpdate.artifact.parts[0]",
            ),
        ] {
            let response = proto::StreamResponse {
                payload: Some(payload),
            };
            assert_eq!(field(from_proto_stream_response(&response).map(drop)), path);
        }
    }

    /// The same violation is the caller's fault in a request and the peer's
    /// in a response.
    #[test]
    fn test_a_violation_is_invalid_params_in_a_request_and_internal_in_a_response() {
        let violation = || from_proto_message(&empty_part_message()).unwrap_err();

        let request = invalid_request(within("message", violation()));
        assert_eq!(request.code, a2a::error_code::INVALID_PARAMS);
        assert_eq!(
            request.message,
            "message.parts[1]: must have one of: text, raw, url, data"
        );

        let response = invalid_response(from_proto_part(&proto::Part::default()).unwrap_err());
        assert_eq!(response.code, a2a::error_code::INTERNAL_ERROR);
        assert_eq!(
            response.message,
            "invalid response: must have one of: text, raw, url, data"
        );
    }

    #[test]
    fn test_json_value_list_roundtrip() {
        let val = Value::Array(vec![
            Value::String("a".to_string()),
            Value::Number(serde_json::Number::from(42)),
            Value::Bool(false),
            Value::Null,
        ]);
        let proto = json_value_to_proto_value(&val);
        let back = proto_value_to_json_value(&proto);
        // Numbers get stored as f64
        assert!(back.is_array());
        assert_eq!(back.as_array().unwrap().len(), 4);
    }

    #[test]
    fn test_proto_value_none_kind() {
        let v = prost_types::Value { kind: None };
        assert_eq!(proto_value_to_json_value(&v), Value::Null);
    }

    #[test]
    fn test_create_push_notification_config_request_roundtrip() {
        let req = TaskPushNotificationConfig::new("t1", "http://cb.example.com")
            .with_id("c1")
            .with_token("tok")
            .with_tenant("ten");
        let proto = to_proto_create_task_push_notification_config_request(&req);
        let back = from_proto_create_task_push_notification_config_request(&proto);
        assert_eq!(req.task_id, back.task_id);
        assert_eq!(req.url, back.url);
    }

    #[test]
    fn test_authentication_info_roundtrip() {
        let auth = AuthenticationInfo::new("Bearer").with_credentials("token123");
        let proto = to_proto_authentication_info(&auth);
        let back = from_proto_authentication_info(&proto);
        assert_eq!(auth, back);
    }

    #[test]
    fn test_authentication_info_no_credentials() {
        let auth = AuthenticationInfo::new("Bearer");
        let proto = to_proto_authentication_info(&auth);
        let back = from_proto_authentication_info(&proto);
        assert_eq!(auth, back);
    }

    #[test]
    fn test_agent_interface_roundtrip() {
        let iface = AgentInterface::new("http://localhost:8080", "JSONRPC")
            .with_protocol_version("1.0")
            .with_tenant("ten");
        let proto = to_proto_agent_interface(&iface);
        let back = from_proto_agent_interface(&proto);
        assert_eq!(iface, back);
    }

    #[test]
    fn test_agent_interface_roundtrip_normalizes_grpc_http_scheme() {
        let mut iface = AgentInterface::new("localhost:50051", TRANSPORT_PROTOCOL_GRPC)
            .with_protocol_version("1.0")
            .with_tenant("ten");
        // `new` would normalize the scheme away.
        iface.url = "http://localhost:50051".to_string();

        let proto = to_proto_agent_interface(&iface);
        assert_eq!(proto.url, "localhost:50051");

        let back = from_proto_agent_interface(&proto);
        assert_eq!(back.url, "localhost:50051");
        assert_eq!(back.protocol_binding, TRANSPORT_PROTOCOL_GRPC);
        assert_eq!(back.protocol_version, "1.0");
        assert_eq!(back.tenant.as_deref(), Some("ten"));
    }

    #[test]
    fn test_agent_card_signature_with_header() {
        let sig = AgentCardSignature::new("eyJ0eXAiOiJKV1QifQ", "sig123").with_header({
            let mut m = HashMap::new();
            m.insert("kid".to_string(), Value::String("key1".to_string()));
            m
        });
        let proto = to_proto_agent_card_signature(&sig);
        let back = from_proto_agent_card_signature(&proto);
        assert_eq!(sig, back);
    }

    #[test]
    fn test_send_message_configuration_defaults() {
        let config = SendMessageConfiguration::default();
        let proto = to_proto_send_message_configuration(&config);
        let back = from_proto_send_message_configuration(&proto);
        assert_eq!(config, back);
    }

    #[test]
    fn test_security_requirement_roundtrip() {
        let mut req: SecurityRequirement = HashMap::new();
        req.insert(
            "oauth2".to_string(),
            vec!["read".to_string(), "write".to_string()],
        );
        req.insert("api_key".to_string(), vec![]);
        let proto = to_proto_security_requirement(&req);
        let back = from_proto_security_requirement(&proto);
        assert_eq!(req, back);
    }
}
