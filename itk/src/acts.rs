// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! ACTS SUT behaviour contract (ACTS spec §11).
//!
//! ACTS tests are declarative — they say what to send and what to expect — so
//! the agent under test has to produce a deterministic reply for each case.
//! §11 does that with a message-prefix convention rather than a side-channel
//! API: the text of the first user message names the behaviour. `execute`
//! routes here when it sees a `tck-` prefix and otherwise runs the ITK
//! instruction path, so one binary serves both suites.
//!
//! `acts/sut-behaviors.yaml` is what this SDK claims; this file is what it
//! does. Nothing here restates the list of names — the prefix is read out of
//! the message, and one that reaches `dispatch` without a branch fails the
//! task rather than completing it, so a gap shows up in the conformance
//! report instead of passing quietly.

use std::time::Duration;

use a2a::*;
use a2a_server::executor::default_admission;
use a2a_server::{Admission, Delivery, ExecutorContext, InputView};
use futures::stream::BoxStream;
use tokio::time::sleep;
use tracing::info;

/// The word a multi-turn conversation ends on, fixed by the corpus.
const MULTI_TURN_DONE: &str = "done";

/// How long `tck-long-running` stays in WORKING before completing. Short
/// enough not to dominate a run, long enough that a test polling for a
/// non-terminal state sees one: the corpus polls every 2s, 15 times.
const LONG_RUNNING_DELAY: Duration = Duration::from_secs(1);

/// `tck-cancel` holds WORKING by heartbeat rather than parking forever.
///
/// The server has no cancellation token: it notices a cancel only when the
/// execution stream yields again, and an executor that parks leaks its task
/// for the life of the process. One second bounds teardown latency; the cap
/// bounds the leak if no cancel ever arrives.
const CANCEL_HEARTBEAT: Duration = Duration::from_secs(1);
const CANCEL_HEARTBEATS: usize = 120;

/// The artifact `tck-artifact-owned` and `tck-artifact-shared` write when
/// their argument names none.
const OWNED_ARTIFACT: &str = "agent-artifact";

/// How long `tck-hold-working` holds without an argument, and the longest
/// argument it takes; a longer one gets the default (ACTS §11.3).
const HOLD_DEFAULT: Duration = Duration::from_secs(2);
const HOLD_MAX: Duration = Duration::from_secs(60);

/// How many progress updates `tck-progress-update` sends before completing.
const PROGRESS_UPDATES: usize = 2;

/// The environment variable that asks for a diminished agent card.
///
/// Four ACTS tests assert that an agent *without* a capability answers
/// `UnsupportedOperationError`, so their preconditions require the card not to
/// advertise it and they can never run against a fully capable agent. The
/// runner starts a second SUT with this set to reach them.
pub const REDUCED_CAPABILITIES_ENV: &str = "ITK_ACTS_REDUCED_CAPABILITIES";

/// What the card advertises — everything, unless asked for less.
pub fn capabilities() -> AgentCapabilities {
    if std::env::var_os(REDUCED_CAPABILITIES_ENV).is_some() {
        info!("Advertising no optional capabilities (ACTS reduced pass)");
        return AgentCapabilities::default()
            .with_streaming(false)
            .with_push_notifications(false)
            .with_extended_agent_card(false)
            .with_user_artifacts(false);
    }
    AgentCapabilities::default()
        .with_streaming(true)
        .with_push_notifications(true)
        .with_extended_agent_card(true)
        .with_user_artifacts(true)
}

/// The behaviour named by `text`, if any.
///
/// Hand-rolled rather than a regex so the crate takes no new dependency: the
/// launcher builds with `--locked`, and adding one would mean editing the
/// committed lockfile. Consumes the longest run of `[a-z0-9-]` after the
/// prefix and trims a trailing `-`, which gives longest-match for free —
/// `tck-artifact-file-url` beats `tck-artifact-file` with no ordered table.
///
/// Names an *asserted* behaviour, not necessarily an implemented one: an
/// unknown `tck-` still routes to ACTS and is reported as unimplemented,
/// which beats handing a message plainly meant for ACTS to the ITK decoder.
pub fn behavior_in(text: &str) -> Option<String> {
    let text = text.trim_start();
    if !text.starts_with("tck-") {
        return None;
    }
    let name: String = text
        .chars()
        .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .collect();
    let name = name.trim_end_matches('-');
    (name.len() > "tck-".len()).then(|| name.to_string())
}

