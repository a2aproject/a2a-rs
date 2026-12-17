// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! The called side of a traversal: the agent carries out the instruction its
//! task was sent, and answers what the instruction asks of the task.

use std::future::Future;
use std::time::Duration;

use a2a::*;
use a2a_server::executor::default_admission;
use a2a_server::{
    Admission, AgentExecutor, CancellationToken, Delivery, ExecutorContext, InputReceiver,
    InputView,
};
use futures::FutureExt;
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use tokio::time::sleep;
use tracing::info;

use crate::caller;
use crate::instruction::{
    TASK_FINISHED, TaskAsks, extract_instruction, instruction_of, opening_message,
};
use crate::itk_proto::{Instruction, instruction::Step};

/// How long a task that holds stays in WORKING when nobody cancels it, as
/// heartbeats of `HEARTBEAT` each, before it completes on its own.
const HEARTBEAT: Duration = Duration::from_secs(2);
const HEARTBEATS: u32 = 5;

/// What the task says when it asks for input.
const INPUT_PLEASE: &str = "the instruction waits for input";

/// What a task answers the n-th message it is sent while it works.
const LIVE_ECHO: &str = "live-echo";

/// What an agent that took a client-written artifact says of it.
const ARTIFACT_RECEIVED: &str = "artifact-received";

pub struct ItkExecutor;

impl ItkExecutor {
    /// What the instruction makes this agent say, in order. `served` is the
    /// A2A version of the request that carried it.
    pub async fn handle_instruction(
        inst: &Instruction,
        served: &str,
    ) -> Result<Vec<String>, String> {
        Self::handle_instruction_inner(inst, served).await
    }

    fn handle_instruction_inner<'a>(
        inst: &'a Instruction,
        served: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<Vec<String>, String>> {
        async move {
            match &inst.step {
                Some(Step::ReturnResponse(r)) => {
                    if r.report_protocol_version {
                        Ok(vec![format!("{} served:{served}", r.response)])
                    } else {
                        Ok(vec![r.response.clone()])
                    }
                }

                Some(Step::CallAgent(call)) => caller::call_agent(call).await,

                Some(Step::Steps(series)) => {
                    let mut all = Vec::new();
                    for sub in &series.instructions {
                        let mut results = Self::handle_instruction_inner(sub, served).await?;
                        all.append(&mut results);
                    }
                    Ok(all)
                }

                None => Err("empty instruction step".to_string()),
            }
        }
        .boxed()
    }
}

fn update(ids: &(TaskId, String), state: TaskState, text: Option<String>) -> StreamResponse {
    let mut status = TaskStatus::new(state);
    status.message = text.map(|text| Message::new(Role::Agent, vec![Part::text(text)]));
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
        ids.0.clone(),
        ids.1.clone(),
        status,
    ))
}

/// The text of the first part of each artifact the request carried, said as
/// the agent's own lines.
fn artifacts_received(updates: &[TaskArtifactUpdateEvent]) -> Vec<String> {
    updates
        .iter()
        .map(|update| {
            let text = update.artifact.parts.first().and_then(Part::as_text);
            format!("{ARTIFACT_RECEIVED}:{}", text.unwrap_or_default())
        })
        .collect()
}

/// What woke a turn that waits on something while it listens for input.
enum Woke<T> {
    /// What it waited for is done.
    Done(T),
    /// A message came: the answer to say for it.
    Answer(String),
    /// The task was canceled.
    Canceled,
}

/// The input that reaches a turn while it works: the n-th message is
/// answered `live-echo:<n>`, whether it comes while the instruction is carried
/// out or after.
struct Listening {
    inputs: InputReceiver,
    open: bool,
    answered: u32,
}

impl Listening {
    fn new(inputs: InputReceiver) -> Self {
        Listening {
            inputs,
            open: true,
            answered: 0,
        }
    }

    /// Waits for `until`, or for a message to answer, or for the cancel. Call
    /// again after an answer to go on waiting.
    async fn wait<F: Future + Unpin>(
        &mut self,
        until: &mut F,
        cancel: &CancellationToken,
    ) -> Woke<F::Output> {
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Woke::Canceled,
                done = &mut *until => return Woke::Done(done),
                input = self.inputs.recv(), if self.open => match input {
                    None => self.open = false,
                    Some(_) => {
                        self.answered += 1;
                        return Woke::Answer(format!("{LIVE_ECHO}:{}", self.answered));
                    }
                },
            }
        }
    }
}

