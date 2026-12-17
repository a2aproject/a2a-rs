// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! User artifacts (A2A 1.1): artifacts the client writes to a task.

// --8<-- [start:imports]
use a2a::*;
use a2a_client::{A2AClient, Transport};
use a2a_server::{AgentExecutor, ExecutorContext};
use futures::stream::{self, BoxStream};

use crate::scaffold::{status, user_message};
// --8<-- [end:imports]

// --8<-- [start:agent]
/// Reviews the artifact `draft` the client writes, in an artifact of its own.
pub struct Reviewer;

impl AgentExecutor for Reviewer {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let ids = ctx.task_info();
        // The artifact updates of the request, bound to this task.
        let draft = ctx
            .artifact_updates
            .iter()
            .find(|update| update.artifact.artifact_id == "draft")
            .and_then(|update| update.artifact.parts.first())
            .and_then(Part::as_text)
            .unwrap_or("");
        let words = draft.split_whitespace().count();
        let review = Artifact::new("review", vec![Part::text(format!("{words} words."))]);
        let review = TaskArtifactUpdateEvent::new(&ids.0, &ids.1, review);

        // After the first review the task waits for a revision.
        let revising = matches!(
            &ctx.stored_task,
            Some(task) if task.status.state == TaskState::InputRequired
        );
        let end = if revising {
            status(&ids, TaskState::Completed, None)
        } else {
            status(&ids, TaskState::InputRequired, Some("Send a revision."))
        };
        let events = [
            status(&ids, TaskState::Working, None),
            StreamResponse::ArtifactUpdate(review),
            end,
        ];
        Box::pin(stream::iter(events.into_iter().map(Ok)))
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let canceled = status(&ctx.task_info(), TaskState::Canceled, None);
        Box::pin(stream::once(async move { Ok(canceled) }))
    }
}
// --8<-- [end:agent]

/// What the client wrote, and what the agent made of it.
pub struct Outcome {
    /// The task after the first request: the draft and the review.
    pub reviewed: Task,
    /// The refusal of an update to the agent's artifact.
    pub refused: A2AError,
    /// The task after the revision, which ended it.
    pub revised: Task,
}

/// Writes a draft, tries to write over the review of it, and revises the draft.
pub async fn run(client: &A2AClient<impl Transport>) -> Result<Outcome, A2AError> {
    // --8<-- [start:send]
    // A message and an artifact in one request. The ids of the update are the
    // task's, and a new task has none yet: the server fills them in.
    let draft = |text: &str| Artifact::new("draft", vec![Part::text(text)]);
    let first = TaskArtifactUpdateEvent::new("", "", draft("A short draft."));
    let request =
        SendMessageRequest::new(user_message("Please review.")).with_artifact_updates(vec![first]);
    let reviewed = task_of(client.send_message(&request).await?)?;
    describe(&reviewed);
    // --8<-- [end:send]

    // --8<-- [start:refused]
    // The review is the agent's. The client may not write to it, unless the
    // agent's `admit` allows it.
    let review = Artifact::new("review", vec![Part::text("Looks perfect.")]);
    let overwrite = TaskArtifactUpdateEvent::new(&reviewed.id, &reviewed.context_id, review);
    let request = SendMessageRequest::from_artifact_updates(vec![overwrite]);
    let refused = client.send_message(&request).await.unwrap_err();
    println!("refused: {}", refused.message);
    // --8<-- [end:refused]

    // --8<-- [start:alone]
    // Artifacts with no message continue the task, which names it in each.
    let text = "A short draft, revised.";
    let second = TaskArtifactUpdateEvent::new(&reviewed.id, &reviewed.context_id, draft(text));
    let request = SendMessageRequest::from_artifact_updates(vec![second]);
    let revised = task_of(client.send_message(&request).await?)?;
    describe(&revised);
    // --8<-- [end:alone]

    Ok(Outcome {
        reviewed,
        refused,
        revised,
    })
}

fn task_of(response: SendMessageResponse) -> Result<Task, A2AError> {
    match response {
        SendMessageResponse::Task(task) => Ok(task),
        _ => Err(A2AError::internal("the agent answered with a message")),
    }
}

// --8<-- [start:describe]
/// Prints each artifact of the task: who wrote it, and the generations it
/// spans.
pub fn describe(task: &Task) {
    println!(
        "{:?} at generation {}",
        task.status.state,
        task.generation.unwrap_or_default()
    );
    for artifact in task.artifacts.iter().flatten() {
        let text = artifact.parts.first().and_then(Part::as_text);
        println!(
            "  {:<6} by {:?}, generations {} to {}: {:?}",
            artifact.artifact_id,
            artifact.role.clone().unwrap_or(Role::Agent),
            artifact.start_generation.unwrap_or_default(),
            artifact.end_generation.unwrap_or_default(),
            text.unwrap_or_default(),
        );
    }
}
// --8<-- [end:describe]