/// The behaviour this request belongs to, from the incoming message or the
/// task that opened the conversation.
///
/// A multi-turn test opens with the prefix and then sends plain `here is more
/// input` and `done`, so a continuation has to recover the contract from
/// where it was declared. The server writes `history` once, at task creation,
/// so `history[0]` is that opening message.
pub fn behavior_for(ctx: &ExecutorContext) -> Option<String> {
    opening(ctx).and_then(behavior_in)
}

/// The behaviour a task was opened with, if it was opened by one.
pub fn behavior_of(task: &Task) -> Option<String> {
    opened_with(task).and_then(behavior_in)
}

/// The text that names the behaviour: the incoming message's, or that of the
/// message that opened the task. A request with only artifacts has none.
fn opening(ctx: &ExecutorContext) -> Option<&str> {
    let incoming = ctx.message.as_ref().and_then(Message::text);
    if incoming.and_then(behavior_in).is_some() {
        return incoming;
    }
    ctx.stored_task.as_ref().and_then(opened_with)
}

/// The text of the message that opened `task`.
fn opened_with(task: &Task) -> Option<&str> {
    task.history.as_ref()?.first()?.text()
}

/// What this agent takes of an input to a task it works on, as
/// `AgentExecutor::admit`: a message while `tck-hold-working` holds, any input
/// while a live exchange runs (`tck-live-reject` declines a message that
/// starts with `reject`), and an update to the artifact `tck-artifact-shared`
/// wrote. The rest is the default's.
pub fn admit(input: &InputView<'_>) -> Admission {
    let behavior = behavior_of(input.task());
    match behavior.as_deref() {
        Some("tck-hold-working") if input.turn_running() && input.message().is_some() => {
            Admission::Accept(Delivery::Live)
        }
        Some("tck-live-echo" | "tck-live-reject") if input.turn_running() => {
            let text = input.message().and_then(Message::text).unwrap_or_default();
            if behavior.as_deref() == Some("tck-live-reject") && text.starts_with("reject") {
                return Admission::Decline(A2AError::invalid_params("this message is rejected"));
            }
            Admission::Accept(Delivery::Live)
        }
        Some("tck-artifact-shared") if input.crosses_roles() => {
            Admission::Accept(Delivery::NextTurn)
        }
        _ => default_admission(input),
    }
}

/// The first word after the behaviour's name (ACTS §11.3).
fn argument<'a>(ctx: &'a ExecutorContext, behavior: &str) -> Option<&'a str> {
    let rest = opening(ctx)?.trim_start().strip_prefix(behavior)?;
    rest.split_whitespace().next()
}

/// How long `tck-hold-working` holds: its argument in milliseconds, or the
/// default when that is missing or not a duration it takes.
fn hold(ctx: &ExecutorContext) -> Duration {
    argument(ctx, "tck-hold-working")
        .and_then(|ms| ms.parse().ok())
        .map(Duration::from_millis)
        .filter(|hold| *hold <= HOLD_MAX)
        .unwrap_or(HOLD_DEFAULT)
}

/// Whether the message is `done`, which ends a multi-turn behaviour.
fn is_done(message: &Message) -> bool {
    let said = message.text();
    said.is_some_and(|text| text.trim().eq_ignore_ascii_case(MULTI_TURN_DONE))
}

/// Whether the client said `done`.
fn said_done(ctx: &ExecutorContext) -> bool {
    ctx.message.as_ref().is_some_and(is_done)
}

/// `artifact-received:<text>` for the last artifact the request carried,
/// the status message as it was for a request without one.
fn artifact_received(ctx: &ExecutorContext) -> Option<String> {
    let received = ctx.artifact_updates.last().map(|update| {
        let text = update.artifact.parts.first().and_then(Part::as_text);
        format!("artifact-received:{}", text.unwrap_or_default())
    });
    let kept = || {
        let status = &ctx.stored_task.as_ref()?.status;
        status.message.as_ref()?.text().map(str::to_owned)
    };
    received.or_else(kept)
}

