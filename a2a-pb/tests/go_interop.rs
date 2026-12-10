// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! A 1.1 Task written by the Go SDK, in protobuf and ProtoJSON. See
//! `go_1_1/README.md` for how the fixtures were made.

// The task also carries the 1.0 fields that 1.1 deprecates.
#![allow(deprecated)]

use a2a_pb::protojson::{
    Artifact, Message, Part, Role, Task, TaskState, TaskStatus, TimelineEntry, part, timeline_entry,
};
use pbjson_types::{Struct, Timestamp, Value, value};
use prost::Message as _;

const GO_PROTOBUF: &[u8] = include_bytes!("go_1_1/task.binpb");
const GO_JSON: &str = include_str!("go_1_1/task.json");

fn at(text: &str) -> Timestamp {
    let time = chrono::DateTime::parse_from_rfc3339(text).unwrap();
    Timestamp {
        seconds: time.timestamp(),
        nanos: time.timestamp_subsec_nanos() as i32,
    }
}

fn text(text: &str) -> Part {
    Part {
        content: Some(part::Content::Text(text.into())),
        ..Default::default()
    }
}

fn message(id: &str, role: Role, body: &str) -> Message {
    Message {
        message_id: id.into(),
        context_id: "ctx-1".into(),
        task_id: "task-1".into(),
        role: role as i32,
        parts: vec![text(body)],
        ..Default::default()
    }
}

/// The task `go_1_1/README.md` builds.
fn go_task() -> Task {
    let user = message("m1", Role::User, "hello");
    let agent = message("m2", Role::Agent, "working on it");
    Task {
        id: "task-1".into(),
        context_id: "ctx-1".into(),
        status: Some(TaskStatus {
            state: TaskState::Working as i32,
            message: Some(agent.clone()),
            timestamp: Some(at("2026-12-01T10:00:02Z")),
        }),
        artifacts: vec![Artifact {
            artifact_id: "a1".into(),
            name: "report".into(),
            description: "the report".into(),
            parts: vec![Part {
                media_type: "text/plain".into(),
                filename: "report.txt".into(),
                ..text("draft")
            }],
            extensions: vec!["https://example.com/ext".into()],
            start_generation: 2,
            end_generation: 4,
            role: Role::Agent as i32,
            updated_at: Some(at("2026-12-01T10:00:03.250Z")),
            ..Default::default()
        }],
        history: vec![user.clone(), agent.clone()],
        timeline: vec![
            TimelineEntry {
                entry: Some(timeline_entry::Entry::Message(user)),
                generation: 1,
                timestamp: Some(at("2026-12-01T10:00:00Z")),
            },
            TimelineEntry {
                entry: Some(timeline_entry::Entry::Status(TaskStatus {
                    state: TaskState::Working as i32,
                    message: Some(agent),
                    timestamp: None,
                })),
                generation: 3,
                timestamp: Some(at("2026-12-01T10:00:02Z")),
            },
        ],
        metadata: Some(Struct {
            fields: [(
                "origin".to_string(),
                Value {
                    kind: Some(value::Kind::StringValue("go".into())),
                },
            )]
            .into(),
        }),
        generation: 5,
        updated_at: Some(at("2026-12-01T10:00:03.250Z")),
        created_at: Some(at("2026-12-01T10:00:00Z")),
    }
}

#[test]
fn a_go_task_decodes_from_protobuf() {
    assert_eq!(Task::decode(GO_PROTOBUF).unwrap(), go_task());

    // The gRPC types drop what they do not know, so a round trip through
    // them shows they have every field too.
    let grpc = a2a_pb::Task::decode(GO_PROTOBUF).unwrap();
    assert_eq!(
        Task::decode(grpc.encode_to_vec().as_slice()).unwrap(),
        go_task()
    );
}

#[test]
fn a_go_task_parses_from_json() {
    assert_eq!(serde_json::from_str::<Task>(GO_JSON).unwrap(), go_task());
}

/// Go reads this crate's JSON as it reads its own: they are the same.
#[test]
fn this_crate_writes_the_json_go_writes() {
    let go: serde_json::Value = serde_json::from_str(GO_JSON).unwrap();
    assert_eq!(serde_json::to_value(go_task()).unwrap(), go);
}

/// The native `a2a::Task` holds every field of the Go task, on both
/// encodings.
#[test]
fn a_go_task_survives_the_native_types() {
    let grpc = a2a_pb::Task::decode(GO_PROTOBUF).unwrap();
    let native = a2a_pb::pbconv::from_proto_task(&grpc).unwrap();
    assert_eq!(a2a_pb::pbconv::to_proto_task(&native), grpc);

    let go: serde_json::Value = serde_json::from_str(GO_JSON).unwrap();
    assert_eq!(a2a_pb::protojson_conv::to_value(&native).unwrap(), go);
    assert_eq!(serde_json::to_value(&native).unwrap(), go);
    assert_eq!(serde_json::from_value::<a2a::Task>(go).unwrap(), native);
}

/// Writes this crate's encodings for the Go check in `go_1_1/README.md`.
#[test]
fn writes_the_task_for_the_go_check() {
    let Some(dir) = std::env::var_os("A2A_GO_INTEROP_OUT") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    std::fs::write(dir.join("rust-task.binpb"), go_task().encode_to_vec()).unwrap();
    std::fs::write(
        dir.join("rust-task.json"),
        serde_json::to_vec_pretty(&go_task()).unwrap(),
    )
    .unwrap();
}
