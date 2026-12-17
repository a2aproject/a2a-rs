// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! The A2A 1.1 examples, each run against a real server over JSON-RPC, REST
//! and gRPC. Each test asserts on what an example returns, on every binding.
//! The output blocks in the guides are not compared with what they print.
#![cfg(feature = "unstable-1-1")]

use std::future::Future;
use std::time::Duration;

use a2a::*;
use a2a_client::{A2AClient, Transport};
use a2a_server::AgentExecutor;
use examples_lib::scaffold::{BINDINGS, connect, serve};
use examples_lib::{admit, conditional_updates, live_messaging, long_poll, user_artifacts};
use futures::future::join_all;
use tokio::time::timeout;

type Client = A2AClient<Box<dyn Transport>>;

/// Serves a new agent on every binding, runs `flow` against each, and returns
/// what each returned, with its binding. The bindings run at once.
async fn on_every_binding<E, T, Fut>(
    capabilities: AgentCapabilities,
    executor: impl Fn() -> E,
    flow: impl Fn(Client) -> Fut,
) -> Vec<(&'static str, T)>
where
    E: AgentExecutor,
    Fut: Future<Output = Result<T, A2AError>>,
{
    let runs = BINDINGS.map(|binding| {
        let capabilities = capabilities.clone();
        let executor = executor();
        let flow = &flow;
        async move {
            let server = serve("example", capabilities, executor).await;
            let client = connect(&server.url, binding).await.unwrap();
            let outcome = flow(client)
                .await
                .unwrap_or_else(|error| panic!("{binding}: {error}"));
            (binding, outcome)
        }
    });
    timeout(Duration::from_secs(60), join_all(runs))
        .await
        .expect("the examples did not finish")
}

fn streaming() -> AgentCapabilities {
    AgentCapabilities::default().with_streaming(true)
}

fn text_of(task: &Task) -> Option<&str> {
    task.status.message.as_ref().and_then(Message::text)
}

#[tokio::test]
async fn conditional_updates_refuse_the_answer_that_read_a_stale_generation() {
    let runs = on_every_binding(
        streaming(),
        || conditional_updates::Approver,
        |client| async move { conditional_updates::run(&client).await },
    )
    .await;
    for (binding, out) in runs {
        // The summary that came with the question has the generation, and no
        // timeline, history or artifacts.
        assert_eq!(
            out.asked.status.state,
            TaskState::InputRequired,
            "{binding}"
        );
        assert_eq!(out.asked.generation, Some(3), "{binding}");
        assert!(out.asked.timeline.is_none() && out.asked.history.is_none());

        // The second answer named generation 3, and the task was at 5.
        let mismatch = &out.mismatch;
        assert_eq!((mismatch.expected, mismatch.current), (3, 5), "{binding}");
        assert_eq!(mismatch.task_id.as_deref(), Some(out.task.id.as_str()));

        // Only the first answer is in the task, at the generation it took.
        assert_eq!(out.task.status.state, TaskState::Completed, "{binding}");
        assert_eq!(text_of(&out.task), Some("Recorded: approved"), "{binding}");
        let timeline = conditional_updates::timeline(&out.task);
        assert_eq!(timeline.len(), 5, "{binding}: {timeline:?}");
        for (line, generation) in timeline.iter().zip(1..) {
            assert!(line.trim_start().starts_with(&generation.to_string()));
        }
        assert!(timeline[3].contains("approved"), "{binding}: {timeline:?}");
        assert!(!timeline.iter().any(|line| line.contains("rejected")));

        assert_eq!(out.summary.generation, Some(5), "{binding}");
        assert_eq!(out.summary.status.state, TaskState::Completed);
        assert!(out.summary.timeline.is_none() && out.summary.history.is_none());

        // A list has no timeline unless it asks for the full view.
        assert!(out.listed.timeline.is_none(), "{binding}");
        assert_eq!(
            out.listed_in_full.timeline.as_ref().map(Vec::len),
            Some(5),
            "{binding}"
        );
    }
}

#[tokio::test]
async fn long_poll_and_resume_follow_a_task_by_its_generations() {
    let runs = on_every_binding(
        streaming(),
        || long_poll::Worker {
            pace: Duration::from_millis(200),
        },
        |client| async move { long_poll::run(&client).await },
    )
    .await;
    for (binding, out) in runs {
        // The poll saw the task move on, and ended at its last generation.
        let generations: Vec<_> = out
            .polled
            .iter()
            .map(|(generation, _)| *generation)
            .collect();
        assert!(
            generations.windows(2).all(|pair| pair[0] < pair[1]),
            "{binding}: {generations:?}"
        );
        assert_eq!(
            out.polled.last(),
            Some(&(6, TaskState::Completed)),
            "{binding}"
        );

        // The stream carried each change once, in order, to the end.
        let followed: Vec<_> = out.followed.iter().map(long_poll::generation_of).collect();
        let followed: Vec<_> = followed.into_iter().map(Option::unwrap).collect();
        assert!(
            followed.windows(2).all(|pair| pair[0] < pair[1]),
            "{binding}: {followed:?}"
        );
        assert_eq!(followed.last(), Some(&6), "{binding}");

        // A summary has the state and the generation, and none of the rest.
        let summary = &out.summary;
        assert!(summary.generation > Some(2), "{binding}");
        assert!(
            summary.artifacts.is_none() && summary.timeline.is_none() && summary.history.is_none()
        );

        // The stream that resumed went on from the generation after the cut,
        // with the events it missed and no snapshot of the task.
        let resumed: Vec<_> = out.resumed.iter().map(long_poll::generation_of).collect();
        let first = out.cut_at + 1;
        let expected: Vec<_> = (first..=6).map(Some).collect();
        assert_eq!(resumed, expected, "{binding}");
        assert!(
            !out.resumed
                .iter()
                .any(|event| matches!(event, StreamResponse::Task(_)))
        );
    }
}

#[tokio::test]
async fn user_artifacts_are_written_with_a_message_and_alone() {
    let capabilities = streaming().with_user_artifacts(true);
    let runs = on_every_binding(
        capabilities,
        || user_artifacts::Reviewer,
        |client| async move { user_artifacts::run(&client).await },
    )
    .await;
    let text = |task: &Task, id: &str| {
        let artifact = task
            .artifacts
            .iter()
            .flatten()
            .find(|a| a.artifact_id == id);
        let artifact = artifact.unwrap_or_else(|| panic!("no artifact {id}"));
        (
            artifact.role.clone(),
            artifact.parts[0].as_text().unwrap().to_string(),
        )
    };
    for (binding, out) in runs {
        let (role, draft) = text(&out.reviewed, "draft");
        assert_eq!(
            (role, draft.as_str()),
            (Some(Role::User), "A short draft."),
            "{binding}"
        );
        let (role, review) = text(&out.reviewed, "review");
        assert_eq!(
            (role, review.as_str()),
            (Some(Role::Agent), "3 words."),
            "{binding}"
        );
        assert_eq!(
            out.reviewed.status.state,
            TaskState::InputRequired,
            "{binding}"
        );

        // The client may not write to the agent's artifact, and nothing of
        // the request was saved.
        assert_eq!(out.refused.code, error_code::INVALID_PARAMS, "{binding}");
        assert!(
            out.refused.message.contains("written by the agent"),
            "{binding}"
        );

        // Artifacts alone continued the task: the draft is the client's still,
        // and spans more generations, and the agent reviewed it again.
        assert_eq!(out.revised.status.state, TaskState::Completed, "{binding}");
        let (role, draft) = text(&out.revised, "draft");
        assert_eq!(
            (role, draft.as_str()),
            (Some(Role::User), "A short draft, revised."),
            "{binding}"
        );
        let (role, review) = text(&out.revised, "review");
        assert_eq!(
            (role, review.as_str()),
            (Some(Role::Agent), "4 words."),
            "{binding}"
        );
        let span = |task: &Task| {
            let artifact = task
                .artifacts
                .iter()
                .flatten()
                .find(|a| a.artifact_id == "draft");
            let artifact = artifact.unwrap();
            (
                artifact.start_generation.unwrap(),
                artifact.end_generation.unwrap(),
            )
        };
        assert_eq!(span(&out.reviewed).0, span(&out.revised).0, "{binding}");
        assert!(span(&out.revised).1 > span(&out.reviewed).1, "{binding}");
    }
}

#[tokio::test]
async fn admit_takes_input_while_the_agent_works_and_declines_the_rest() {
    let runs = on_every_binding(
        streaming(),
        || admit::Researcher {
            quiet: Duration::from_millis(500),
        },
        |client| async move { admit::run(&client).await },
    )
    .await;
    for (binding, out) in runs {
        assert_eq!(out.declined.code, error_code::INVALID_REQUEST, "{binding}");
        assert!(
            out.declined.message.contains("already in progress"),
            "{binding}"
        );

        // The agent read the message it took, and wrote both topics.
        assert_eq!(out.task.status.state, TaskState::Completed, "{binding}");
        let report = out
            .task
            .artifacts
            .iter()
            .flatten()
            .next()
            .expect("a report");
        assert_eq!(report.parts[0].as_text(), Some("rust, go"), "{binding}");

        // The message it took is in the task's record, and the other is not.
        let said: Vec<_> = out
            .task
            .timeline
            .iter()
            .flatten()
            .filter_map(|entry| match &entry.entry {
                TimelineEntryKind::Message(message) => message.text(),
                _ => None,
            })
            .collect();
        assert_eq!(said, ["rust", "also: go"], "{binding}");
    }
}

#[tokio::test]
async fn live_messaging_exchanges_requests_and_events_on_one_session() {
    let runs = on_every_binding(
        streaming(),
        || admit::Researcher {
            quiet: Duration::from_millis(500),
        },
        |client| async move { live_messaging::run(&client).await },
    )
    .await;
    for (binding, events) in runs {
        let lines: Vec<_> = events.iter().map(live_messaging::describe).collect();
        // The exchange opens with the task, and ends with it.
        assert!(
            matches!(events.first(), Some(StreamResponse::Task(_))),
            "{binding}: {lines:?}"
        );
        let last = events.last().unwrap();
        assert!(
            matches!(last, StreamResponse::StatusUpdate(u) if u.status.state == TaskState::Completed),
            "{binding}: {lines:?}"
        );
        // The message the agent took reached it, and was told to the session.
        let said = events.iter().any(|event| {
            matches!(event, StreamResponse::MessageUpdate(u) if u.message.text() == Some("also: go"))
        });
        assert!(said, "{binding}: {lines:?}");
        // The one it declined came back as an error, and the exchange went on.
        let declined: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                StreamResponse::Error(error) => Some(error),
                _ => None,
            })
            .collect();
        assert_eq!(declined.len(), 1, "{binding}: {lines:?}");
        assert_eq!(declined[0].code, "INVALID_ARGUMENT", "{binding}");
        assert!(declined[0].task_id.is_some(), "{binding}");
        let report = events.iter().find_map(|event| match event {
            StreamResponse::ArtifactUpdate(update) => update.artifact.parts[0].as_text(),
            _ => None,
        });
        assert_eq!(report, Some("rust, go"), "{binding}: {lines:?}");
    }
}
