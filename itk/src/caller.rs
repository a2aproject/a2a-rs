// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! The calling side of a traversal: the agent calls another agent as a
//! `CallAgent` step says, over the transport and at the A2A version it names,
//! and with the behavior it names.

use std::sync::Arc;
use std::time::Duration;

use a2a::*;
use a2a_client::A2AClientFactory;
use a2a_client::agent_card::AgentCardResolver;
use a2a_client::client::A2AClient;
use a2a_grpc::GrpcTransportFactory;
use a2a_server::CancellationToken;
use futures::StreamExt;
use tokio::time::{sleep, timeout};
use tracing::info;

use crate::instruction::{TASK_FINISHED, wrap_instruction};
use crate::itk_proto::{
    CallAgent, LiveMessageBehavior, PushNotificationBehavior, call_agent::Behavior,
};

type Client = A2AClient<Box<dyn a2a_client::Transport>>;

/// What a caller that is asked for input says to a task, and the token it adds
/// when the task refused an answer to an outdated generation.
const INPUT_ANSWER: &str = "here is the input";
const GENERATION_MISMATCH_OK: &str = "generation-mismatch:ok";

/// What a caller says of the generation a long-polled task finished at, and of
/// the refusal of a request on a live exchange.
const LONG_POLL: &str = "long-poll";
const STREAM_ERROR: &str = "stream-error";

/// The text that a task answers a message of a live exchange with.
const LIVE_ECHO: &str = "live-echo";

/// The task a request names that is not the one of its live exchange.
const FOREIGN_TASK: &str = "itk-foreign-task";

/// How long a caller waits for a task it polls or an exchange it reads. The
/// harness bounds a scenario sooner; this is for a run without it.
const LIMIT: Duration = Duration::from_secs(300);

/// How long to wait before asking again of a task that told nothing new and
/// whose server does not hold a long-poll.
const POLL_PAUSE: Duration = Duration::from_millis(100);

/// Calls the agent the step names and returns what it says.
pub async fn call_agent(call: &CallAgent) -> Result<Vec<String>, String> {
    info!(agent_card_uri = %call.agent_card_uri, transport = %call.transport, "Calling agent");

    let version = requested_version(&call.protocol_version)?;

    let resolver = AgentCardResolver::new(None);
    let card = resolver.resolve(&call.agent_card_uri).await.map_err(|e| {
        format!(
            "agent card resolution failed for {}: {e}",
            call.agent_card_uri
        )
    })?;
    let client = connect(&card, &call.transport, version).await?;

    let nested = call
        .instruction
        .as_deref()
        .ok_or_else(|| "CallAgent has no nested instruction".to_string())?;
    let message = wrap_instruction(nested)?;

    match &call.behavior {
        Some(Behavior::Resubscribe(r)) => {
            resubscribe(&client, message, r.from_last_seen_generation).await
        }
        Some(Behavior::PushNotification(pn)) => push(&client, message, pn, call.streaming).await,
        Some(Behavior::UserArtifacts(a)) => {
            user_artifacts(&client, message, &a.text, call.streaming).await
        }
        Some(Behavior::LongPoll(_)) => long_poll(&client, message).await,
        Some(Behavior::MultiTurn(m)) => multi_turn(&client, message, m.stale_attempt).await,
        Some(Behavior::LiveMessage(l)) => live_message(&client, message, l).await,
        // SendMessage (default) or unset
        Some(Behavior::SendMessage(_)) | None => send(&client, message, call.streaming).await,
    }
}

/// The A2A version a step asks for: none, or one this agent speaks.
fn requested_version(wanted: &str) -> Result<Option<A2AVersion>, String> {
    if wanted.is_empty() {
        return Ok(None);
    }
    A2AVersion::parse(wanted)
        .map(Some)
        .ok_or_else(|| format!("this agent does not speak A2A {wanted}"))
}

/// Why a live exchange did not open with its task: the first event is the
/// refusal of the opening request, or something else.
pub(crate) fn not_opened(first: &StreamResponse) -> String {
    match first {
        StreamResponse::Error(refused) => format!(
            "the live exchange was refused: {} {}",
            refused.code,
            refused.message.as_deref().unwrap_or_default()
        ),
        _ => "the live exchange did not open with the task".to_string(),
    }
}