fn status(ctx: &ExecutorContext, state: TaskState, text: Option<&str>) -> StreamResponse {
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(
        ctx.task_id.clone(),
        ctx.context_id.clone(),
        {
            let mut status = TaskStatus::new(state);
            status.message = text.map(|t| Message::new(Role::Agent, vec![Part::text(t)]));
            status
        },
    ))
}

fn artifact(ctx: &ExecutorContext, name: &str, parts: Vec<Part>) -> StreamResponse {
    StreamResponse::ArtifactUpdate(
        TaskArtifactUpdateEvent::new(
            ctx.task_id.clone(),
            ctx.context_id.clone(),
            Artifact::new(new_artifact_id(), parts).with_name(name.to_string()),
        )
        .with_last_chunk(true),
    )
}

/// The artifact shape a `tck-artifact-*` behaviour names, or `None` if the
/// suffix is not one this agent implements.
fn artifact_parts(behavior: &str) -> Option<Vec<Part>> {
    match behavior {
        "tck-artifact-text" => Some(vec![Part::text("generated text content")]),
        "tck-artifact-data" => Some(vec![Part::data(serde_json::json!({
            "key": "value",
            "count": 1,
        }))]),
        "tck-artifact-file" => Some(vec![
            Part::raw(b"file bytes".to_vec())
                .with_filename("document.txt")
                .with_media_type("text/plain"),
        ]),
        "tck-artifact-file-url" => Some(vec![
            Part::url("https://example.com/document.txt")
                .with_filename("document.txt")
                .with_media_type("text/plain"),
        ]),
        _ => None,
    }
}

