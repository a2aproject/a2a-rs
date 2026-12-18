// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! Building, reading and matching the protocol types, which are
//! non-exhaustive in 1.1.

// --8<-- [start:imports]
use a2a::event::StreamResponse;
use a2a::*;
// --8<-- [end:imports]

// --8<-- [start:build]
/// A struct literal no longer compiles: build the value with its constructor
/// and set the optional fields with the `with_*` methods.
pub fn request(text: &str) -> SendMessageRequest {
    let message = Message::new(Role::User, vec![Part::text(text)]).with_context_id("session-7");
    let configuration = SendMessageConfiguration::default().with_history_length(5);
    SendMessageRequest::new(message).with_configuration(configuration)
}
// --8<-- [end:build]

// --8<-- [start:read]
/// The fields are still public, and reading them works as before. A pattern
/// that names fields needs `..`, so a field added later does not break it.
pub fn summary(task: &Task) -> String {
    let Task { id, status, .. } = task;
    format!("{id}: {:?}", status.state)
}
// --8<-- [end:read]

// --8<-- [start:match]
/// A match on an enum from `a2a` needs an arm for the variants a later release
/// adds, even when it names every variant there is today.
pub fn describe(event: &StreamResponse) -> &'static str {
    match event {
        StreamResponse::Task(_) => "task",
        StreamResponse::Message(_) => "message",
        StreamResponse::StatusUpdate(_) => "status",
        StreamResponse::ArtifactUpdate(_) => "artifact",
        StreamResponse::MessageUpdate(_) => "message update",
        StreamResponse::Error(_) => "error",
        _ => "something newer",
    }
}
// --8<-- [end:match]

// --8<-- [start:mutate]
/// A value you hold is still changed in place through its public fields.
pub fn mark_working(task: &mut Task) {
    task.status = TaskStatus::new(TaskState::Working).with_timestamp(chrono::Utc::now());
}
// --8<-- [end:mutate]

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_is_what_the_1_0_literal_was() {
        let request = request("hi");
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["message"]["role"], "ROLE_USER");
        assert_eq!(json["message"]["contextId"], "session-7");
        assert_eq!(json["configuration"]["historyLength"], 5);
        assert!(json.get("tenant").is_none());
    }

    #[test]
    fn a_task_reads_and_changes_through_its_fields() {
        let mut task = Task::new("t1", "c1", TaskStatus::new(TaskState::Submitted));
        mark_working(&mut task);
        assert_eq!(summary(&task), "t1: Working");
    }

    #[test]
    fn events_are_described() {
        let event = StreamResponse::Message(Message::new(Role::Agent, vec![]));
        assert_eq!(describe(&event), "message");
        let rejected = StreamResponse::Error(StreamError::new("INVALID_ARGUMENT"));
        assert_eq!(describe(&rejected), "error");
    }
}
