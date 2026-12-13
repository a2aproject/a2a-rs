// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Artifacts the client writes in `SendMessageRequest.artifact_updates`
//! (A2A 1.1, spec §3.2.1): which requests may carry them, and the task they
//! go to. The writer applies them as `Mutation::ClientArtifact`.

use a2a::{A2AError, A2AVersion, Message, SendMessageRequest, Task, TaskArtifactUpdateEvent};

use crate::compat;
use crate::writer::Mutation;

fn updates(req: &SendMessageRequest) -> &[TaskArtifactUpdateEvent] {
    req.artifact_updates.as_deref().unwrap_or_default()
}

fn invalid(index: usize, problem: impl std::fmt::Display) -> A2AError {
    A2AError::invalid_params(format!("artifactUpdates[{index}]: {problem}"))
}

/// The task a request continues: its message's or, with no message, the one
/// its artifact updates name. `None` creates a task.
pub(crate) fn task_id(req: &SendMessageRequest) -> Option<&str> {
    match &req.message {
        Some(message) => message.task_id.as_deref(),
        None => updates(req)
            .first()
            .map(|update| update.task_id.as_str())
            .filter(|task_id| !task_id.is_empty()),
    }
}

/// Refuses `artifact_updates` the agent does not take (UA-1), and a request
/// with no message unless its updates all name one existing task (UA-4).
/// `declared` is the card's `userArtifacts`: only `true` takes them.
pub(crate) fn check(
    req: &SendMessageRequest,
    version: A2AVersion,
    declared: Option<bool>,
) -> Result<(), A2AError> {
    let updates = updates(req);
    let takes_updates = compat::accepts_artifact_updates(version);
    // As the proto conversion words it, which a 1.0 caller always gets.
    if req.message.is_none() && (updates.is_empty() || !takes_updates) {
        return Err(A2AError::invalid_params("message: is required"));
    }
    if updates.is_empty() {
        return Ok(());
    }
    if !takes_updates {
        return Err(A2AError::unsupported_operation(
            "this server does not accept client-written artifacts",
        ));
    }
    if declared != Some(true) {
        return Err(A2AError::unsupported_operation(
            "the agent card does not declare userArtifacts",
        ));
    }
    for (index, update) in updates.iter().enumerate() {
        if update.artifact.artifact_id.is_empty() {
            return Err(invalid(index, "artifact.artifactId is required"));
        }
        if update.artifact.parts.is_empty() {
            return Err(invalid(index, "artifact.parts is required"));
        }
    }
    if req.message.is_none() {
        let task_id = &updates[0].task_id;
        if task_id.is_empty() {
            return Err(A2AError::invalid_params(
                "message is required to create a task: artifactUpdates alone must name an existing task",
            ));
        }
        if let Some(index) = updates.iter().position(|update| update.task_id != *task_id) {
            return Err(invalid(
                index,
                format!("taskId must be {task_id}, as for the others"),
            ));
        }
    }
    Ok(())
}

/// The request's updates, bound to `task`: ids left out are the task's
/// (UA-5), ids of another task are refused, and the client's generation is
/// dropped (UA-6). In a new task, only an artifact an earlier update of the
/// request creates can be appended to.
pub(crate) fn bind(
    req: &SendMessageRequest,
    task: &Task,
    new_task: bool,
) -> Result<Vec<TaskArtifactUpdateEvent>, A2AError> {
    let mut created: Vec<&str> = Vec::new();
    let mut bound = Vec::new();
    for (index, sent) in updates(req).iter().enumerate() {
        let id = sent.artifact.artifact_id.as_str();
        if new_task && sent.append == Some(true) && !created.contains(&id) {
            return Err(invalid(
                index,
                format!("artifact {id} does not exist: nothing to append to"),
            ));
        }
        created.push(id);
        let mut update = sent.clone();
        if update.task_id.is_empty() {
            update.task_id = task.id.clone();
        } else if update.task_id != task.id {
            return Err(invalid(index, format!("taskId must be {}", task.id)));
        }
        if update.context_id.is_empty() {
            update.context_id = task.context_id.clone();
        } else if update.context_id != task.context_id {
            return Err(invalid(
                index,
                format!("contextId must be {}", task.context_id),
            ));
        }
        update.generation = None;
        bound.push(update);
    }
    Ok(bound)
}

