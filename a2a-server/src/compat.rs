// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! What a caller's protocol version changes in what the server sends.
//!
//! Every per-version question has one answer here, so the handler, the
//! stream adapter and the push sender agree. A 1.0 caller gets what a 1.0
//! server would send: the 1.1 fields are stripped, and the 1.1 events are not
//! sent. Python a2a-sdk 1.0.0 to 1.2.3 clients reject unknown JSON fields.

use a2a::*;

/// The order `ListTasks` returns tasks in, newest first.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskOrder {
    /// By the timestamp of the task's current status.
    StatusTimestampDesc,
    /// By the task's creation time.
    CreatedAtDesc,
}

/// Whether a stream ends when its task is interrupted (`INPUT_REQUIRED`,
/// `AUTH_REQUIRED`). A 1.1 stream stays open for the next turn.
pub fn closes_stream_when_interrupted(version: A2AVersion) -> bool {
    version < A2AVersion::V1_1
}

/// Whether the caller receives `TaskMessageUpdateEvent`s.
pub fn sends_message_updates(version: A2AVersion) -> bool {
    version >= A2AVersion::V1_1
}

/// Whether `GetTask` waits for a task to move past `currentGeneration`.
pub fn holds_get_task_on_generation(version: A2AVersion) -> bool {
    version >= A2AVersion::V1_1
}

/// Whether `SubscribeToTask` goes on after `lastSeenGeneration` instead of
/// opening with the task: 1.0 has no such field.
pub fn resumes_after_generation(version: A2AVersion) -> bool {
    version >= A2AVersion::V1_1
}

/// Whether a message's `ifGenerationMatch` is checked: 1.0 has no such field.
pub fn checks_if_generation_match(version: A2AVersion) -> bool {
    version >= A2AVersion::V1_1
}

/// Whether a `returnImmediately` request for a task that exists is answered
/// with the task as the request left it. A 1.0 caller's waits for the agent's
/// first event.
pub fn answers_at_once_for_a_task_that_exists(version: A2AVersion) -> bool {
    version >= A2AVersion::V1_1
}

/// Whether the agent may take a message that arrives while a turn of its task
/// runs (`AgentExecutor::admit`). A 1.0 caller's is refused as in progress.
pub fn admits_input_while_running(version: A2AVersion) -> bool {
    version >= A2AVersion::V1_1
}

/// Whether the caller may open a live exchange (`SendLiveMessage`). A 1.0
/// caller is refused, before anything happens: unlike the other 1.1 features,
/// which a 1.0 call gets in a reduced form, a live exchange has no 1.0 form.
pub fn serves_live_messages(version: A2AVersion) -> bool {
    version >= A2AVersion::V1_1
}

/// The order of a `ListTasks` page.
pub fn list_tasks_order(version: A2AVersion) -> TaskOrder {
    if version >= A2AVersion::V1_1 {
        TaskOrder::CreatedAtDesc
    } else {
        TaskOrder::StatusTimestampDesc
    }
}

/// The view a request asks for, as the caller's version reads it, or `None`
/// for none. A 1.0 caller has no views, so its request asks for none.
pub fn task_view(view: Option<TaskView>, version: A2AVersion) -> Option<TaskView> {
    view.filter(|view| version >= A2AVersion::V1_1 && *view != TaskView::Unspecified)
}

/// Keeps the fields of `task` that `view` selects (spec §3.2.9): a summary
/// has no artifacts, history or timeline. No view, or a full one, keeps all.
pub fn apply_view(task: &mut Task, view: Option<TaskView>) {
    if view == Some(TaskView::Summary) {
        task.artifacts = None;
        task.history = None;
        task.timeline = None;
    }
}

/// Keeps the fields of a listed task that `view` selects. With no view, a
/// listed task has artifacts only when `include_artifacts` is true, and no
/// timeline, as before 1.1. A view overrides `include_artifacts`.
pub fn apply_list_view(task: &mut Task, view: Option<TaskView>, include_artifacts: Option<bool>) {
    if view.is_some() {
        return apply_view(task, view);
    }
    if include_artifacts != Some(true) {
        task.artifacts = None;
    }
    task.timeline = None;
}

/// Whether the caller may send `artifactUpdates` (A2A 1.1), where the agent
/// takes them. A 1.0 caller's stay refused.
pub fn accepts_artifact_updates(version: A2AVersion) -> bool {
    version >= A2AVersion::V1_1
}

/// Whether the 1.1 fields are stripped from what the caller receives.
pub fn strips_1_1_fields(version: A2AVersion) -> bool {
    version < A2AVersion::V1_1
}

