// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[cfg(feature = "fuzzing")]
use crate::types::fuzz_support;
use crate::types::*;

/// Reads the one member of a field-presence union: the first of `keys` that
/// `raw` has, or `None` if it has none of them.
fn union_member<'a>(
    raw: &'a HashMap<String, Value>,
    keys: &[&'static str],
) -> Option<(&'static str, &'a Value)> {
    keys.iter()
        .find_map(|key| raw.get(*key).map(|value| (*key, value)))
}

fn member<T: serde::de::DeserializeOwned, E: serde::de::Error>(value: &Value) -> Result<T, E> {
    T::deserialize(value).map_err(E::custom)
}

// ---------------------------------------------------------------------------
// StreamResponse (field-presence union)
// ---------------------------------------------------------------------------

/// A streaming event. Uses field-presence serialization for wire compatibility.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
pub enum StreamResponse {
    Task(Task),
    Message(Message),
    StatusUpdate(TaskStatusUpdateEvent),
    ArtifactUpdate(TaskArtifactUpdateEvent),
    /// A message appended to the task, such as client input.
    MessageUpdate(TaskMessageUpdateEvent),
    /// The rejection of one client request on a live stream.
    Error(StreamError),
}

impl Serialize for StreamResponse {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(1))?;
        match self {
            StreamResponse::Task(t) => map.serialize_entry("task", t)?,
            StreamResponse::Message(m) => map.serialize_entry("message", m)?,
            StreamResponse::StatusUpdate(s) => map.serialize_entry("statusUpdate", s)?,
            StreamResponse::ArtifactUpdate(a) => map.serialize_entry("artifactUpdate", a)?,
            StreamResponse::MessageUpdate(m) => map.serialize_entry("messageUpdate", m)?,
            StreamResponse::Error(e) => map.serialize_entry("error", e)?,
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for StreamResponse {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw: HashMap<String, Value> = HashMap::deserialize(deserializer)?;
        let keys = [
            "message",
            "task",
            "statusUpdate",
            "artifactUpdate",
            "messageUpdate",
            "error",
        ];
        match union_member(&raw, &keys) {
            Some(("message", v)) => Ok(StreamResponse::Message(member(v)?)),
            Some(("task", v)) => Ok(StreamResponse::Task(member(v)?)),
            Some(("statusUpdate", v)) => Ok(StreamResponse::StatusUpdate(member(v)?)),
            Some(("artifactUpdate", v)) => Ok(StreamResponse::ArtifactUpdate(member(v)?)),
            Some(("messageUpdate", v)) => Ok(StreamResponse::MessageUpdate(member(v)?)),
            Some(("error", v)) => Ok(StreamResponse::Error(member(v)?)),
            _ => Err(serde::de::Error::custom("unknown StreamResponse variant")),
        }
    }
}

// ---------------------------------------------------------------------------
// TaskStatusUpdateEvent
// ---------------------------------------------------------------------------

/// Event: a task's status has changed.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct TaskStatusUpdateEvent {
    pub task_id: TaskId,
    pub context_id: String,
    pub status: TaskStatus,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "fuzzing", arbitrary(default))]
    pub metadata: Option<HashMap<String, Value>>,

    /// The task's generation after this change.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "int64::serialize",
        deserialize_with = "int64::deserialize_generation"
    )]
    pub generation: Option<i64>,

    /// When the change happened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "fuzzing", arbitrary(with = fuzz_support::bounded_timestamp))]
    pub timestamp: Option<DateTime<Utc>>,
}

impl TaskStatusUpdateEvent {
    /// A status change of the task, without metadata.
    pub fn new(
        task_id: impl Into<String>,
        context_id: impl Into<String>,
        status: TaskStatus,
    ) -> Self {
        TaskStatusUpdateEvent {
            task_id: task_id.into(),
            context_id: context_id.into(),
            status,
            metadata: None,
            generation: None,
            timestamp: None,
        }
    }

    /// Sets [`metadata`](Self::metadata).
    pub fn with_metadata(mut self, metadata: HashMap<String, Value>) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Sets [`generation`](Self::generation).
    pub fn with_generation(mut self, generation: i64) -> Self {
        self.generation = Some(generation);
        self
    }

    /// Sets [`timestamp`](Self::timestamp).
    pub fn with_timestamp(mut self, timestamp: DateTime<Utc>) -> Self {
        self.timestamp = Some(timestamp);
        self
    }
}

// ---------------------------------------------------------------------------
// TaskArtifactUpdateEvent
// ---------------------------------------------------------------------------