/// What a continuation saves on arrival: the message first, then the
/// updates in list order, one generation each. `shared[i]` is whether the
/// agent allowed update `i` to an artifact of its own (UA-3).
pub(crate) fn mutations(
    message: Option<Message>,
    updates: &[TaskArtifactUpdateEvent],
    shared: &[bool],
) -> Vec<Mutation> {
    let message = message.map(Mutation::ClientMessage);
    let updates = updates
        .iter()
        .zip(shared)
        .map(|(update, shared)| match shared {
            true => Mutation::SharedArtifact(update.clone()),
            false => Mutation::ClientArtifact(update.clone()),
        });
    message.into_iter().chain(updates).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use a2a::{A2AVersion::*, Artifact, Part, Role, TaskState, TaskStatus, error_code};

    fn update(task_id: &str, id: &str) -> TaskArtifactUpdateEvent {
        TaskArtifactUpdateEvent::new(task_id, "", Artifact::new(id, vec![Part::text("x")]))
    }

    fn with_message(updates: Vec<TaskArtifactUpdateEvent>) -> SendMessageRequest {
        let message = Message::new(Role::User, vec![Part::text("hi")]);
        SendMessageRequest::new(message).with_artifact_updates(updates)
    }

    fn code(result: Result<impl std::fmt::Debug, A2AError>) -> i32 {
        result.unwrap_err().code
    }

    // UA-1: only a card that sets `userArtifacts` takes them, and a 1.0
    // caller's are refused as before.
    #[test]
    fn artifacts_are_refused_unless_declared() {
        let request = with_message(vec![update("", "a")]);
        assert!(check(&request, V1_1, Some(true)).is_ok());
        for (version, declared) in [(V1_1, None), (V1_1, Some(false)), (V1_0, Some(true))] {
            let refused = check(&request, version, declared);
            assert_eq!(code(refused), error_code::UNSUPPORTED_OPERATION);
        }
        // No updates, nothing to refuse.
        let empty = with_message(Vec::new());
        assert!(check(&empty, V1_0, None).is_ok());
    }

    // UA-4: with no message, the updates must name one existing task.
    #[test]
    fn a_request_with_no_message_names_its_task() {
        let alone = SendMessageRequest::from_artifact_updates(vec![update("t", "a")]);
        assert!(check(&alone, V1_1, Some(true)).is_ok());
        assert_eq!(task_id(&alone), Some("t"));
        // A 1.0 caller's needs a message, as before.
        let error = check(&alone, V1_0, Some(true)).unwrap_err();
        assert_eq!(error.code, error_code::INVALID_PARAMS);
        assert_eq!(error.message, "message: is required");

        for refused in [
            SendMessageRequest::from_artifact_updates(Vec::new()),
            SendMessageRequest::from_artifact_updates(vec![update("", "a")]),
            SendMessageRequest::from_artifact_updates(vec![update("t", "a"), update("u", "b")]),
            with_message(vec![update("", "")]),
            with_message(vec![TaskArtifactUpdateEvent::new(
                "",
                "",
                Artifact::new("a", vec![]),
            )]),
        ] {
            assert_eq!(
                code(check(&refused, V1_1, Some(true))),
                error_code::INVALID_PARAMS
            );
        }
    }

    // UA-5, UA-6: ids left out are the task's, others refused; the client's
    // generation is dropped.
    #[test]
    fn updates_are_bound_to_the_task() {
        let task = Task::new("t", "c", TaskStatus::new(TaskState::Working));
        let mut sent = update("", "a");
        sent.generation = Some(9);
        let bound = bind(&with_message(vec![sent]), &task, true).unwrap();
        assert_eq!(
            (bound[0].task_id.as_str(), bound[0].context_id.as_str()),
            ("t", "c")
        );
        assert_eq!(bound[0].generation, None);

        let mut other_context = update("t", "a");
        other_context.context_id = "elsewhere".into();
        for refused in [vec![update("u", "a")], vec![other_context]] {
            assert_eq!(
                code(bind(&with_message(refused), &task, false)),
                error_code::INVALID_PARAMS
            );
        }

        // A new task has only the artifacts the request creates to append to.
        let append = update("", "a").with_append(true);
        let request = with_message(vec![append.clone()]);
        assert_eq!(
            code(bind(&request, &task, true)),
            error_code::INVALID_PARAMS
        );
        assert!(bind(&request, &task, false).is_ok());
        let request = with_message(vec![update("", "a"), append]);
        assert!(bind(&request, &task, true).is_ok());
    }

    #[test]
    fn a_continuation_saves_the_message_then_the_updates() {
        let message = Message::new(Role::User, vec![Part::text("hi")]);
        let updates = [update("t", "a"), update("t", "b")];
        let saved = mutations(Some(message), &updates, &[false, true]);
        let kinds: Vec<_> = saved
            .iter()
            .map(|mutation| match mutation {
                Mutation::ClientMessage(_) => "message".to_string(),
                Mutation::ClientArtifact(update) => update.artifact.artifact_id.clone(),
                Mutation::SharedArtifact(update) => {
                    format!("{}, shared", update.artifact.artifact_id)
                }
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(kinds, ["message", "a", "b, shared"]);
        assert_eq!(mutations(None, &[update("t", "a")], &[false]).len(), 1);
    }
}