/// The binding a transport name asks for.
fn binding_for(transport: &str) -> Result<&'static str, String> {
    match transport.to_uppercase().as_str() {
        // A step that names no transport is the proto3 default: JSON-RPC.
        "" | "JSONRPC" => Ok(TRANSPORT_PROTOCOL_JSONRPC),
        "GRPC" => Ok(TRANSPORT_PROTOCOL_GRPC),
        "HTTP_JSON" | "HTTP+JSON" | "REST" => Ok(TRANSPORT_PROTOCOL_HTTP_JSON),
        _ => Err(format!(
            "this agent does not know the transport {transport:?}"
        )),
    }
}

/// The card, narrowed to the interfaces a call may use: the ones of the
/// binding `transport` names and, when the step asks for a version, the ones
/// that list it. An error when none is left, so a call never goes out over
/// another transport or at another version than the step asked.
pub(crate) fn interfaces_for(
    card: &AgentCard,
    transport: &str,
    version: Option<A2AVersion>,
) -> Result<AgentCard, String> {
    let binding = binding_for(transport)?;
    let mut narrowed = card.clone();
    narrowed.supported_interfaces.retain(|interface| {
        interface.protocol_binding == binding
            && version
                .is_none_or(|wanted| A2AVersion::parse(&interface.protocol_version) == Some(wanted))
    });
    if narrowed.supported_interfaces.is_empty() {
        return Err(match version {
            Some(wanted) => format!("the agent card lists no {binding} interface at A2A {wanted}"),
            None => format!("the agent card lists no {binding} interface"),
        });
    }
    Ok(narrowed)
}

/// A client for the card's interface that the step asks for. With no version
/// named, the client speaks the newest one the interfaces list, as the SDK
/// negotiates it.
async fn connect(
    card: &AgentCard,
    transport: &str,
    version: Option<A2AVersion>,
) -> Result<Client, String> {
    let narrowed = interfaces_for(card, transport, version)?;
    let client = A2AClientFactory::builder()
        .register(Arc::new(GrpcTransportFactory::new()))
        .build()
        .create_from_card(&narrowed)
        .await
        .map_err(|e| format!("client creation failed: {e}"))?;
    if let Some(wanted) = version {
        if client.version() != wanted {
            return Err(format!(
                "the client speaks A2A {}, not the A2A {wanted} that the step asked for",
                client.version()
            ));
        }
    }
    Ok(client)
}

async fn send(client: &Client, msg: Message, streaming: bool) -> Result<Vec<String>, String> {
    let req = SendMessageRequest::new(msg);
    if streaming {
        stream_texts(client, &req, "streaming").await
    } else {
        unary_texts(client, &req, "send_message").await
    }
}

async fn unary_texts(
    client: &Client,
    req: &SendMessageRequest,
    what: &str,
) -> Result<Vec<String>, String> {
    let resp = client
        .send_message(req)
        .await
        .map_err(|e| format!("{what} failed: {e}"))?;
    Ok(text_from_response(resp))
}

async fn stream_texts(
    client: &Client,
    req: &SendMessageRequest,
    what: &str,
) -> Result<Vec<String>, String> {
    let mut stream = client
        .send_streaming_message(req)
        .await
        .map_err(|e| format!("send_streaming_message failed: {e}"))?;

    let mut results = Vec::new();
    while let Some(event) = stream.next().await {
        let event = event.map_err(|e| format!("{what} event error: {e}"))?;
        results.append(&mut text_from_stream_response(event));
    }
    Ok(results)
}

/// The push notification config a call registers, whose notifications go to
/// `<url>/notifications`. It names the A2A version only when the step does.
pub(crate) fn push_config(pn: &PushNotificationBehavior) -> TaskPushNotificationConfig {
    // The server fills in the task id.
    let config =
        TaskPushNotificationConfig::new(String::new(), format!("{}/notifications", pn.url))
            .with_id("itk-push")
            .with_token("itk-token");
    if pn.protocol_version.is_empty() {
        config
    } else {
        config.with_protocol_version(&pn.protocol_version)
    }
}

async fn push(
    client: &Client,
    msg: Message,
    pn: &PushNotificationBehavior,
    streaming: bool,
) -> Result<Vec<String>, String> {
    let req = SendMessageRequest::new(msg).with_configuration(
        SendMessageConfiguration::default().with_task_push_notification_config(push_config(pn)),
    );

    if streaming {
        stream_texts(client, &req, "push streaming").await
    } else {
        unary_texts(client, &req, "push send_message").await
    }
}