/// Event: an artifact has been generated or updated.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct TaskArtifactUpdateEvent {
    pub task_id: TaskId,
    pub context_id: String,
    pub artifact: Artifact,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append: Option<bool>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_chunk: Option<bool>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "fuzzing", arbitrary(default))]
    pub metadata: Option<HashMap<String, Value>>,

    /// The task's generation after this update.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "int64::serialize",
        deserialize_with = "int64::deserialize_generation"
    )]
    pub generation: Option<i64>,
}

impl TaskArtifactUpdateEvent {
    /// A new or changed artifact of the task, as one whole chunk.
    pub fn new(
        task_id: impl Into<String>,
        context_id: impl Into<String>,
        artifact: Artifact,
    ) -> Self {
        TaskArtifactUpdateEvent {
            task_id: task_id.into(),
            context_id: context_id.into(),
            artifact,
            append: None,
            last_chunk: None,
            metadata: None,
            generation: None,
        }
    }

    /// Sets [`append`](Self::append).
    pub fn with_append(mut self, append: bool) -> Self {
        self.append = Some(append);
        self
    }

    /// Sets [`last_chunk`](Self::last_chunk).
    pub fn with_last_chunk(mut self, last_chunk: bool) -> Self {
        self.last_chunk = Some(last_chunk);
        self
    }

    /// Sets [`metadata`](Self::metadata).
    pub fn with_metadata(mut self, metadata: HashMap<String, Value>) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Sets [`generation`](Self::generation).
    pub fn with_generation(mut self, generation: i64) -> Self {
        self.generation = Some(generation);
        self
    }
}

// ---------------------------------------------------------------------------
// TaskMessageUpdateEvent
// ---------------------------------------------------------------------------

/// Event: a message was appended to the task, such as client input.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct TaskMessageUpdateEvent {
    pub task_id: TaskId,
    pub context_id: String,
    pub message: Message,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "fuzzing", arbitrary(default))]
    pub metadata: Option<HashMap<String, Value>>,

    /// The task's generation after the message was appended.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "int64::serialize",
        deserialize_with = "int64::deserialize_generation"
    )]
    pub generation: Option<i64>,

    /// When the message was appended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "fuzzing", arbitrary(with = fuzz_support::bounded_timestamp))]
    pub timestamp: Option<DateTime<Utc>>,
}

impl TaskMessageUpdateEvent {
    /// A message appended to the task, without metadata.
    pub fn new(
        task_id: impl Into<String>,
        context_id: impl Into<String>,
        message: Message,
    ) -> Self {
        TaskMessageUpdateEvent {
            task_id: task_id.into(),
            context_id: context_id.into(),
            message,
            metadata: None,
            generation: None,
            timestamp: None,
        }
    }

    /// Sets [`metadata`](Self::metadata).
    pub fn with_metadata(mut self, metadata: HashMap<String, Value>) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Sets [`generation`](Self::generation).
    pub fn with_generation(mut self, generation: i64) -> Self {
        self.generation = Some(generation);
        self
    }

    /// Sets [`timestamp`](Self::timestamp).
    pub fn with_timestamp(mut self, timestamp: DateTime<Utc>) -> Self {
        self.timestamp = Some(timestamp);
        self
    }
}

// ---------------------------------------------------------------------------
// StreamError
// ---------------------------------------------------------------------------

/// The rejection of one client request on a live stream. The stream stays
/// open.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct StreamError {
    /// The task the rejected request applied to, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,

    /// Why the request was rejected, with the codes of the equivalent unary
    /// operation, such as `INVALID_ARGUMENT`.
    pub code: String,

    /// A description for a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,

    /// The `messageId` of the rejected message, or the `artifactId` of the
    /// rejected artifact update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_id: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "fuzzing", arbitrary(default))]
    pub metadata: Option<HashMap<String, Value>>,
}

impl StreamError {
    /// A rejection with `code` and nothing else.
    pub fn new(code: impl Into<String>) -> Self {
        StreamError {
            task_id: None,
            code: code.into(),
            message: None,
            reference_id: None,
            metadata: None,
        }
    }

    /// Sets [`task_id`](Self::task_id).
    pub fn with_task_id(mut self, task_id: impl Into<String>) -> Self {
        self.task_id = Some(task_id.into());
        self
    }

    /// Sets [`message`](Self::message).
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// Sets [`reference_id`](Self::reference_id).
    pub fn with_reference_id(mut self, reference_id: impl Into<String>) -> Self {
        self.reference_id = Some(reference_id.into());
        self
    }