/// `task` as the caller's version shapes it.
pub fn task(mut task: Task, version: A2AVersion) -> Task {
    if strips_1_1_fields(version) {
        task.generation = None;
        task.timeline = None;
        task.created_at = None;
        task.updated_at = None;
        for artifact in task.artifacts.iter_mut().flatten() {
            strip_artifact(artifact);
        }
    }
    task
}

fn strip_artifact(artifact: &mut Artifact) {
    artifact.role = None;
    artifact.start_generation = None;
    artifact.end_generation = None;
    artifact.updated_at = None;
}

/// A stream event as the caller's version shapes it, or `None` when that
/// version has no such event.
pub fn event(event: StreamResponse, version: A2AVersion) -> Option<StreamResponse> {
    if !strips_1_1_fields(version) {
        return Some(event);
    }
    match event {
        StreamResponse::Task(t) => Some(StreamResponse::Task(task(t, version))),
        StreamResponse::Message(message) => Some(StreamResponse::Message(message)),
        StreamResponse::StatusUpdate(mut update) => {
            update.generation = None;
            update.timestamp = None;
            Some(StreamResponse::StatusUpdate(update))
        }
        StreamResponse::ArtifactUpdate(mut update) => {
            update.generation = None;
            strip_artifact(&mut update.artifact);
            Some(StreamResponse::ArtifactUpdate(update))
        }
        // `MessageUpdate`, `Error` and any later kind are not 1.0 events.
        _ => None,
    }
}

/// A webhook payload for a config's version, or `None` when there is none:
/// a webhook never carries a `StreamError`.
pub fn push_event(payload: StreamResponse, version: A2AVersion) -> Option<StreamResponse> {
    event(payload, version).filter(|payload| !matches!(payload, StreamResponse::Error(_)))
}

/// The version a webhook is shaped for: the config's, or 1.0 when it names
/// none or one this build does not know.
pub fn push_version(config: &TaskPushNotificationConfig) -> A2AVersion {
    config
        .protocol_version
        .as_deref()
        .and_then(A2AVersion::parse)
        .unwrap_or(A2AVersion::V1_0)
}

/// A `SendMessage` response as the caller's version shapes it.
pub fn send_message_response(
    response: SendMessageResponse,
    version: A2AVersion,
) -> SendMessageResponse {
    match response {
        SendMessageResponse::Task(t) => SendMessageResponse::Task(task(t, version)),
        other => other,
    }
}

/// A `ListTasks` page as the caller's version shapes it.
pub fn list_tasks_response(
    mut response: ListTasksResponse,
    version: A2AVersion,
) -> ListTasksResponse {
    response.tasks = response
        .tasks
        .into_iter()
        .map(|t| task(t, version))
        .collect();
    response
}

/// A push config as the caller's version shapes it.
pub fn push_config(
    mut config: TaskPushNotificationConfig,
    version: A2AVersion,
) -> TaskPushNotificationConfig {
    if strips_1_1_fields(version) {
        config.protocol_version = None;
    }
    config
}

