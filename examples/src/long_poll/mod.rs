// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! Long-poll and resume (A2A 1.1): waiting for a task to change, and picking a
//! stream up where it was cut.

// --8<-- [start:imports]
use std::time::Duration;

use a2a::*;
use a2a_client::{A2AClient, CancellationToken, Transport};
use a2a_server::{AgentExecutor, ExecutorContext};
use futures::StreamExt;
use futures::stream::{self, BoxStream};

use crate::scaffold::{status, user_message};
// --8<-- [end:imports]

// --8<-- [start:agent]
/// Writes a report in three pieces, with `pace` before each step.
pub struct Worker {
    pub pace: Duration,
}

impl AgentExecutor for Worker {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let ids = ctx.task_info();
        let pieces = ["Hello, ", "from ", "the worker."];
        // Each event is one change of the task, so one generation.
        let mut events = vec![status(&ids, TaskState::Working, None)];
        for (n, piece) in pieces.iter().enumerate() {
            events.push(chunk(&ids, piece, n > 0, n == pieces.len() - 1));
        }
        events.push(status(&ids, TaskState::Completed, None));

        let pace = self.pace;
        Box::pin(stream::iter(events).then(move |event| async move {
            tokio::time::sleep(pace).await;
            Ok(event)
        }))
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let canceled = status(&ctx.task_info(), TaskState::Canceled, None);
        Box::pin(stream::once(async move { Ok(canceled) }))
    }
}

/// One piece of the artifact `report`. `append` adds it to the pieces before;
/// `last` ends the artifact.
fn chunk(
    (task_id, context_id): &(TaskId, String),
    text: &str,
    append: bool,
    last: bool,
) -> StreamResponse {
    let artifact = Artifact::new("report", vec![Part::text(text)]);
    let update = TaskArtifactUpdateEvent::new(task_id, context_id, artifact);
    StreamResponse::ArtifactUpdate(update.with_append(append).with_last_chunk(last))
}
// --8<-- [end:agent]

/// What the readers saw.
pub struct Outcome {
    /// The generation and state of each task `wait_for_change` returned.
    pub polled: Vec<(i64, TaskState)>,
    /// The events `subscribe_resuming` delivered, from the first task.
    pub followed: Vec<StreamResponse>,
    /// The task as a summary poll returned it, from the first task.
    pub summary: Task,
    /// The generation the first stream of the second task was cut at.
    pub cut_at: i64,
    /// What the stream that resumed from there delivered.
    pub resumed: Vec<StreamResponse>,
}

/// Starts a task and returns at once, with the task as it is.
async fn start(client: &A2AClient<impl Transport>) -> Result<Task, A2AError> {
    let configuration = SendMessageConfiguration::default().with_return_immediately(true);
    let begin = SendMessageRequest::new(user_message("report")).with_configuration(configuration);
    match client.send_message(&begin).await? {
        SendMessageResponse::Task(task) => Ok(task),
        _ => Err(A2AError::internal("the agent answered with a message")),
    }
}

/// Reads two tasks in the ways 1.1 adds: a long-poll, a resuming stream and a
/// summary poll of the first, and a resume by hand of the second.
pub async fn run(client: &A2AClient<impl Transport>) -> Result<Outcome, A2AError> {
    let task = start(client).await?;
    let (polled, followed, summary) = tokio::join!(
        poll(client, &task),
        follow(client, &task),
        poll_summary(client, &task)
    );

    let task = start(client).await?;
    let (cut_at, resumed) = resume_by_hand(client, &task.id).await?;

    Ok(Outcome {
        polled: polled?,
        followed: followed?,
        summary: summary?,
        cut_at,
        resumed,
    })
}

