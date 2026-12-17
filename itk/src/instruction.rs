// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! The `itk.Instruction` as a message carries it, and what its own replies ask
//! of the task that carries it out.

use a2a::*;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use prost::Message as _;
use tracing::info;

use crate::itk_proto::{Instruction, instruction::Step};

/// The line that ends the reply of a task that holds, so a caller that reads
/// the task's events knows the reply is whole.
pub const TASK_FINISHED: &str = "task-finished";

pub fn extract_instruction(message: &Message) -> Result<Instruction, String> {
    if message.parts.is_empty() {
        return Err("message has no parts".to_string());
    }

    // A part can decode to an instruction with no step (text that happens to
    // be base64): it stands only if no part carries one.
    let mut stepless = None;
    for part in &message.parts {
        // Check if this looks like a protobuf part (binary or base64)
        let is_binary_hint = part.media_type.as_deref() == Some("application/x-protobuf")
            || part.filename.as_deref() == Some("instruction.bin");

        // Try to extract instruction from PartContent enum
        match &part.content {
            // Raw binary part - try to decode directly
            a2a::PartContent::Raw(bytes) => {
                if is_binary_hint || !bytes.is_empty() {
                    if let Ok(inst) = Instruction::decode(bytes.as_slice()) {
                        info!("Decoded instruction from raw binary part");
                        if inst.step.is_some() {
                            return Ok(inst);
                        }
                        stepless.get_or_insert(inst);
                    }
                }
            }

            // Text part - could be base64-encoded protobuf
            a2a::PartContent::Text(text) => {
                // Try base64 decode first (trim whitespace to avoid decode failures)
                if let Ok(raw) = BASE64.decode(text.trim()) {
                    if let Ok(inst) = Instruction::decode(raw.as_slice()) {
                        info!("Decoded instruction from base64-encoded text part");
                        if inst.step.is_some() {
                            return Ok(inst);
                        }
                        stepless.get_or_insert(inst);
                    }
                }
                // Could also be plain text instruction (not proto) - skip for now
            }

            // URL and Data parts are not applicable for instruction proto
            _ => {}
        }
    }

    stepless.ok_or_else(|| "no valid ITK instruction found in message parts".to_string())
}

pub fn wrap_instruction(inst: &Instruction) -> Result<Message, String> {
    let mut bytes = Vec::new();
    inst.encode(&mut bytes)
        .map_err(|e| format!("proto encode failed: {e}"))?;
    let mut part = Part::raw(bytes);
    part.filename = Some("instruction.bin".to_string());
    part.media_type = Some("application/x-protobuf".to_string());
    Ok(Message::new(Role::User, vec![part]))
}

/// The message that opened `task`: the first of its history or, for a task
/// that a 1.1 client made, of its timeline.
pub fn opening_message(task: &Task) -> Option<&Message> {
    if let Some(first) = task.history.as_ref().and_then(|history| history.first()) {
        return Some(first);
    }
    task.timeline
        .iter()
        .flatten()
        .find_map(|entry| match &entry.entry {
            TimelineEntryKind::Message(message) => Some(message),
            _ => None,
        })
}

/// The instruction a turn carries out: the one its message carries, or else
/// the one that opened the task, for the turn that answers a request for input.
pub fn instruction_of(
    message: Option<&Message>,
    stored: Option<&Task>,
) -> Result<Instruction, String> {
    let own = message.map(extract_instruction);
    if let Some(Ok(inst)) = &own {
        // Text that happens to be base64 can decode to an instruction with no step.
        if inst.step.is_some() {
            return Ok(inst.clone());
        }
    }
    let opening = stored.and_then(opening_message);
    match (opening, own) {
        (Some(opening), _) => extract_instruction(opening),
        (None, Some(Err(error))) => Err(error),
        (None, _) => Err("missing message".to_string()),
    }
}

/// What the replies an agent gives itself ask of its task. A reply in an
/// instruction that the agent passes on to another does not count.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TaskAsks {
    /// Leave the task in WORKING until it is canceled.
    pub hold_task: bool,
    /// How long to keep the task in WORKING before completing it. The
    /// largest asked for; `hold_task` overrides it.
    pub hold_ms: u32,
    /// Ask for input before carrying out the instruction.
    pub await_input: bool,
}