/// A page of push configs as the caller's version shapes it.
pub fn push_configs_response(
    mut response: ListTaskPushNotificationConfigsResponse,
    version: A2AVersion,
) -> ListTaskPushNotificationConfigsResponse {
    response.configs = response
        .configs
        .into_iter()
        .map(|config| push_config(config, version))
        .collect();
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    const V1_0: A2AVersion = A2AVersion::V1_0;
    const V1_1: A2AVersion = A2AVersion::V1_1;

    fn at() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2001, 2, 3, 4, 5, 6).unwrap()
    }

    fn message() -> Message {
        let mut message = Message::new(Role::Agent, vec![Part::text("hi")]);
        message.message_id = "m1".into();
        message
    }

    fn artifact() -> Artifact {
        let mut artifact = Artifact::new("a1", vec![Part::text("draft")]);
        artifact.role = Some(Role::Agent);
        artifact.start_generation = Some(2);
        artifact.end_generation = Some(3);
        artifact.updated_at = Some(at());
        artifact
    }

    /// A task with every 1.1 field set.
    fn task_1_1() -> Task {
        let mut task = Task::new("t1", "c1", TaskStatus::new(TaskState::Working))
            .with_history(vec![message()]);
        task.artifacts = Some(vec![artifact()]);
        task.generation = Some(3);
        let mut entry = TimelineEntry::message(message()).with_generation(1);
        entry.timestamp = Some(at());
        task.timeline = Some(vec![entry]);
        task.created_at = Some(at());
        task.updated_at = Some(at());
        task
    }

    /// `task_1_1` as a 1.0 server would have it.
    fn task_1_0() -> Task {
        let mut task = Task::new("t1", "c1", TaskStatus::new(TaskState::Working))
            .with_history(vec![message()]);
        task.artifacts = Some(vec![Artifact::new("a1", vec![Part::text("draft")])]);
        task
    }

    fn status_update() -> TaskStatusUpdateEvent {
        let mut update =
            TaskStatusUpdateEvent::new("t1", "c1", TaskStatus::new(TaskState::Completed));
        update.generation = Some(4);
        update.timestamp = Some(at());
        update
    }

    fn artifact_update() -> TaskArtifactUpdateEvent {
        let mut update = TaskArtifactUpdateEvent::new("t1", "c1", artifact());
        update.generation = Some(3);
        update
    }

    fn push_config_1_1() -> TaskPushNotificationConfig {
        let mut config = TaskPushNotificationConfig::new("t1", "https://example.com/hook");
        config.protocol_version = Some("1.1".into());
        config
    }

    #[test]
    fn test_a_1_0_stream_closes_when_interrupted() {
        assert!(closes_stream_when_interrupted(V1_0));
        assert!(!closes_stream_when_interrupted(V1_1));
    }

    #[test]
    fn test_only_1_1_sends_message_updates() {
        assert!(!sends_message_updates(V1_0));
        assert!(sends_message_updates(V1_1));
    }

    #[test]
    fn test_only_1_1_sends_artifact_updates() {
        assert!(!accepts_artifact_updates(V1_0));
        assert!(accepts_artifact_updates(V1_1));
    }

    #[test]
    fn test_only_1_1_holds_get_task_on_a_generation() {
        assert!(!holds_get_task_on_generation(V1_0));
        assert!(holds_get_task_on_generation(V1_1));
    }

    #[test]
    fn test_only_1_1_resumes_after_a_generation() {
        assert!(!resumes_after_generation(V1_0));
        assert!(resumes_after_generation(V1_1));
    }

    #[test]
    fn test_only_1_1_checks_if_generation_match() {
        assert!(!checks_if_generation_match(V1_0));
        assert!(checks_if_generation_match(V1_1));
    }

    #[test]
    fn test_only_1_1_admits_input_while_a_turn_runs() {
        assert!(!admits_input_while_running(V1_0));
        assert!(admits_input_while_running(V1_1));
    }

    #[test]
    fn test_list_tasks_order_follows_the_version() {
        assert_eq!(list_tasks_order(V1_0), TaskOrder::StatusTimestampDesc);
        assert_eq!(list_tasks_order(V1_1), TaskOrder::CreatedAtDesc);
    }

    #[test]
    fn test_a_1_0_caller_asks_for_no_view() {
        for view in [TaskView::Full, TaskView::Summary, TaskView::Unspecified] {
            assert_eq!(task_view(Some(view), V1_0), None, "{view:?}");
        }
        assert_eq!(
            task_view(Some(TaskView::Summary), V1_1),
            Some(TaskView::Summary)
        );
        assert_eq!(task_view(Some(TaskView::Full), V1_1), Some(TaskView::Full));
        assert_eq!(task_view(Some(TaskView::Unspecified), V1_1), None);
        assert_eq!(task_view(None, V1_1), None);
    }

    #[test]
    fn test_a_summary_has_no_artifacts_history_or_timeline() {
        let mut summary = task_1_1();
        apply_view(&mut summary, Some(TaskView::Summary));
        let mut expected = task_1_1();
        (expected.artifacts, expected.history, expected.timeline) = (None, None, None);
        assert_eq!(summary, expected);

        for view in [None, Some(TaskView::Full)] {
            let mut full = task_1_1();
            apply_view(&mut full, view);
            assert_eq!(full, task_1_1(), "{view:?}");
        }
    }

    #[test]
    fn test_a_listed_task_without_a_view_has_no_timeline() {
        for (include_artifacts, artifacts) in
            [(None, false), (Some(false), false), (Some(true), true)]
        {
            let mut listed = task_1_1();
            apply_list_view(&mut listed, None, include_artifacts);
            assert_eq!(listed.timeline, None);
            assert_eq!(
                listed.artifacts.is_some(),
                artifacts,
                "{include_artifacts:?}"
            );
            assert_eq!(listed.history, task_1_1().history);
        }
    }

    #[test]
    fn test_a_list_view_overrides_include_artifacts() {
        for include_artifacts in [None, Some(false), Some(true)] {
            let mut full = task_1_1();
            apply_list_view(&mut full, Some(TaskView::Full), include_artifacts);
            assert_eq!(full, task_1_1(), "{include_artifacts:?}");

            let mut summary = task_1_1();
            apply_list_view(&mut summary, Some(TaskView::Summary), include_artifacts);
            let mut expected = task_1_1();
            apply_view(&mut expected, Some(TaskView::Summary));
            assert_eq!(summary, expected, "{include_artifacts:?}");
        }
    }

    #[test]
    fn test_only_1_0_strips_the_1_1_fields() {
        assert!(strips_1_1_fields(V1_0));
        assert!(!strips_1_1_fields(V1_1));
    }

    #[test]
    fn test_a_1_0_caller_gets_a_1_0_task() {
        assert_eq!(task(task_1_1(), V1_0), task_1_0());
        assert_eq!(task(task_1_1(), V1_1), task_1_1());
    }

    #[test]
    fn test_a_1_0_caller_gets_1_0_events() {
        let status = event(StreamResponse::StatusUpdate(status_update()), V1_0);
        let mut stripped = status_update();
        (stripped.generation, stripped.timestamp) = (None, None);
        assert_eq!(status, Some(StreamResponse::StatusUpdate(stripped)));

        let artifact = event(StreamResponse::ArtifactUpdate(artifact_update()), V1_0);
        let stripped = TaskArtifactUpdateEvent::new(
            "t1",
            "c1",
            Artifact::new("a1", vec![Part::text("draft")]),
        );
        assert_eq!(artifact, Some(StreamResponse::ArtifactUpdate(stripped)));

        let task = event(StreamResponse::Task(task_1_1()), V1_0);
        assert_eq!(task, Some(StreamResponse::Task(task_1_0())));

        let answer = StreamResponse::Message(message());
        assert_eq!(event(answer.clone(), V1_0), Some(answer));
    }

    #[test]
    fn test_a_1_1_caller_gets_events_as_they_are() {
        for item in [
            StreamResponse::Task(task_1_1()),
            StreamResponse::StatusUpdate(status_update()),
            StreamResponse::ArtifactUpdate(artifact_update()),
            StreamResponse::MessageUpdate(TaskMessageUpdateEvent::new("t1", "c1", message())),
            StreamResponse::Error(StreamError::new("UNAVAILABLE")),
        ] {
            assert_eq!(event(item.clone(), V1_1), Some(item));
        }
    }

    #[test]
    fn test_a_1_0_caller_gets_no_1_1_events() {
        let update =
            StreamResponse::MessageUpdate(TaskMessageUpdateEvent::new("t1", "c1", message()));
        assert_eq!(event(update, V1_0), None);
        let error = StreamResponse::Error(StreamError::new("UNAVAILABLE"));
        assert_eq!(event(error, V1_0), None);
    }

    #[test]
    fn test_a_webhook_never_carries_a_stream_error() {
        let error = StreamResponse::Error(StreamError::new("UNAVAILABLE"));
        assert_eq!(push_event(error, V1_1), None);
        let update =
            StreamResponse::MessageUpdate(TaskMessageUpdateEvent::new("t1", "c1", message()));
        assert_eq!(push_event(update.clone(), V1_1), Some(update.clone()));
        assert_eq!(push_event(update, V1_0), None);
        let task = push_event(StreamResponse::Task(task_1_1()), V1_0);
        assert_eq!(task, Some(StreamResponse::Task(task_1_0())));
    }

    #[test]
    fn test_a_webhook_is_shaped_for_its_config_version() {
        assert_eq!(push_version(&push_config_1_1()), V1_1);
        for version in [None, Some("1.0"), Some("2.0"), Some("")] {
            let mut config = push_config_1_1();
            config.protocol_version = version.map(Into::into);
            assert_eq!(push_version(&config), V1_0, "{version:?}");
        }
    }

    #[test]
    fn test_a_1_0_caller_gets_1_0_responses() {
        let response = send_message_response(SendMessageResponse::Task(task_1_1()), V1_0);
        assert_eq!(response, SendMessageResponse::Task(task_1_0()));
        let answer = SendMessageResponse::Message(message());
        assert_eq!(send_message_response(answer.clone(), V1_0), answer);

        let page = ListTasksResponse::new(vec![task_1_1(), task_1_1()], "", 2, 2);
        assert_eq!(
            list_tasks_response(page.clone(), V1_0),
            ListTasksResponse::new(vec![task_1_0(), task_1_0()], "", 2, 2)
        );
        assert_eq!(list_tasks_response(page.clone(), V1_1), page);
    }

    #[test]
    fn test_a_1_0_caller_gets_1_0_push_configs() {
        let stripped = push_config(push_config_1_1(), V1_0);
        assert_eq!(stripped.protocol_version, None);
        assert_eq!(push_config(push_config_1_1(), V1_1), push_config_1_1());

        let page = ListTaskPushNotificationConfigsResponse::new(vec![push_config_1_1()]);
        let shaped = push_configs_response(page.clone(), V1_0);
        assert_eq!(shaped.configs, vec![stripped]);
        assert_eq!(push_configs_response(page.clone(), V1_1), page);
    }
}
