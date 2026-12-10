// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! The 1.1 fields of the native types cross pbconv, protobuf and ProtoJSON.

use a2a::*;
use a2a_pb::protojson_conv::ProtoJsonPayload;
use a2a_pb::{pbconv, proto, protojson_conv};
use chrono::{DateTime, Utc};
use prost::Message as _;
use serde_json::json;

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text).unwrap().to_utc()
}

/// A native value written as ProtoJSON, or as protobuf, reads back
/// unchanged.
#[track_caller]
fn round_trips<T>(native: &T, expected: serde_json::Value)
where
    T: ProtoJsonPayload + PartialEq + std::fmt::Debug,
{
    let value = protojson_conv::to_value(native).unwrap();
    assert_eq!(value, expected);
    assert_eq!(&protojson_conv::from_value::<T>(value).unwrap(), native);

    let bytes = T::to_proto(native).encode_to_vec();
    let decoded = T::Proto::decode(bytes.as_slice()).unwrap();
    assert_eq!(&T::try_from_proto(&decoded).unwrap(), native);
}

#[test]
fn a_1_1_task_round_trips() {
    let user = Message::new(Role::User, vec![Part::text("hi")]).with_message_id("m1");
    let status = TaskStatus::new(TaskState::Working);
    let task = Task::new("t1", "c1", status.clone())
        .with_timeline(vec![
            TimelineEntry::message(user)
                .with_generation(1)
                .with_timestamp(at("2026-12-01T10:00:00Z")),
            TimelineEntry::status(status).with_generation(2),
        ])
        .with_artifacts(vec![
            Artifact::new("a1", vec![Part::text("draft")])
                .with_role(Role::Agent)
                .with_start_generation(1)
                .with_end_generation(2)
                .with_updated_at(at("2026-12-01T10:00:01.500Z")),
        ])
        .with_generation(2)
        .with_created_at(at("2026-12-01T10:00:00Z"))
        .with_updated_at(at("2026-12-01T10:00:01.500Z"));

    let expected = json!({
        "id": "t1",
        "contextId": "c1",
        "status": {"state": "TASK_STATE_WORKING"},
        "artifacts": [{
            "artifactId": "a1",
            "parts": [{"text": "draft"}],
            "role": "ROLE_AGENT",
            "startGeneration": "1",
            "endGeneration": "2",
            "updatedAt": "2026-12-01T10:00:01.500Z"
        }],
        "timeline": [
            {
                "message": {"messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "hi"}]},
                "generation": "1",
                "timestamp": "2026-12-01T10:00:00Z"
            },
            {"status": {"state": "TASK_STATE_WORKING"}, "generation": "2"}
        ],
        "generation": "2",
        "createdAt": "2026-12-01T10:00:00Z",
        "updatedAt": "2026-12-01T10:00:01.500Z"
    });
    round_trips(&task, expected.clone());

    // The native serde writes the same JSON.
    assert_eq!(serde_json::to_value(&task).unwrap(), expected);
    assert_eq!(serde_json::from_value::<Task>(expected).unwrap(), task);
}

#[test]
fn request_fields_round_trip() {
    round_trips(
        &GetTaskRequest::new("t1")
            .with_current_generation(4)
            .with_view(TaskView::Summary),
        json!({"id": "t1", "currentGeneration": "4", "view": "TASK_VIEW_SUMMARY"}),
    );
    round_trips(
        &ListTasksRequest::default().with_view(TaskView::Full),
        json!({"view": "TASK_VIEW_FULL"}),
    );
    round_trips(
        &SubscribeToTaskRequest::new("t1").with_last_seen_generation(7),
        json!({"id": "t1", "lastSeenGeneration": "7"}),
    );

    let message = Message::new(Role::User, vec![Part::text("hi")]).with_message_id("m1");
    let configuration = SendMessageConfiguration::default()
        .with_if_generation_match(5)
        .with_task_view(TaskView::Full);
    round_trips(
        &SendMessageRequest::new(message).with_configuration(configuration),
        json!({
            "message": {"messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "hi"}]},
            "configuration": {"ifGenerationMatch": "5", "taskView": "TASK_VIEW_FULL"}
        }),
    );

    round_trips(
        &TaskPushNotificationConfig::new("t1", "https://example.com/hook")
            .with_protocol_version("1.1"),
        json!({"taskId": "t1", "url": "https://example.com/hook", "protocolVersion": "1.1"}),
    );
}

/// Client-written artifact updates cross the wire, and the native serde
/// writes them as ProtoJSON does.
#[test]
fn artifact_updates_round_trip() {
    let message = Message::new(Role::User, vec![Part::text("hi")]).with_message_id("m1");
    let update =
        TaskArtifactUpdateEvent::new("t1", "c1", Artifact::new("a1", vec![Part::text("x")]));
    let request = SendMessageRequest::new(message).with_artifact_updates(vec![update]);
    let expected = json!({
        "message": {"messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "hi"}]},
        "artifactUpdates": [{
            "taskId": "t1",
            "contextId": "c1",
            "artifact": {"artifactId": "a1", "parts": [{"text": "x"}]}
        }]
    });
    round_trips(&request, expected.clone());
    assert_eq!(serde_json::to_value(&request).unwrap(), expected);
}

/// The request generations have presence: 0 is a value, not their absence.
#[test]
fn a_request_generation_of_zero_is_kept() {
    let request = GetTaskRequest::new("t1").with_current_generation(0);
    round_trips(&request, json!({"id": "t1", "currentGeneration": "0"}));

    let request = SubscribeToTaskRequest::new("t1").with_last_seen_generation(0);
    let proto = pbconv::to_proto_subscribe_to_task_request(&request);
    assert_eq!(proto.last_seen_generation, Some(0));
    assert_eq!(
        pbconv::from_proto_subscribe_to_task_request(&proto),
        request
    );
}

/// A task generation of 0 means the server does not implement generations
/// (spec §3.2.7), so it reads as none.
#[test]
fn a_task_generation_of_zero_reads_as_none() {
    let proto = proto::Task {
        id: "t1".into(),
        status: Some(proto::TaskStatus {
            state: proto::TaskState::Working as i32,
            ..Default::default()
        }),
        generation: 0,
        ..Default::default()
    };
    assert_eq!(pbconv::from_proto_task(&proto).unwrap().generation, None);
}

/// A view this crate does not know is no view, as `TASK_VIEW_UNSPECIFIED` is.
#[test]
fn an_unknown_view_reads_as_none() {
    let proto = proto::GetTaskRequest {
        id: "t1".into(),
        view: 99,
        ..Default::default()
    };
    assert_eq!(pbconv::from_proto_get_task_request(&proto).view, None);
    let request = protojson_conv::from_value::<GetTaskRequest>(json!({
        "id": "t1",
        "view": "TASK_VIEW_UNSPECIFIED"
    }))
    .unwrap();
    assert_eq!(request.view, None);
}

/// An int64 is read from a JSON number as well as from a string.
#[test]
fn an_int64_is_read_from_a_number() {
    let request = protojson_conv::from_value::<GetTaskRequest>(json!({
        "id": "t1",
        "currentGeneration": 4
    }))
    .unwrap();
    assert_eq!(request.current_generation, Some(4));
}

/// A timeline entry of a kind this crate does not know is skipped.
#[test]
fn an_unknown_timeline_entry_is_skipped() {
    let proto = proto::Task {
        id: "t1".into(),
        status: Some(proto::TaskStatus::default()),
        timeline: vec![
            proto::TimelineEntry {
                entry: None,
                generation: 1,
                timestamp: None,
            },
            proto::TimelineEntry {
                entry: Some(proto::timeline_entry::Entry::Status(proto::TaskStatus {
                    state: proto::TaskState::Working as i32,
                    ..Default::default()
                })),
                generation: 2,
                timestamp: None,
            },
        ],
        ..Default::default()
    };
    let timeline = pbconv::from_proto_task(&proto).unwrap().timeline.unwrap();
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline[0].generation, Some(2));
}

/// A timeline of unknown entries only is no timeline, like an empty one.
#[test]
fn a_timeline_of_unknown_entries_is_none() {
    let proto = proto::Task {
        id: "t1".into(),
        status: Some(proto::TaskStatus::default()),
        timeline: vec![proto::TimelineEntry {
            entry: None,
            generation: 1,
            timestamp: None,
        }],
        ..Default::default()
    };
    assert_eq!(pbconv::from_proto_task(&proto).unwrap().timeline, None);
}

/// The native serde reads zero generations, an unspecified artifact role and
/// a timeline of unknown entries as ProtoJSON does.
#[test]
fn native_serde_reads_zero_and_unspecified_as_protojson_does() {
    let json = json!({
        "id": "t1",
        "contextId": "c1",
        "status": {"state": "TASK_STATE_WORKING"},
        "generation": "0",
        "artifacts": [{
            "artifactId": "a1",
            "parts": [{"text": "x"}],
            "role": "ROLE_UNSPECIFIED",
            "startGeneration": "0",
            "endGeneration": "0"
        }],
        "timeline": [{"futureKind": {}, "generation": "0"}]
    });
    let native: Task = serde_json::from_value(json.clone()).unwrap();
    let protojson: Task = protojson_conv::from_value(json).unwrap();
    assert_eq!(native, protojson);
    assert_eq!(native.generation, None);
}

#[test]
fn user_artifacts_capability_round_trips() {
    let capabilities = AgentCapabilities::default().with_user_artifacts(true);
    let proto = pbconv::to_proto_agent_capabilities(&capabilities);
    assert_eq!(proto.user_artifacts, Some(true));
    assert_eq!(pbconv::from_proto_agent_capabilities(&proto), capabilities);
}

#[test]
fn stream_events_round_trip() {
    let message = Message::new(Role::User, vec![Part::text("more")]).with_message_id("m2");
    round_trips(
        &StreamResponse::MessageUpdate(
            TaskMessageUpdateEvent::new("t1", "c1", message)
                .with_generation(5)
                .with_timestamp(at("2026-12-01T10:00:00Z")),
        ),
        json!({"messageUpdate": {
            "taskId": "t1",
            "contextId": "c1",
            "message": {"messageId": "m2", "role": "ROLE_USER", "parts": [{"text": "more"}]},
            "generation": "5",
            "timestamp": "2026-12-01T10:00:00Z"
        }}),
    );
    round_trips(
        &StreamResponse::Error(
            StreamError::new("INVALID_ARGUMENT")
                .with_task_id("t1")
                .with_message("subscribe after the first request")
                .with_reference_id("m3"),
        ),
        json!({"error": {
            "taskId": "t1",
            "code": "INVALID_ARGUMENT",
            "message": "subscribe after the first request",
            "referenceId": "m3"
        }}),
    );
    round_trips(
        &StreamResponse::StatusUpdate(
            TaskStatusUpdateEvent::new("t1", "c1", TaskStatus::new(TaskState::Working))
                .with_generation(3)
                .with_timestamp(at("2026-12-01T10:00:01.250Z")),
        ),
        json!({"statusUpdate": {
            "taskId": "t1",
            "contextId": "c1",
            "status": {"state": "TASK_STATE_WORKING"},
            "generation": "3",
            "timestamp": "2026-12-01T10:00:01.250Z"
        }}),
    );
    round_trips(
        &StreamResponse::ArtifactUpdate(
            TaskArtifactUpdateEvent::new("t1", "c1", Artifact::new("a1", vec![Part::text("x")]))
                .with_generation(4),
        ),
        json!({"artifactUpdate": {
            "taskId": "t1",
            "contextId": "c1",
            "artifact": {"artifactId": "a1", "parts": [{"text": "x"}]},
            "generation": "4"
        }}),
    );
}

#[test]
fn stream_requests_round_trip() {
    round_trips(
        &StreamRequest::new(StreamRequestPayload::Subscribe(
            SubscribeToTaskRequest::new("t1").with_last_seen_generation(2),
        ))
        .with_tenant("acme"),
        json!({"tenant": "acme", "subscribe": {"id": "t1", "lastSeenGeneration": "2"}}),
    );
    let message = Message::new(Role::User, vec![Part::text("hi")]).with_message_id("m1");
    round_trips(
        &StreamRequest::new(StreamRequestPayload::Request(SendMessageRequest::new(
            message,
        ))),
        json!({"request": {
            "message": {"messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "hi"}]}
        }}),
    );

    // A payload this crate does not know is no request.
    let unknown = proto::StreamRequest {
        tenant: "acme".into(),
        payload: None,
    };
    assert_eq!(pbconv::from_proto_stream_request(&unknown).unwrap(), None);
}

/// The native serde writes the events and requests as ProtoJSON does.
#[test]
fn native_serde_matches_protojson() {
    let message = Message::new(Role::User, vec![Part::text("hi")]).with_message_id("m1");
    let events = [
        StreamResponse::MessageUpdate(
            TaskMessageUpdateEvent::new("t1", "c1", message.clone()).with_generation(1),
        ),
        StreamResponse::Error(StreamError::new("UNAVAILABLE").with_reference_id("m1")),
    ];
    for event in events {
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            protojson_conv::to_value(&event).unwrap()
        );
    }
    let request = StreamRequest::new(StreamRequestPayload::Request(SendMessageRequest::new(
        message,
    )));
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        protojson_conv::to_value(&request).unwrap()
    );
}

/// It also reads an event generation of 0 as none, as ProtoJSON does.
#[test]
fn native_serde_reads_a_zero_event_generation_as_protojson_does() {
    let message = json!({"messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "hi"}]});
    let artifact = json!({"artifactId": "a1", "parts": [{"text": "x"}]});
    let status = json!({"state": "TASK_STATE_WORKING"});
    for event in [
        json!({"statusUpdate": {"taskId": "t1", "contextId": "c1", "status": status, "generation": "0"}}),
        json!({"artifactUpdate": {"taskId": "t1", "contextId": "c1", "artifact": artifact, "generation": "0"}}),
        json!({"messageUpdate": {"taskId": "t1", "contextId": "c1", "message": message, "generation": "0"}}),
    ] {
        let native: StreamResponse = serde_json::from_value(event.clone()).unwrap();
        let protojson: StreamResponse = protojson_conv::from_value(event).unwrap();
        assert_eq!(native, protojson);
    }
}