    /// Sets [`metadata`](Self::metadata).
    pub fn with_metadata(mut self, metadata: HashMap<String, Value>) -> Self {
        self.metadata = Some(metadata);
        self
    }
}

// ---------------------------------------------------------------------------
// StreamRequest (field-presence union)
// ---------------------------------------------------------------------------

/// One client request on a live stream.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
pub struct StreamRequest {
    /// Must match the `tenant` of the selected `AgentInterface`, when that
    /// is set.
    pub tenant: Option<String>,

    pub payload: StreamRequestPayload,
}

/// What a [`StreamRequest`] asks for.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
// One per request: boxing the send would cost every caller for no gain.
#[allow(clippy::large_enum_variant)]
pub enum StreamRequestPayload {
    /// Send a message, with its configuration.
    Request(SendMessageRequest),
    /// Attach to an existing task. Only valid as the first request of a
    /// stream.
    Subscribe(SubscribeToTaskRequest),
}

impl StreamRequest {
    /// A request without a tenant.
    pub fn new(payload: StreamRequestPayload) -> Self {
        StreamRequest {
            tenant: None,
            payload,
        }
    }

    /// Sets [`tenant`](Self::tenant).
    pub fn with_tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }
}

impl Serialize for StreamRequest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        if let Some(tenant) = &self.tenant {
            map.serialize_entry("tenant", tenant)?;
        }
        match &self.payload {
            StreamRequestPayload::Request(r) => map.serialize_entry("request", r)?,
            StreamRequestPayload::Subscribe(s) => map.serialize_entry("subscribe", s)?,
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for StreamRequest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw: HashMap<String, Value> = HashMap::deserialize(deserializer)?;
        let tenant = match raw.get("tenant") {
            None | Some(Value::Null) => None,
            Some(v) => Some(member(v)?),
        };
        let payload = match union_member(&raw, &["request", "subscribe"]) {
            Some(("request", v)) => StreamRequestPayload::Request(member(v)?),
            Some(("subscribe", v)) => StreamRequestPayload::Subscribe(member(v)?),
            _ => return Err(serde::de::Error::custom("unknown StreamRequest payload")),
        };
        Ok(StreamRequest { tenant, payload })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_stream_response_status_update_serde() {
        let event = StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
            "t1",
            "c1",
            TaskStatus::new(TaskState::Working),
        ));
        let json = serde_json::to_string(&event).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert!(v.get("statusUpdate").is_some());

        let back: StreamResponse = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, StreamResponse::StatusUpdate(_)));
    }

    #[test]
    fn test_stream_response_task_serde() {
        let task = Task::new("t1", "c1", TaskStatus::new(TaskState::Completed));
        let event = StreamResponse::Task(task.clone());
        let json = serde_json::to_string(&event).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert!(v.get("task").is_some());
        let back: StreamResponse = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, StreamResponse::Task(_)));
    }

    #[test]
    fn test_stream_response_message_serde() {
        let msg = Message::new(Role::Agent, vec![Part::text("hello")]);
        let event = StreamResponse::Message(msg);
        let json = serde_json::to_string(&event).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert!(v.get("message").is_some());
        let back: StreamResponse = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, StreamResponse::Message(_)));
    }

    #[test]
    fn test_stream_response_artifact_update_serde() {
        let event = StreamResponse::ArtifactUpdate(
            TaskArtifactUpdateEvent::new("t1", "c1", Artifact::new("a1", vec![]))
                .with_append(true)
                .with_last_chunk(false),
        );
        let json = serde_json::to_string(&event).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert!(v.get("artifactUpdate").is_some());
        let back: StreamResponse = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, StreamResponse::ArtifactUpdate(_)));
    }

    #[test]
    fn test_stream_response_unknown_variant() {
        let json = r#"{"unknown": {}}"#;
        let result = serde_json::from_str::<StreamResponse>(json);
        assert!(result.is_err());
    }

    #[test]
    fn test_task_status_update_event_with_metadata() {
        let mut meta = HashMap::new();
        meta.insert("key".to_string(), Value::String("val".to_string()));
        let status =
            TaskStatus::new(TaskState::Working).with_message(Message::new(Role::Agent, vec![]));
        let event = TaskStatusUpdateEvent::new("t1", "c1", status).with_metadata(meta);
        let json = serde_json::to_string(&event).unwrap();
        let back: TaskStatusUpdateEvent = serde_json::from_str(&json).unwrap();
        assert!(back.metadata.is_some());
        assert_eq!(back.status.state, TaskState::Working);
    }

    #[test]
    fn test_task_artifact_update_event_full() {
        let artifact = Artifact::new("a1", vec![Part::text("content")])
            .with_name("file.txt")
            .with_description("A file");
        let event = TaskArtifactUpdateEvent::new("t1", "c1", artifact).with_last_chunk(true);
        let json = serde_json::to_string(&event).unwrap();
        let back: TaskArtifactUpdateEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(back.last_chunk, Some(true));
        assert!(back.append.is_none());
    }

    #[test]
    fn test_1_1_event_fields_serde() {
        let at = DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
            .unwrap()
            .to_utc();
        let status = TaskStatusUpdateEvent::new("t1", "c1", TaskStatus::new(TaskState::Working))
            .with_generation(3)
            .with_timestamp(at);
        let artifact = TaskArtifactUpdateEvent::new("t1", "c1", Artifact::new("a1", vec![]))
            .with_generation(4);
        let message = TaskMessageUpdateEvent::new(
            "t1",
            "c1",
            Message::new(Role::User, vec![Part::text("more")]).with_message_id("m2"),
        )
        .with_generation(5)
        .with_timestamp(at);
        let error = StreamError::new("UNAVAILABLE")
            .with_task_id("t1")
            .with_message("not accepting input")
            .with_reference_id("m3");

        for (event, expected) in [
            (
                StreamResponse::StatusUpdate(status),
                json!({"statusUpdate": {
                    "taskId": "t1", "contextId": "c1",
                    "status": {"state": "TASK_STATE_WORKING"},
                    "generation": "3", "timestamp": "2026-12-01T10:00:00Z"
                }}),
            ),
            (
                StreamResponse::ArtifactUpdate(artifact),
                json!({"artifactUpdate": {
                    "taskId": "t1", "contextId": "c1",
                    "artifact": {"artifactId": "a1", "parts": []},
                    "generation": "4"
                }}),
            ),
            (
                StreamResponse::MessageUpdate(message),
                json!({"messageUpdate": {
                    "taskId": "t1", "contextId": "c1",
                    "message": {"messageId": "m2", "role": "ROLE_USER", "parts": [{"text": "more"}]},
                    "generation": "5", "timestamp": "2026-12-01T10:00:00Z"
                }}),
            ),
            (
                StreamResponse::Error(error),
                json!({"error": {
                    "taskId": "t1", "code": "UNAVAILABLE",
                    "message": "not accepting input", "referenceId": "m3"
                }}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&event).unwrap(), expected);
            assert_eq!(
                serde_json::from_value::<StreamResponse>(expected).unwrap(),
                event
            );
        }
    }

    #[test]
    fn test_1_1_event_metadata_setters() {
        let metadata = HashMap::from([("k".to_string(), Value::from("v"))]);
        let message = TaskMessageUpdateEvent::new("t1", "c1", Message::new(Role::User, vec![]))
            .with_metadata(metadata.clone());
        assert_eq!(message.metadata.as_ref(), Some(&metadata));
        let error = StreamError::new("UNAVAILABLE").with_metadata(metadata.clone());
        assert_eq!(error.metadata, Some(metadata));
    }

    #[test]
    fn test_stream_request_serde() {
        let subscribe = StreamRequest::new(StreamRequestPayload::Subscribe(
            SubscribeToTaskRequest::new("t1").with_last_seen_generation(2),
        ))
        .with_tenant("acme");
        let expected =
            json!({"tenant": "acme", "subscribe": {"id": "t1", "lastSeenGeneration": "2"}});
        assert_eq!(serde_json::to_value(&subscribe).unwrap(), expected);
        assert_eq!(
            serde_json::from_value::<StreamRequest>(expected).unwrap(),
            subscribe
        );

        let message = Message::new(Role::User, vec![Part::text("hi")]).with_message_id("m1");
        let send = StreamRequest::new(StreamRequestPayload::Request(SendMessageRequest::new(
            message,
        )));
        let expected = json!({"request": {
            "message": {"messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "hi"}]}
        }});
        assert_eq!(serde_json::to_value(&send).unwrap(), expected);
        assert_eq!(
            serde_json::from_value::<StreamRequest>(expected).unwrap(),
            send
        );

        let err = serde_json::from_value::<StreamRequest>(json!({"tenant": "acme"})).unwrap_err();
        assert!(
            err.to_string().contains("unknown StreamRequest payload"),
            "{err}"
        );
    }
}