/// Waits for the task to change until it ends.
async fn poll(
    client: &A2AClient<impl Transport>,
    task: &Task,
) -> Result<Vec<(i64, TaskState)>, A2AError> {
    // --8<-- [start:long-poll]
    let cancel = CancellationToken::new();
    let mut seen = task.generation;
    let mut polled = Vec::new();
    // Each call returns once the task is past the generation given, or ended.
    while let Some(task) = client.wait_for_change(&task.id, seen, &cancel).await? {
        let generation = task.generation.unwrap_or_default();
        println!("poll    generation {generation}, {:?}", task.status.state);
        polled.push((generation, task.status.state.clone()));
        if task.status.state.is_terminal() {
            break;
        }
        seen = task.generation;
    }
    // --8<-- [end:long-poll]
    Ok(polled)
}

/// Follows the task to its end, over as many connections as that takes.
async fn follow(
    client: &A2AClient<impl Transport>,
    task: &Task,
) -> Result<Vec<StreamResponse>, A2AError> {
    // --8<-- [start:follow]
    let mut events = client.subscribe_resuming(&task.id, task.generation).await?;
    let mut followed = Vec::new();
    while let Some(event) = events.next().await {
        let event = event?;
        println!("follow  {}", describe(&event));
        followed.push(event);
    }
    // --8<-- [end:follow]
    Ok(followed)
}

/// A read by hand, which can ask for a summary.
async fn poll_summary(client: &A2AClient<impl Transport>, task: &Task) -> Result<Task, A2AError> {
    // --8<-- [start:poll-summary]
    // Held until the task is past the generation given, or ended. A summary
    // leaves out the artifacts, the history and the timeline.
    let poll = GetTaskRequest::new(&task.id)
        .with_current_generation(task.generation.unwrap_or_default())
        .with_view(TaskView::Summary);
    let changed = client.get_task(&poll).await?;
    // --8<-- [end:poll-summary]
    Ok(changed)
}

/// Reads a few events of the task's stream, drops it, and goes on from the
/// last generation seen. This is what `subscribe_resuming` does after a drop.
async fn resume_by_hand(
    client: &A2AClient<impl Transport>,
    task_id: &str,
) -> Result<(i64, Vec<StreamResponse>), A2AError> {
    // --8<-- [start:cut]
    // The stream opens with the task, then carries its changes. Read the task
    // and one change.
    let mut events = client
        .subscribe_to_task(&SubscribeToTaskRequest::new(task_id))
        .await?;
    let mut last_seen = 0;
    for _ in 0..2 {
        let event = events.next().await.ok_or_else(ended_early)??;
        last_seen = generation_of(&event).unwrap_or(last_seen);
    }
    // The connection is lost.
    drop(events);
    // --8<-- [end:cut]

    // --8<-- [start:resume]
    // Go on after the last generation seen. The server sends what was missed,
    // or opens with the task if it no longer has it all.
    let resume = SubscribeToTaskRequest::new(task_id).with_last_seen_generation(last_seen);
    let mut events = client.subscribe_to_task(&resume).await?;
    let mut resumed = Vec::new();
    while let Some(event) = events.next().await {
        let event = event?;
        println!("resume  {}", describe(&event));
        resumed.push(event);
    }
    // --8<-- [end:resume]
    Ok((last_seen, resumed))
}

fn ended_early() -> A2AError {
    A2AError::internal("the stream ended before it was cut")
}

// --8<-- [start:generation-of]
/// The generation an event carries, if it is of a kind that has one.
pub fn generation_of(event: &StreamResponse) -> Option<i64> {
    match event {
        StreamResponse::Task(task) => task.generation,
        StreamResponse::StatusUpdate(update) => update.generation,
        StreamResponse::ArtifactUpdate(update) => update.generation,
        StreamResponse::MessageUpdate(update) => update.generation,
        _ => None,
    }
}
// --8<-- [end:generation-of]

/// What an event is, and the generation it carries, in a line.
pub fn describe(event: &StreamResponse) -> String {
    let what = match event {
        StreamResponse::Task(task) => format!("task {:?}", task.status.state),
        StreamResponse::StatusUpdate(update) => format!("status {:?}", update.status.state),
        StreamResponse::ArtifactUpdate(update) => {
            format!("artifact {}", update.artifact.artifact_id)
        }
        _ => "another event".to_string(),
    };
    format!(
        "{what}, generation {}",
        generation_of(event).unwrap_or_default()
    )
}