/// The generation an event reports of its task, if it carries one.
fn generation_of(event: &StreamResponse) -> Option<i64> {
    match event {
        StreamResponse::Task(t) => t.generation,
        StreamResponse::StatusUpdate(u) => u.generation,
        StreamResponse::ArtifactUpdate(u) => u.generation,
        StreamResponse::MessageUpdate(u) => u.generation,
        _ => None,
    }
    .filter(|generation| *generation != 0)
}

async fn resubscribe(
    client: &Client,
    msg: Message,
    from_last_seen_generation: bool,
) -> Result<Vec<String>, String> {
    info!("Executing resubscribe behavior");

    let req = SendMessageRequest::new(msg);

    // Initial streaming call – grab first event to get task ID.
    let mut stream = client
        .send_streaming_message(&req)
        .await
        .map_err(|e| format!("resubscribe initial streaming failed: {e}"))?;

    let mut task_id: Option<String> = None;
    let mut last_seen: Option<i64> = None;
    let mut results = Vec::new();
    if let Some(event) = stream.next().await {
        let event = event.map_err(|e| format!("resubscribe initial event error: {e}"))?;
        task_id = task_id_from_stream_response(&event);
        last_seen = generation_of(&event);
        results.extend(text_from_stream_response(event));
    }

    let task_id =
        task_id.ok_or_else(|| "resubscribe: no task ID from initial event".to_string())?;
    info!(task_id = %task_id, "Attempting resubscribe");

    let mut subscription = SubscribeToTaskRequest::new(task_id.clone());
    if from_last_seen_generation {
        subscription.last_seen_generation = last_seen;
    }
    let mut resub = match client.subscribe_to_task(&subscription).await {
        Ok(s) => {
            // Disconnect the original stream only after subscribe succeeds.
            drop(stream);
            s
        }
        Err(e) => {
            let err = e.to_string();
            let err_lc = err.to_ascii_lowercase();
            if err_lc.contains("task not found")
                || err_lc.contains("not found")
                || err_lc.contains("http 404")
                || err_lc.contains("failed to get task")
            {
                // Some SDK combinations can complete quickly enough that the
                // subscribe endpoint races with completion. In this case,
                // first try reading task state/history, then consume the
                // original stream instead of failing.
                info!(task_id = %task_id, error = %err, "Resubscribe raced with completion; consuming original stream");

                if let Ok(task) = client.get_task(&GetTaskRequest::new(task_id.clone())).await {
                    results.extend(text_from_task(&task));
                    if !results.is_empty() {
                        return Ok(results);
                    }
                }

                while let Some(event) = stream.next().await {
                    let event = event
                        .map_err(|ev| format!("resubscribe fallback stream event error: {ev}"))?;
                    results.extend(text_from_stream_response(event));
                }

                return Ok(results);
            }
            return Err(format!("subscribe_to_task failed: {e}"));
        }
    };

    let mut finished = false;

    while let Some(event) = resub.next().await {
        let event = event.map_err(|e| format!("resubscribe event error: {e}"))?;
        let texts = text_from_stream_response(event);
        for t in texts {
            if t.contains(TASK_FINISHED) {
                results.push(t.replace(TASK_FINISHED, ""));
                finished = true;
                break;
            }
            results.push(t);
        }
        if finished {
            break;
        }
    }
    drop(resub);

    info!(task_id = %task_id, "Canceling task after resubscribe");
    client
        .cancel_task(&CancelTaskRequest::new(task_id.clone()))
        .await
        .map_err(|e| format!("cancel_task failed: {e}"))?;

    Ok(results)
}

/// Sends `text` as a client-written artifact with the message, which creates
/// the task. The artifact names no task, and its generation is the server's.
async fn user_artifacts(
    client: &Client,
    msg: Message,
    text: &str,
    streaming: bool,
) -> Result<Vec<String>, String> {
    let artifact = Artifact::new(new_artifact_id(), vec![Part::text(text)]);
    let update = TaskArtifactUpdateEvent::new("", "", artifact);
    let req = SendMessageRequest::new(msg).with_artifact_updates(vec![update]);
    if streaming {
        stream_texts(client, &req, "user artifacts streaming").await
    } else {
        unary_texts(client, &req, "user artifacts send_message").await
    }
}