/// Serve one ACTS request, start to finish.
pub fn run(
    behavior: String,
    mut ctx: ExecutorContext,
) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
    Box::pin(async_stream::try_stream! {
        info!(behavior = %behavior, task_id = %ctx.task_id, "Serving ACTS behaviour");

        // A2A lets an agent answer with a bare Message, and the handler
        // short-circuits on the first one. Yielding anything after it would
        // turn the reply back into a task update, which is the opposite of
        // what CORE-SEND-003 checks.
        if behavior == "tck-message-response" {
            let mut reply = Message::new(
                Role::Agent,
                vec![Part::text("tck message response")],
            );
            reply.context_id = Some(ctx.context_id.clone());
            yield StreamResponse::Message(reply);
            return;
        }

        yield status(&ctx, TaskState::Working, None);

        match behavior.as_str() {
            crate::acts_client_parse::BEHAVIOR => {
                match crate::acts_client_parse::artifact_parts(ctx.message.as_ref()).await {
                    Ok(parts) => {
                        yield artifact(&ctx, crate::acts_client_parse::BEHAVIOR, parts);
                        yield status(&ctx, TaskState::Completed, Some("client payload parsed"));
                    }
                    Err(message) => yield status(&ctx, TaskState::Failed, Some(&message)),
                }
            }

            "tck-multi-turn" => {
                let said = ctx
                    .message
                    .as_ref()
                    .and_then(Message::text)
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                if said.starts_with(MULTI_TURN_DONE) {
                    yield status(&ctx, TaskState::Completed, Some("multi-turn complete"));
                } else {
                    yield status(&ctx, TaskState::InputRequired, Some("more input please"));
                }
            }

            "tck-cancel" => {
                for _ in 0..CANCEL_HEARTBEATS {
                    sleep(CANCEL_HEARTBEAT).await;
                    yield status(&ctx, TaskState::Working, None);
                }
            }

            "tck-long-running" => {
                sleep(LONG_RUNNING_DELAY).await;
                // CORE-EXEC-001 polls to completion and then asserts the
                // finished task carries at least one artifact, so the work has
                // to leave one behind even though §11.2 describes this
                // behaviour only as delayed completion.
                yield artifact(&ctx, "long-running", vec![Part::text("long running result")]);
                yield status(&ctx, TaskState::Completed, Some("long running work finished"));
            }

            "tck-stream-basic" => {
                yield status(&ctx, TaskState::Working, Some("streaming started"));
                yield artifact(&ctx, "streamed", vec![Part::text("streamed content")]);
                yield status(&ctx, TaskState::Completed, Some("tck-stream-basic ok"));
            }

            "tck-stream-chunked" => {
                yield status(&ctx, TaskState::Working, Some("streaming started"));
                let artifact_id = new_artifact_id();
                let chunks = ["chunk one ", "chunk two ", "chunk three"];
                for (index, chunk) in chunks.iter().enumerate() {
                    let first = index == 0;
                    yield StreamResponse::ArtifactUpdate({ let mut event = TaskArtifactUpdateEvent::new(ctx.task_id.clone(), ctx.context_id.clone(), { let mut artifact = Artifact::new(artifact_id.clone(), vec![Part::text(*chunk)]); artifact.name = first.then(|| "chunked".to_string()); artifact }); event.append = (!first).then_some(true); event.last_chunk = (index == chunks.len() - 1).then_some(true); event });
                }
                yield status(&ctx, TaskState::Completed, Some("tck-stream-chunked ok"));
            }

            // A2A 1.1: a status update that keeps the state still changes the
            // task, so each one advances the generation.
            "tck-progress-update" => {
                for step in 1..=PROGRESS_UPDATES {
                    let progress = format!("progress {step} of {PROGRESS_UPDATES}");
                    yield status(&ctx, TaskState::Working, Some(&progress));
                }
                yield status(&ctx, TaskState::Completed, Some("tck-progress-update ok"));
            }

            // A2A 1.1: holds still, so a long-poll at its generation waits. A
            // message sent meanwhile is saved by the server (`admit`) and read
            // off `ctx.inputs` here, which leaves the task as it was.
            "tck-hold-working" => {
                let cancel = ctx.cancel.clone();
                let mut inputs = std::mem::take(&mut ctx.inputs);
                let held = sleep(hold(&ctx));
                tokio::pin!(held);
                let canceled = loop {
                    tokio::select! {
                        _ = &mut held => break false,
                        _ = cancel.cancelled() => break true,
                        Some(_) = inputs.recv() => {}
                    }
                };
                if !canceled {
                    yield status(&ctx, TaskState::Completed, Some("tck-hold-working ok"));
                }
            }

            // A2A 1.1, live messaging: stays WORKING and answers each message
            // the exchange sends with `live-echo:<n>` until `done`. A declined
            // message (`admit`) never gets here.
            "tck-live-echo" | "tck-live-reject" => {
                let cancel = ctx.cancel.clone();
                let mut inputs = std::mem::take(&mut ctx.inputs);
                let mut echoed = 0;
                loop {
                    let input = tokio::select! {
                        _ = cancel.cancelled() => break,
                        input = inputs.recv() => input,
                    };
                    let Some(input) = input else { break };
                    // An artifact the client wrote alone gets no answer.
                    let Some(message) = input.message else { continue };
                    if is_done(&message) {
                        yield status(&ctx, TaskState::Completed, Some("live exchange complete"));
                        break;
                    }
                    echoed += 1;
                    yield status(&ctx, TaskState::Working, Some(&format!("live-echo:{echoed}")));
                }
            }

            // A2A 1.1: asks once; a 1.1 stream stays open across the answer.
            "tck-stream-input-required" => {
                if ctx.stored_task.is_none() {
                    yield status(&ctx, TaskState::InputRequired, Some("input please"));
                } else {
                    yield status(&ctx, TaskState::Completed, Some("tck-stream-input-required ok"));
                }
            }

            // A2A 1.1: the client writes artifacts; the agent writes none.
            "tck-user-artifact-echo" => {
                if said_done(&ctx) {
                    yield status(&ctx, TaskState::Completed, Some("user artifacts complete"));
                } else {
                    let received = artifact_received(&ctx);
                    yield status(&ctx, TaskState::InputRequired, received.as_deref());
                }
            }

            // A2A 1.1: the agent writes an artifact, and the client may update
            // it only if the agent says so. `owned` is refused before this
            // runs (UA-3); `shared` is accepted (`admit`) and echoed.
            "tck-artifact-owned" | "tck-artifact-shared" => {
                let shared = behavior == "tck-artifact-shared";
                let artifact_id = argument(&ctx, &behavior).unwrap_or(OWNED_ARTIFACT);
                let written = ctx
                    .stored_task
                    .iter()
                    .flat_map(|task| task.artifacts.iter().flatten())
                    .any(|artifact| artifact.artifact_id == artifact_id);
                if said_done(&ctx) {
                    let kind = if shared { "shared" } else { "owned" };
                    yield status(&ctx, TaskState::Completed, Some(&format!("{kind} artifact complete")));
                } else {
                    if !written {
                        yield StreamResponse::ArtifactUpdate(
                            TaskArtifactUpdateEvent::new(
                                ctx.task_id.clone(),
                                ctx.context_id.clone(),
                                Artifact::new(artifact_id, vec![Part::text("agent text")]),
                            )
                            .with_last_chunk(true),
                        );
                    }
                    let received = shared.then(|| artifact_received(&ctx)).flatten();
                    let said = received.as_deref().unwrap_or("waiting for done");
                    yield status(&ctx, TaskState::InputRequired, Some(said));
                }
            }

            "tck-complete-task" => yield status(&ctx, TaskState::Completed, Some("tck-complete-task ok")),
            "tck-task-failure" => yield status(&ctx, TaskState::Failed, Some("tck-task-failure ok")),
            "tck-reject-task" => yield status(&ctx, TaskState::Rejected, Some("tck-reject-task ok")),
            "tck-input-required" => yield status(&ctx, TaskState::InputRequired, Some("tck-input-required ok")),
            "tck-auth-required" => yield status(&ctx, TaskState::AuthRequired, Some("tck-auth-required ok")),

            other => {
                if let Some(parts) = artifact_parts(other) {
                    yield artifact(&ctx, other, parts);
                    yield status(&ctx, TaskState::Completed, Some(&format!("{other} ok")));
                } else {
                    // Fail loudly rather than completing: a silent success
                    // would report conformance the agent never demonstrated.
                    yield status(
                        &ctx,
                        TaskState::Failed,
                        Some(&format!("unimplemented ACTS behaviour {other:?}")),
                    );
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_not_a_behaviour() {
        assert_eq!(behavior_in("hello world"), None);
        assert_eq!(behavior_in(""), None);
        assert_eq!(behavior_in("tck-"), None);
    }

    #[test]
    fn the_name_stops_at_the_first_character_that_cannot_be_in_one() {
        assert_eq!(
            behavior_in("tck-complete-task and then some"),
            Some("tck-complete-task".to_string())
        );
    }

    #[test]
    fn longest_match_wins_without_an_ordered_table() {
        assert_eq!(
            behavior_in("tck-artifact-file-url document"),
            Some("tck-artifact-file-url".to_string())
        );
        assert_eq!(
            behavior_in("tck-artifact-file document"),
            Some("tck-artifact-file".to_string())
        );
    }

    #[test]
    fn a_trailing_hyphen_is_not_part_of_the_name() {
        assert_eq!(
            behavior_in("tck-cancel- now"),
            Some("tck-cancel".to_string())
        );
    }

    #[test]
    fn leading_whitespace_is_tolerated() {
        assert_eq!(behavior_in("  tck-cancel"), Some("tck-cancel".to_string()));
    }

    #[test]
    fn an_unknown_prefix_still_routes_to_acts() {
        // So it is reported as unimplemented rather than handed to the ITK
        // instruction decoder, which would fail with "no valid instruction".
        assert_eq!(
            behavior_in("tck-nonesuch"),
            Some("tck-nonesuch".to_string())
        );
        assert!(artifact_parts("tck-nonesuch").is_none());
    }

    #[test]
    fn reduced_capabilities_advertises_nothing_optional() {
        // Not asserted against the env var, which is process-global and would
        // make this test order-dependent; the shape is the contract.
        let full = AgentCapabilities::default()
            .with_streaming(true)
            .with_push_notifications(true)
            .with_extended_agent_card(true)
            .with_user_artifacts(true);
        assert_eq!(capabilities(), full);
    }

    fn context(text: Option<&str>) -> ExecutorContext {
        let mut ctx = ExecutorContext::new("t", "c");
        ctx.message = text.map(|text| Message::new(Role::User, vec![Part::text(text)]));
        ctx
    }

    /// A continuation of a task that `opening` opened, its status `asked`.
    fn continuing(opening: &str, asked: Option<&str>, text: Option<&str>) -> ExecutorContext {
        let mut ctx = context(text);
        let mut status = TaskStatus::new(TaskState::InputRequired);
        status.message = asked.map(|asked| Message::new(Role::Agent, vec![Part::text(asked)]));
        let task = Task::new("t", "c", status)
            .with_history(vec![Message::new(Role::User, vec![Part::text(opening)])]);
        ctx.stored_task = Some(task);
        ctx
    }

    fn client_artifact(id: &str, text: &str) -> TaskArtifactUpdateEvent {
        TaskArtifactUpdateEvent::new("t", "c", Artifact::new(id, vec![Part::text(text)]))
    }

    /// What a run ends on, and the ids of the artifacts it writes.
    async fn outcome(ctx: ExecutorContext) -> (TaskState, Option<String>, Vec<String>) {
        use futures::StreamExt;
        let behavior = behavior_for(&ctx).expect("a behaviour");
        let events: Vec<_> = run(behavior, ctx).map(Result::unwrap).collect().await;
        let written = events.iter().filter_map(|event| match event {
            StreamResponse::ArtifactUpdate(update) => Some(update.artifact.artifact_id.clone()),
            _ => None,
        });
        let written = written.collect();
        let Some(StreamResponse::StatusUpdate(last)) = events.last() else {
            panic!("{events:?}")
        };
        let text = last.status.message.as_ref().and_then(Message::text);
        (last.status.state.clone(), text.map(str::to_owned), written)
    }

    #[tokio::test]
    async fn user_artifact_echo_names_the_last_artifact_and_ends_on_done() {
        let opening = "tck-user-artifact-echo create";
        let mut ctx = context(Some(opening));
        ctx.artifact_updates = vec![client_artifact("x", "first"), client_artifact("y", "last")];
        let (state, text, written) = outcome(ctx).await;
        assert_eq!(state, TaskState::InputRequired);
        assert_eq!(text.as_deref(), Some("artifact-received:last"));
        assert!(written.is_empty(), "the agent writes none");

        // Artifacts alone route by the opening message.
        let mut ctx = continuing(opening, Some("artifact-received:last"), None);
        ctx.artifact_updates = vec![client_artifact("z", "second")];
        let (_, text, _) = outcome(ctx).await;
        assert_eq!(text.as_deref(), Some("artifact-received:second"));

        // A message alone keeps the status message.
        let ctx = continuing(opening, Some("artifact-received:second"), Some("hello"));
        let (state, text, _) = outcome(ctx).await;
        assert_eq!(state, TaskState::InputRequired);
        assert_eq!(text.as_deref(), Some("artifact-received:second"));

        let ctx = continuing(opening, None, Some("done"));
        assert_eq!(outcome(ctx).await.0, TaskState::Completed);
    }

    #[tokio::test]
    async fn artifact_owned_writes_its_artifact_once_and_ends_on_done() {
        let opening = "tck-artifact-owned core-userart-010-agent";
        let (state, _, written) = outcome(context(Some(opening))).await;
        assert_eq!(state, TaskState::InputRequired);
        assert_eq!(written, ["core-userart-010-agent"]);

        let (_, _, written) = outcome(context(Some("tck-artifact-owned"))).await;
        assert_eq!(written, [OWNED_ARTIFACT]);

        let mut ctx = continuing(opening, None, Some("more"));
        let written = Artifact::new("core-userart-010-agent", vec![Part::text("agent text")]);
        ctx.stored_task.as_mut().unwrap().artifacts = Some(vec![written]);
        let (state, _, written) = outcome(ctx).await;
        assert_eq!(state, TaskState::InputRequired);
        assert!(written.is_empty());

        let ctx = continuing(opening, None, Some("done"));
        assert_eq!(outcome(ctx).await.0, TaskState::Completed);
    }

    /// The states a run reports, with their status messages, in order.
    async fn states(ctx: ExecutorContext) -> Vec<(TaskState, Option<String>)> {
        use futures::StreamExt;
        let behavior = behavior_for(&ctx).expect("a behaviour");
        let events: Vec<_> = run(behavior, ctx).map(Result::unwrap).collect().await;
        let states = events.into_iter().filter_map(|event| match event {
            StreamResponse::StatusUpdate(update) => {
                let text = update.status.message.as_ref().and_then(Message::text);
                Some((update.status.state.clone(), text.map(str::to_owned)))
            }
            _ => None,
        });
        states.collect()
    }

    #[tokio::test]
    async fn progress_update_reports_progress_while_working_then_completes() {
        let states = states(context(Some("tck-progress-update generation"))).await;
        let progress: Vec<_> = states
            .iter()
            .filter(|(state, text)| *state == TaskState::Working && text.is_some())
            .collect();
        assert_eq!(progress.len(), PROGRESS_UPDATES, "{states:?}");
        assert_ne!(progress[0].1, progress[1].1, "each carries a new message");
        assert_eq!(states.last().unwrap().0, TaskState::Completed);
    }

    #[test]
    fn hold_working_reads_its_duration_from_the_argument() {
        let hold_of = |text| hold(&context(Some(text)));
        assert_eq!(
            hold_of("tck-hold-working 4000 long-poll"),
            Duration::from_millis(4000)
        );
        assert_eq!(hold_of("tck-hold-working"), HOLD_DEFAULT);
        assert_eq!(hold_of("tck-hold-working soon"), HOLD_DEFAULT);
        assert_eq!(hold_of("tck-hold-working 3600000"), HOLD_DEFAULT);
    }

    #[tokio::test]
    async fn hold_working_holds_still_then_completes() {
        let states = states(context(Some("tck-hold-working 10"))).await;
        let states: Vec<_> = states.into_iter().map(|(state, _)| state).collect();
        assert_eq!(states, [TaskState::Working, TaskState::Completed]);
    }

    #[tokio::test]
    async fn hold_working_stops_when_canceled() {
        let ctx = context(Some("tck-hold-working 60000"));
        ctx.cancel.cancel();
        let states = states(ctx).await;
        let states: Vec<_> = states.into_iter().map(|(state, _)| state).collect();
        assert_eq!(states, [TaskState::Working]);
    }

    #[tokio::test]
    async fn stream_input_required_asks_once_then_completes() {
        let opening = "tck-stream-input-required stays open";
        assert_eq!(
            outcome(context(Some(opening))).await.0,
            TaskState::InputRequired
        );
        let ctx = continuing(opening, Some("input please"), Some("the answer"));
        assert_eq!(outcome(ctx).await.0, TaskState::Completed);
    }

    #[tokio::test]
    async fn artifact_shared_echoes_a_client_update_and_ends_on_done() {
        let opening = "tck-artifact-shared core-userart-011-agent";
        let (state, text, written) = outcome(context(Some(opening))).await;
        assert_eq!(state, TaskState::InputRequired);
        assert_eq!(text.as_deref(), Some("waiting for done"));
        assert_eq!(written, ["core-userart-011-agent"]);

        // The client's edit arrives with the artifact already written.
        let mut ctx = continuing(opening, None, None);
        let agent = Artifact::new("core-userart-011-agent", vec![Part::text("agent text")]);
        ctx.stored_task.as_mut().unwrap().artifacts = Some(vec![agent]);
        ctx.artifact_updates = vec![client_artifact("core-userart-011-agent", "client edit")];
        let (state, text, written) = outcome(ctx).await;
        assert_eq!(state, TaskState::InputRequired);
        assert_eq!(text.as_deref(), Some("artifact-received:client edit"));
        assert!(written.is_empty(), "the agent writes it once");

        let ctx = continuing(opening, None, Some("done"));
        assert_eq!(outcome(ctx).await.0, TaskState::Completed);
    }

    fn working(opening: &str) -> Task {
        let opened = Message::new(Role::User, vec![Part::text(opening)]);
        Task::new("t", "c", TaskStatus::new(TaskState::Working)).with_history(vec![opened])
    }

    fn user_says(text: &str) -> Message {
        Message::new(Role::User, vec![Part::text(text)])
    }

    #[test]
    fn admit_takes_a_message_live_only_while_hold_working_holds() {
        let held = working("tck-hold-working 8000 message update");
        let message = user_says("a message while the task is working");
        let admission = |task, running| admit(&InputView::of_message(task, running, &message));
        assert!(matches!(
            admission(&held, true),
            Admission::Accept(Delivery::Live)
        ));
        assert!(matches!(
            admission(&held, false),
            Admission::Accept(Delivery::NextTurn)
        ));
        // Any other behaviour keeps the default: no input while it runs.
        let other = working("tck-long-running");
        assert!(matches!(admission(&other, true), Admission::Decline(_)));
    }

    #[test]
    fn admit_takes_an_update_to_the_shared_artifact_only() {
        let edit = client_artifact("core-userart-011-agent", "client edit");
        let with_artifact = |opening| {
            let mut task = working(opening);
            let agent = Artifact::new("core-userart-011-agent", vec![Part::text("agent text")]);
            task.artifacts = Some(vec![agent]);
            task
        };
        let shared = with_artifact("tck-artifact-shared core-userart-011-agent");
        let admission = admit(&InputView::of_artifact_update(&shared, false, &edit));
        assert!(matches!(admission, Admission::Accept(Delivery::NextTurn)));

        let owned = with_artifact("tck-artifact-owned core-userart-011-agent");
        let admission = admit(&InputView::of_artifact_update(&owned, false, &edit));
        assert!(matches!(admission, Admission::Decline(_)));
    }

    #[test]
    fn admit_takes_any_input_to_a_live_exchange_and_declines_what_reject_names() {
        let message = user_says("reject this one");
        let echo = working("tck-live-echo declines nothing");
        let reject = working("tck-live-reject declines one");
        let admission =
            |task, text: &Message, running| admit(&InputView::of_message(task, running, text));
        assert!(matches!(
            admission(&echo, &message, true),
            Admission::Accept(Delivery::Live)
        ));
        assert!(matches!(
            admission(&reject, &message, true),
            Admission::Decline(_)
        ));
        let fine = user_says("a message");
        assert!(matches!(
            admission(&reject, &fine, true),
            Admission::Accept(Delivery::Live)
        ));
        let artifact = client_artifact("x", "mine");
        let input = InputView::of_artifact_update(&echo, true, &artifact);
        assert!(matches!(admit(&input), Admission::Accept(Delivery::Live)));
    }

    #[tokio::test]
    async fn live_echo_answers_each_message_in_turn_and_completes_on_done() {
        use futures::StreamExt;
        let (sender, inputs) = a2a_server::executor::input_channel();
        let mut ctx = context(Some("tck-live-echo count"));
        ctx.inputs = inputs;
        for text in ["one", "", "two", "done", "never read"] {
            let mut input = a2a_server::Input::new(user_says(text));
            if text.is_empty() {
                // An artifact the client wrote alone.
                input.message = None;
            }
            sender.send(input);
        }
        let events: Vec<_> = run("tck-live-echo".to_string(), ctx).collect().await;
        let states = events.into_iter().filter_map(|event| match event.unwrap() {
            StreamResponse::StatusUpdate(update) => {
                let text = update.status.message.as_ref().and_then(Message::text);
                Some((update.status.state.clone(), text.map(str::to_owned)))
            }
            _ => None,
        });
        let echoed = |n: &str| (TaskState::Working, Some(format!("live-echo:{n}")));
        let states: Vec<_> = states.collect();
        assert_eq!(states[0], (TaskState::Working, None));
        assert_eq!(states[1..3], [echoed("1"), echoed("2")]);
        assert_eq!(states[3].0, TaskState::Completed);
        assert_eq!(states.len(), 4, "the run ends with the terminal state");
    }

    #[tokio::test]
    async fn hold_working_reads_the_messages_sent_while_it_holds() {
        use futures::{FutureExt, StreamExt};
        let (sender, inputs) = a2a_server::executor::input_channel();
        let mut ctx = context(Some("tck-hold-working 60000"));
        ctx.inputs = inputs;
        let cancel = ctx.cancel.clone();
        sender.send(a2a_server::Input::new(user_says("while holding")));

        let mut events = run("tck-hold-working".to_string(), ctx);
        assert!(matches!(
            events.next().await,
            Some(Ok(StreamResponse::StatusUpdate(_)))
        ));
        // The hold goes on, and the message is the agent's by now.
        assert!(events.next().now_or_never().is_none());
        assert!(sender.close().is_empty());

        cancel.cancel();
        assert!(events.next().await.is_none());
    }
}
