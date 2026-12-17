// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! An agent that decides on the input that arrives while it works
//! (`AgentExecutor::admit`).

// --8<-- [start:imports]
use std::time::Duration;

use a2a::*;
use a2a_client::{A2AClient, Transport};
use a2a_server::executor::default_admission;
use a2a_server::{Admission, AgentExecutor, Delivery, ExecutorContext, InputView};
use futures::stream::BoxStream;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::scaffold::{finished, status, user_message};
// --8<-- [end:imports]

// --8<-- [start:agent]
/// Researches the topics it is given. While it works it takes more, from a
/// message that starts with `also:`, and it writes its report once none has
/// come for `quiet`.
pub struct Researcher {
    pub quiet: Duration,
}

impl AgentExecutor for Researcher {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let ids = ctx.task_info();
        let mut topics: Vec<String> = ctx.message.iter().filter_map(topic).collect();
        let (mut inputs, cancel, quiet) = (ctx.inputs, ctx.cancel, self.quiet);

        let (events, stream) = mpsc::channel(4);
        tokio::spawn(async move {
            let _ = events
                .send(Ok(status(&ids, TaskState::Working, None)))
                .await;
            // The inputs the agent took live arrive here, in the order saved.
            loop {
                let input = tokio::select! {
                    _ = cancel.cancelled() => return,
                    input = tokio::time::timeout(quiet, inputs.recv()) => input,
                };
                match input {
                    Ok(Some(input)) => topics.extend(input.message.iter().filter_map(topic)),
                    _ => break,
                }
            }
            let report = Artifact::new("report", vec![Part::text(topics.join(", "))]);
            let report = TaskArtifactUpdateEvent::new(&ids.0, &ids.1, report);
            let _ = events
                .send(Ok(StreamResponse::ArtifactUpdate(report)))
                .await;
            let _ = events
                .send(Ok(status(&ids, TaskState::Completed, None)))
                .await;
        });
        Box::pin(ReceiverStream::new(stream))
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let canceled = status(&ctx.task_info(), TaskState::Canceled, None);
        Box::pin(futures::stream::once(async move { Ok(canceled) }))
    }

    /// Asked for each message the client sends to the task, and for each
    /// artifact update.
    fn admit(&self, input: &InputView<'_>) -> Admission {
        let wants_more = input
            .message()
            .and_then(Message::text)
            .is_some_and(|text| text.starts_with("also:"));
        if input.turn_running() && wants_more {
            // Put it in front of the turn that runs now, which reads it from
            // `ExecutorContext::inputs`.
            return Admission::Accept(Delivery::Live);
        }
        // Anything else is decided as it is by a server without `admit`: a
        // message to a turn that runs is declined as in progress.
        default_admission(input)
    }
}

/// The topic a message names: its text, without `also:`.
fn topic(message: &Message) -> Option<String> {
    let text = message.text()?;
    Some(
        text.strip_prefix("also:")
            .unwrap_or(text)
            .trim()
            .to_string(),
    )
}
// --8<-- [end:agent]

/// What the client sent, and what became of it.
pub struct Outcome {
    /// The refusal of a message the agent did not take.
    pub declined: A2AError,
    /// The task once it ended.
    pub task: Task,
}

/// Sends a topic, adds one while the agent works, and sends a message it
/// declines.
pub async fn run(client: &A2AClient<impl Transport>) -> Result<Outcome, A2AError> {
    // --8<-- [start:send]
    let configuration = SendMessageConfiguration::default().with_return_immediately(true);
    let send = |text: &str, task_id: Option<&str>| {
        let mut message = user_message(text);
        message.task_id = task_id.map(str::to_owned);
        SendMessageRequest::new(message).with_configuration(configuration.clone())
    };
    let SendMessageResponse::Task(task) = client.send_message(&send("rust", None)).await? else {
        return Err(A2AError::internal("the agent answered with a message"));
    };

    // The task works now, and the agent takes this message into its turn.
    client
        .send_message(&send("also: go", Some(&task.id)))
        .await?;
    // It does not take this one, and the task does not change.
    let declined = client.send_message(&send("hurry up", Some(&task.id))).await;
    let declined = declined.unwrap_err();
    println!("declined: {}", declined.message);
    // --8<-- [end:send]

    let task = finished(client, &task).await?;
    let report = task.artifacts.iter().flatten().next();
    let text = report.and_then(|artifact| artifact.parts.first()?.as_text());
    println!("report: {}", text.unwrap_or_default());
    Ok(Outcome { declined, task })
}