/// Carries out the instruction of a turn, and replies as the instruction asks.
fn run(mut ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
    Box::pin(async_stream::try_stream! {
        let inst = instruction_of(ctx.message.as_ref(), ctx.stored_task.as_ref())
            .map_err(|e| A2AError::new(-32600, e))?;
        let asks = TaskAsks::of(&inst);
        let ids = ctx.task_info();

        // The first turn only asks. The input is the next message for the
        // task, and the turn it starts carries the instruction out.
        if asks.await_input && ctx.stored_task.is_none() {
            yield update(&ids, TaskState::Working, None);
            yield update(&ids, TaskState::InputRequired, Some(INPUT_PLEASE.to_string()));
            return;
        }

        // The task exists from here, so a live exchange can send its next
        // messages while the instruction is carried out.
        yield update(&ids, TaskState::Working, None);

        let cancel = ctx.cancel.clone();
        let mut listening = Listening::new(std::mem::take(&mut ctx.inputs));

        let served = ctx.version.as_str();
        let mut work = ItkExecutor::handle_instruction(&inst, served).boxed();
        let mut said = loop {
            match listening.wait(&mut work, &cancel).await {
                Woke::Done(done) => break done.map_err(|e| {
                    info!(error = %e, "instruction handling failed");
                    A2AError::new(-32000, e)
                })?,
                Woke::Answer(text) => yield update(&ids, TaskState::Working, Some(text)),
                Woke::Canceled => return,
            }
        };
        said.extend(artifacts_received(&ctx.artifact_updates));
        let response = said.join("\n");

        if asks.hold_task {
            let working = format!("{response}\n{TASK_FINISHED}");
            yield update(&ids, TaskState::Working, Some(working));

            // Keep alive, until the task is canceled or the hold runs out.
            for _ in 0..HEARTBEATS {
                let mut beat = Box::pin(sleep(HEARTBEAT));
                loop {
                    match listening.wait(&mut beat, &cancel).await {
                        Woke::Done(()) => break,
                        Woke::Answer(text) => yield update(&ids, TaskState::Working, Some(text)),
                        Woke::Canceled => return,
                    }
                }
                yield update(&ids, TaskState::Working, None);
            }
        } else if asks.hold_ms > 0 {
            // Working with nothing to say yet, so a long-poll has to wait.
            let mut hold = Box::pin(sleep(Duration::from_millis(u64::from(asks.hold_ms))));
            loop {
                match listening.wait(&mut hold, &cancel).await {
                    Woke::Done(()) => break,
                    Woke::Answer(text) => yield update(&ids, TaskState::Working, Some(text)),
                    Woke::Canceled => return,
                }
            }
        }
        yield update(&ids, TaskState::Completed, Some(response));
    })
}

/// The ITK instruction that opened `task`, if it was opened by one.
fn opened_by_instruction(task: &Task) -> bool {
    opening_message(task)
        .is_some_and(|opening| extract_instruction(opening).is_ok_and(|inst| inst.step.is_some()))
}

impl AgentExecutor for ItkExecutor {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        if let Some(behavior) = crate::acts::behavior_for(&ctx) {
            return crate::acts::run(behavior, ctx);
        }
        run(ctx)
    }

    /// A message to a task that an instruction opened, while its turn works,
    /// goes to the turn, which answers it. The rest is the default's, and an
    /// ACTS task's is its own.
    fn admit(&self, input: &InputView<'_>) -> Admission {
        let task = input.task();
        if crate::acts::behavior_of(task).is_some() {
            return crate::acts::admit(input);
        }
        // A task that asks for input is answered by a turn of its own.
        let works = task.status.state != TaskState::InputRequired;
        if input.turn_running() && input.message().is_some() && works && opened_by_instruction(task)
        {
            return Admission::Accept(Delivery::Live);
        }
        default_admission(input)
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        info!(task_id = %ctx.task_id, "Cancel requested");
        stream::once(async move {
            Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
                ctx.task_id,
                ctx.context_id,
                TaskStatus::new(TaskState::Canceled),
            )))
        })
        .boxed()
    }
}