impl TaskAsks {
    pub fn of(inst: &Instruction) -> Self {
        match &inst.step {
            Some(Step::ReturnResponse(reply)) => TaskAsks {
                hold_task: reply.hold_task,
                hold_ms: u32::try_from(reply.hold_ms).unwrap_or(0),
                await_input: reply.await_input,
            },
            Some(Step::Steps(series)) => series.instructions.iter().map(TaskAsks::of).fold(
                TaskAsks::default(),
                |all, own| TaskAsks {
                    hold_task: all.hold_task || own.hold_task,
                    hold_ms: all.hold_ms.max(own.hold_ms),
                    await_input: all.await_input || own.await_input,
                },
            ),
            _ => TaskAsks::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::itk_proto::{CallAgent, ReturnResponse, SeriesOfSteps};

    fn reply(build: impl FnOnce(&mut ReturnResponse)) -> Instruction {
        let mut response = ReturnResponse::default();
        build(&mut response);
        Instruction {
            step: Some(Step::ReturnResponse(response)),
        }
    }

    fn series(instructions: Vec<Instruction>) -> Instruction {
        Instruction {
            step: Some(Step::Steps(SeriesOfSteps {
                instructions,
                response_generator: 0,
            })),
        }
    }

    #[test]
    fn a_reply_asks_for_what_it_sets() {
        assert_eq!(TaskAsks::of(&reply(|_| {})), TaskAsks::default());
        let held = TaskAsks::of(&reply(|r| r.hold_task = true));
        assert_eq!(
            (held.hold_task, held.hold_ms, held.await_input),
            (true, 0, false)
        );
        let timed = TaskAsks::of(&reply(|r| r.hold_ms = 250));
        assert_eq!(
            (timed.hold_task, timed.hold_ms, timed.await_input),
            (false, 250, false)
        );
        let waiting = TaskAsks::of(&reply(|r| r.await_input = true));
        assert_eq!(
            (waiting.hold_task, waiting.hold_ms, waiting.await_input),
            (false, 0, true)
        );
    }

    #[test]
    fn a_series_asks_for_the_most_of_its_own_replies() {
        let asks = TaskAsks::of(&series(vec![
            reply(|r| r.hold_ms = 100),
            series(vec![
                reply(|r| r.hold_ms = 300),
                reply(|r| r.await_input = true),
            ]),
            reply(|r| r.hold_ms = 200),
        ]));
        assert_eq!(
            (asks.hold_task, asks.hold_ms, asks.await_input),
            (false, 300, true)
        );
    }

    #[test]
    fn a_reply_the_agent_passes_on_asks_nothing_of_its_task() {
        let passed_on = Instruction {
            step: Some(Step::CallAgent(Box::new(CallAgent {
                instruction: Some(Box::new(reply(|r| {
                    r.hold_task = true;
                    r.hold_ms = 500;
                    r.await_input = true;
                }))),
                ..Default::default()
            }))),
        };
        assert_eq!(TaskAsks::of(&passed_on), TaskAsks::default());
        let in_series = series(vec![reply(|_| {}), passed_on]);
        assert_eq!(TaskAsks::of(&in_series), TaskAsks::default());
    }

    #[test]
    fn a_negative_hold_is_no_hold() {
        assert_eq!(TaskAsks::of(&reply(|r| r.hold_ms = -5)).hold_ms, 0);
    }

    #[test]
    fn the_instruction_is_read_from_the_message_or_else_the_task_that_it_opened() {
        let opening = wrap_instruction(&reply(|r| r.response = "opened".into())).unwrap();
        let answer = Message::new(Role::User, vec![Part::text("here is the input")]);
        let mut task = Task::new("t", "c", TaskStatus::new(TaskState::InputRequired));
        task.history = Some(vec![opening.clone()]);

        let from = |message: Option<&Message>, task: Option<&Task>| {
            let inst = instruction_of(message, task).unwrap();
            match inst.step {
                Some(Step::ReturnResponse(r)) => r.response,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(from(Some(&opening), None), "opened");
        assert_eq!(from(Some(&answer), Some(&task)), "opened");
        assert_eq!(from(None, Some(&task)), "opened");

        // The opening message of a task a 1.1 client made is in its timeline.
        task.history = None;
        task.timeline = Some(vec![
            TimelineEntry::status(TaskStatus::new(TaskState::Submitted)),
            TimelineEntry::message(opening),
        ]);
        assert_eq!(from(Some(&answer), Some(&task)), "opened");

        assert!(instruction_of(Some(&answer), None).is_err());
        assert!(instruction_of(None, None).is_err());
    }

    #[test]
    fn a_part_that_decodes_to_no_step_does_not_hide_a_later_one() {
        let wanted = reply(|r| r.response = "later".into());
        let mut message = wrap_instruction(&wanted).unwrap();
        message.parts.insert(0, Part::text(""));
        let inst = extract_instruction(&message).unwrap();
        assert!(matches!(inst.step, Some(Step::ReturnResponse(ref r)) if r.response == "later"));

        // With nothing better, the first one stands.
        let only = Message::new(Role::User, vec![Part::text("")]);
        assert!(extract_instruction(&only).unwrap().step.is_none());
    }

    #[test]
    fn a_message_that_decodes_to_no_step_leaves_the_opening_instruction_in_force() {
        let opening = wrap_instruction(&reply(|r| r.response = "opened".into())).unwrap();
        let mut task = Task::new("t", "c", TaskStatus::new(TaskState::InputRequired));
        task.history = Some(vec![opening]);
        // Text is read as base64 first: "" and "eAE=" (an unknown field) decode.
        for text in ["", "eAE="] {
            let message = Message::new(Role::User, vec![Part::text(text)]);
            let inst = instruction_of(Some(&message), Some(&task)).unwrap();
            assert!(
                matches!(inst.step, Some(Step::ReturnResponse(ref r)) if r.response == "opened"),
                "{text:?}: {inst:?}"
            );
        }
    }
}