/// Sends without waiting, then reads the task with `GetTask` at the last
/// generation seen, which the server holds until the task moves on, until the
/// task is terminal. Says the reply, and the generation the task finished at.
async fn long_poll(client: &Client, msg: Message) -> Result<Vec<String>, String> {
    let req = SendMessageRequest::new(msg)
        .with_configuration(SendMessageConfiguration::default().with_return_immediately(true));
    let sent = client
        .send_message(&req)
        .await
        .map_err(|e| format!("long poll send_message failed: {e}"))?;
    let SendMessageResponse::Task(mut task) = sent else {
        return Err("a send with returnImmediately was not answered with a task".to_string());
    };

    let never = CancellationToken::new();
    let polling = async {
        while !task.status.state.is_terminal() {
            let next = client
                .wait_for_change(&task.id, task.generation, &never)
                .await
                .map_err(|e| format!("long poll get_task failed: {e}"))?
                .ok_or_else(|| "the long poll was canceled".to_string())?;
            let moved = next.generation != task.generation;
            task = next;
            if !moved && !task.status.state.is_terminal() {
                // A server with no generations tells nothing new.
                sleep(POLL_PAUSE).await;
            }
        }
        Ok::<_, String>(())
    };
    timeout(LIMIT, polling)
        .await
        .map_err(|_| format!("task {} did not finish within {LIMIT:?}", task.id))??;

    let generation = task.generation.unwrap_or(0);
    let mut said = text_from_response(SendMessageResponse::Task(task));
    said.push(format!("{LONG_POLL}:{generation}"));
    Ok(said)
}

/// An answer to a task that asked for input, that applies only if the task is
/// still at `generation`.
fn answer(task_id: &str, context_id: &str, generation: i64) -> SendMessageRequest {
    let message = Message::new(Role::User, vec![Part::text(INPUT_ANSWER)])
        .with_task_id(task_id)
        .with_context_id(context_id);
    SendMessageRequest::new(message).with_configuration(
        SendMessageConfiguration::default().with_if_generation_match(generation),
    )
}

/// Streams the message until the task asks for input, then answers it. With
/// `stale_attempt` the answer first names the generation before the one the
/// question was asked at, and has to be refused as a mismatch.
async fn multi_turn(
    client: &Client,
    msg: Message,
    stale_attempt: bool,
) -> Result<Vec<String>, String> {
    let mut stream = client
        .send_streaming_message(&SendMessageRequest::new(msg))
        .await
        .map_err(|e| format!("multi turn send_streaming_message failed: {e}"))?;

    let mut asked = None;
    while let Some(event) = stream.next().await {
        let event = event.map_err(|e| format!("multi turn event error: {e}"))?;
        let (task_id, context_id, state) = match &event {
            StreamResponse::Task(t) => (&t.id, &t.context_id, &t.status.state),
            StreamResponse::StatusUpdate(u) => (&u.task_id, &u.context_id, &u.status.state),
            _ => continue,
        };
        if *state == TaskState::InputRequired {
            asked = Some((task_id.clone(), context_id.clone(), generation_of(&event)));
            break;
        }
        if state.is_terminal() {
            return Err(format!("task {task_id} finished without asking for input"));
        }
    }
    // Hang up: the task keeps asking.
    drop(stream);
    let (task_id, context_id, generation) =
        asked.ok_or_else(|| "the stream ended before the task asked for input".to_string())?;
    let generation = generation
        .ok_or_else(|| format!("task {task_id} reported no generation when it asked for input"))?;
    if generation < 2 {
        // The generation before it would be 0, which a server may read as
        // none, and accept.
        return Err(format!(
            "task {task_id} asked for input at generation {generation}, before it had changed"
        ));
    }

    let mut said = Vec::new();
    if stale_attempt {
        match client
            .send_message(&answer(&task_id, &context_id, generation - 1))
            .await
        {
            Err(e) if e.code == error_code::TASK_GENERATION_MISMATCH => {
                said.push(GENERATION_MISMATCH_OK.to_string());
            }
            Err(e) => {
                return Err(format!(
                    "an answer at an outdated generation was refused, but not as a generation mismatch: {e}"
                ));
            }
            Ok(_) => {
                return Err("an answer at an outdated generation was accepted".to_string());
            }
        }
    }
    let finished = client
        .send_message(&answer(&task_id, &context_id, generation))
        .await
        .map_err(|e| format!("multi turn answer failed: {e}"))?;
    let mut texts = text_from_response(finished);
    texts.append(&mut said);
    Ok(texts)
}

/// A request on a live exchange that sends `text` to the task.
fn live_request(text: &str, task_id: &str) -> StreamRequest {
    let message = Message::new(Role::User, vec![Part::text(text)]).with_task_id(task_id);
    StreamRequest::new(StreamRequestPayload::Request(SendMessageRequest::new(
        message,
    )))
}

