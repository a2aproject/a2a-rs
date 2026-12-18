// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! Conditional updates (A2A 1.1): a message that is sent only if the task is
//! still at the generation the client read.

// --8<-- [start:imports]
use a2a::*;
use a2a_client::{A2AClient, Transport};
use a2a_server::{AgentExecutor, ExecutorContext};
use futures::stream::{self, BoxStream};

use crate::scaffold::{status, user_message};
// --8<-- [end:imports]

// --8<-- [start:agent]
/// Asks for approval of what it is told, then records the answer.
pub struct Approver;

impl AgentExecutor for Approver {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let ids = ctx.task_info();
        let text = ctx.message.as_ref().and_then(Message::text).unwrap_or("");
        // A task that waits for input is being answered.
        let answering = matches!(
            &ctx.stored_task,
            Some(task) if task.status.state == TaskState::InputRequired
        );
        let events = if answering {
            vec![status(
                &ids,
                TaskState::Completed,
                Some(&format!("Recorded: {text}")),
            )]
        } else {
            vec![
                status(&ids, TaskState::Working, None),
                status(
                    &ids,
                    TaskState::InputRequired,
                    Some(&format!("Approve {text}?")),
                ),
            ]
        };
        Box::pin(stream::iter(events.into_iter().map(Ok)))
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let canceled = status(&ctx.task_info(), TaskState::Canceled, None);
        Box::pin(stream::once(async move { Ok(canceled) }))
    }
}
// --8<-- [end:agent]

/// What the two reviewers saw.
pub struct Outcome {
    /// The task as the question left it, in a summary.
    pub asked: Task,
    /// The refusal of the second answer.
    pub mismatch: TaskGenerationMismatch,
    /// The whole task, read after both answered.
    pub task: Task,
    /// The same task, in a summary.
    pub summary: Task,
    /// The task as a list returns it with no view.
    pub listed: Task,
    /// The task as a list returns it with the full view.
    pub listed_in_full: Task,
}

/// Two reviewers answer the same question. Only the first answer goes in.
pub async fn run(client: &A2AClient<impl Transport>) -> Result<Outcome, A2AError> {
    // --8<-- [start:ask]
    // Ask for approval. A summary is enough: it has the generation.
    let configuration = SendMessageConfiguration::default().with_task_view(TaskView::Summary);
    let ask =
        SendMessageRequest::new(user_message("deploying v2")).with_configuration(configuration);
    let SendMessageResponse::Task(asked) = client.send_message(&ask).await? else {
        return Err(A2AError::internal("the agent answered with a message"));
    };
    let generation = asked.generation.unwrap_or_default();
    println!("{:?} at generation {generation}", asked.status.state);
    // --8<-- [end:ask]

    // --8<-- [start:answer]
    // Both reviewers read the task at this generation. Each answer says so.
    let answer = |text: &str| {
        let message = user_message(text).with_task_id(&asked.id);
        let guard = SendMessageConfiguration::default().with_if_generation_match(generation);
        SendMessageRequest::new(message).with_configuration(guard)
    };
    client.send_message(&answer("approved")).await?;
    // The first answer moved the task on, so the second no longer applies.
    let refused = client.send_message(&answer("rejected")).await.unwrap_err();
    let Some(mismatch) = refused.generation_mismatch() else {
        return Err(refused);
    };
    println!(
        "refused: sent for generation {}, the task is at {}",
        mismatch.expected, mismatch.current
    );
    // --8<-- [end:answer]

    // --8<-- [start:read]
    // The second reviewer reads the task again to see what happened.
    let task = client.get_task(&GetTaskRequest::new(&asked.id)).await?;
    for line in timeline(&task) {
        println!("{line}");
    }
    // --8<-- [end:read]

    // --8<-- [start:summary]
    // A summary has the state and the generation, and none of the rest.
    let summary = GetTaskRequest::new(&asked.id).with_view(TaskView::Summary);
    let summary = client.get_task(&summary).await?;
    // --8<-- [end:summary]

    // --8<-- [start:list]
    // A list takes a view too. Without one, the tasks have no timeline.
    let context = ListTasksRequest::default().with_context_id(&asked.context_id);
    let plain = client.list_tasks(&context).await?;
    let full = client
        .list_tasks(&context.with_view(TaskView::Full))
        .await?;
    // --8<-- [end:list]

    Ok(Outcome {
        asked,
        mismatch,
        task,
        summary,
        listed: first_task(plain)?,
        listed_in_full: first_task(full)?,
    })
}

fn first_task(listed: ListTasksResponse) -> Result<Task, A2AError> {
    let task = listed.tasks.into_iter().next();
    task.ok_or_else(|| A2AError::internal("the task is not listed"))
}

// --8<-- [start:timeline]
/// One line for each entry of the task's timeline: its generation, and what it
/// records.
pub fn timeline(task: &Task) -> Vec<String> {
    let entries = task.timeline.iter().flatten();
    entries
        .map(|entry| {
            let generation = entry.generation.unwrap_or_default();
            match &entry.entry {
                TimelineEntryKind::Message(message) => {
                    format!("{generation:>3}  message  {:?}", message.text())
                }
                TimelineEntryKind::Status(status) => {
                    let text = status.message.as_ref().and_then(Message::text);
                    format!("{generation:>3}  status   {:?} {text:?}", status.state)
                }
                // A kind this version does not know.
                _ => format!("{generation:>3}  ?"),
            }
        })
        .collect()
}
// --8<-- [end:timeline]