/// Opens a live exchange with the message, sends the follow-ups on it, and
/// reads it until the reply and an answer to every request have arrived,
/// then cancels the task. Says the reply, then each answer, and
/// `stream-error:<code>` for a request that was refused.
async fn live_message(
    client: &Client,
    msg: Message,
    live: &LiveMessageBehavior,
) -> Result<Vec<String>, String> {
    let follow_ups = usize::try_from(live.follow_ups).unwrap_or(0);
    let refusals_wanted = usize::from(live.foreign_task_request);

    let opening = StreamRequest::new(StreamRequestPayload::Request(SendMessageRequest::new(msg)));
    let mut session = client
        .send_live_message(&opening)
        .await
        .map_err(|e| format!("send_live_message failed: {e}"))?;

    let exchange = async {
        let mut task_id: Option<String> = None;
        let (mut reply, mut answers) = (None, Vec::new());
        let (mut echoes, mut refusals) = (0, 0);
        while let Some(event) = session.next().await {
            let event = event.map_err(|e| format!("live exchange event error: {e}"))?;
            let Some(id) = &task_id else {
                // The downlink opens with the task, which the requests after the first name.
                let StreamResponse::Task(task) = &event else {
                    return Err(not_opened(&event));
                };
                for n in 1..=follow_ups {
                    let request = live_request(&format!("follow-up {n}"), &task.id);
                    session
                        .send(request)
                        .await
                        .map_err(|e| format!("live request failed: {e}"))?;
                }
                if live.foreign_task_request {
                    let request = live_request("for another task", FOREIGN_TASK);
                    session
                        .send(request)
                        .await
                        .map_err(|e| format!("live request failed: {e}"))?;
                }
                task_id = Some(task.id.clone());
                continue;
            };
            if let StreamResponse::Error(error) = &event {
                answers.push(format!("{STREAM_ERROR}:{}", error.code));
                refusals += 1;
            }
            let ended =
                matches!(&event, StreamResponse::StatusUpdate(u) if u.status.state.is_terminal());
            for text in text_from_stream_response(event) {
                if let Some(said) = text.strip_suffix(TASK_FINISHED) {
                    reply = Some(said.strip_suffix('\n').unwrap_or(said).to_string());
                } else if text.starts_with(&format!("{LIVE_ECHO}:")) {
                    answers.push(text);
                    echoes += 1;
                }
            }
            if ended {
                break;
            }
            if let Some(reply) = &reply {
                if echoes >= follow_ups && refusals >= refusals_wanted {
                    client
                        .cancel_task(&CancelTaskRequest::new(id.clone()))
                        .await
                        .map_err(|e| format!("cancel_task failed: {e}"))?;
                    return Ok(std::iter::once(reply.clone()).chain(answers).collect());
                }
            }
        }
        Err(format!(
            "the live exchange ended before the reply and {follow_ups} answers had arrived; it had {answers:?}"
        ))
    };
    timeout(LIMIT, exchange)
        .await
        .map_err(|_| format!("the live exchange did not finish within {LIMIT:?}"))?
}

fn text_from_response(resp: SendMessageResponse) -> Vec<String> {
    match resp {
        SendMessageResponse::Task(t) => t
            .status
            .message
            .map_or_else(Vec::new, |m| text_from_message(&m)),
        SendMessageResponse::Message(m) => text_from_message(&m),
        _ => Vec::new(),
    }
}

fn text_from_stream_response(resp: StreamResponse) -> Vec<String> {
    match resp {
        StreamResponse::Task(t) => t
            .status
            .message
            .map_or_else(Vec::new, |m| text_from_message(&m)),
        StreamResponse::StatusUpdate(u) => u
            .status
            .message
            .map_or_else(Vec::new, |m| text_from_message(&m)),
        StreamResponse::Message(m) => text_from_message(&m),
        _ => Vec::new(),
    }
}

fn task_id_from_stream_response(resp: &StreamResponse) -> Option<String> {
    match resp {
        StreamResponse::Task(t) => Some(t.id.clone()),
        StreamResponse::StatusUpdate(u) => Some(u.task_id.clone()),
        _ => None,
    }
}

fn text_from_task(task: &Task) -> Vec<String> {
    let mut out = Vec::new();

    if let Some(msg) = &task.status.message {
        out.extend(text_from_message(msg));
    }

    if let Some(history) = &task.history {
        for msg in history {
            out.extend(text_from_message(msg));
        }
    }

    out
}

fn text_from_message(m: &Message) -> Vec<String> {
    m.parts
        .iter()
        .filter_map(Part::as_text)
        .map(str::to_string)
        .collect()
}
