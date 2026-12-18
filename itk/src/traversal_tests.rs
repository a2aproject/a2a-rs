// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! The agent carrying out the A2A 1.1 fields of an instruction, end to end:
//! real agents on real sockets, called as the a2a-itk harness calls them. Each
//! test walks a driver -> A -> B traversal, so every behavior is made once by
//! the calling agent and answered once by the called one.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use a2a::*;
use a2a_client::A2AClientFactory;
use a2a_grpc::GrpcTransportFactory;
use a2a_server::executor::default_admission;
use a2a_server::{
    Admission, AgentExecutor, CallContext, Delivery, ExecutorContext, InputView, RequestHandler,
};
use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::executor::ItkExecutor;
use crate::instruction::wrap_instruction;
use crate::itk_proto::{
    CallAgent, Instruction, LiveMessageBehavior, LongPollBehavior, MultiTurnBehavior,
    PushNotificationBehavior, ResubscribeBehavior, ReturnResponse, SendMessageBehavior,
    SeriesOfSteps, UserArtifactsBehavior, call_agent::Behavior, instruction::Step,
};
use crate::{ItkHandler, build_agent_card, caller, serve};

const TRANSPORTS: [&str; 3] = ["jsonrpc", "http_json", "grpc"];

// ---------------------------------------------------------------------------
// A real agent that remembers what it was asked
// ---------------------------------------------------------------------------

/// A request the agent was sent, with the A2A version it came at.
#[derive(Debug, Clone)]
enum Seen {
    Send(A2AVersion, SendMessageRequest),
    Stream(A2AVersion, SendMessageRequest),
    Live(A2AVersion, StreamRequest),
    Get(A2AVersion, GetTaskRequest),
    Subscribe(A2AVersion, SubscribeToTaskRequest),
}

type Log = Arc<Mutex<Vec<Seen>>>;

/// The agent's handler, which writes down what each request carried before it
/// goes on to the agent: the requests are the same on every binding by here.
struct Recorded {
    inner: ItkHandler,
    log: Log,
}

impl Recorded {
    fn note(&self, seen: Seen) {
        self.log.lock().unwrap().push(seen);
    }
}

#[async_trait]
impl RequestHandler for Recorded {
    fn supported_versions(&self) -> &[A2AVersion] {
        self.inner.supported_versions()
    }

    async fn send_message(
        &self,
        ctx: &CallContext,
        req: SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError> {
        self.note(Seen::Send(ctx.version, req.clone()));
        self.inner.send_message(ctx, req).await
    }

    async fn send_streaming_message(
        &self,
        ctx: &CallContext,
        req: SendMessageRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.note(Seen::Stream(ctx.version, req.clone()));
        self.inner.send_streaming_message(ctx, req).await
    }

    async fn send_live(
        &self,
        ctx: &CallContext,
        uplink: BoxStream<'static, Result<StreamRequest, A2AError>>,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        let (log, version) = (self.log.clone(), ctx.version);
        let uplink = uplink
            .inspect(move |request| {
                if let Ok(request) = request {
                    log.lock()
                        .unwrap()
                        .push(Seen::Live(version, request.clone()));
                }
            })
            .boxed();
        self.inner.send_live(ctx, uplink).await
    }

    async fn open_live(
        &self,
        ctx: &CallContext,
        first: StreamRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.note(Seen::Live(ctx.version, first.clone()));
        self.inner.open_live(ctx, first).await
    }

    async fn get_task(&self, ctx: &CallContext, req: GetTaskRequest) -> Result<Task, A2AError> {
        self.note(Seen::Get(ctx.version, req.clone()));
        self.inner.get_task(ctx, req).await
    }

    async fn list_tasks(
        &self,
        ctx: &CallContext,
        req: ListTasksRequest,
    ) -> Result<ListTasksResponse, A2AError> {
        self.inner.list_tasks(ctx, req).await
    }

    async fn cancel_task(
        &self,
        ctx: &CallContext,
        req: CancelTaskRequest,
    ) -> Result<Task, A2AError> {
        self.inner.cancel_task(ctx, req).await
    }

    async fn subscribe_to_task(
        &self,
        ctx: &CallContext,
        req: SubscribeToTaskRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.note(Seen::Subscribe(ctx.version, req.clone()));
        self.inner.subscribe_to_task(ctx, req).await
    }

    async fn create_push_config(
        &self,
        ctx: &CallContext,
        req: TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        self.inner.create_push_config(ctx, req).await
    }

    async fn get_push_config(
        &self,
        ctx: &CallContext,
        req: GetTaskPushNotificationConfigRequest,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        self.inner.get_push_config(ctx, req).await
    }

    async fn list_push_configs(
        &self,
        ctx: &CallContext,
        req: ListTaskPushNotificationConfigsRequest,
    ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError> {
        self.inner.list_push_configs(ctx, req).await
    }

    async fn delete_push_config(
        &self,
        ctx: &CallContext,
        req: DeleteTaskPushNotificationConfigRequest,
    ) -> Result<(), A2AError> {
        self.inner.delete_push_config(ctx, req).await
    }

    async fn get_extended_agent_card(
        &self,
        ctx: &CallContext,
        req: GetExtendedAgentCardRequest,
    ) -> Result<AgentCard, A2AError> {
        self.inner.get_extended_agent_card(ctx, req).await
    }
}

/// An agent as `main` serves it, on ports the system picked.
struct Agent {
    card_uri: String,
    log: Log,
    servers: (JoinHandle<()>, JoinHandle<()>),
}

impl Agent {
    async fn start() -> Agent {
        let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let grpc = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let card = build_agent_card(
            http.local_addr().unwrap().port(),
            grpc.local_addr().unwrap().port(),
        );
        let log = Log::default();
        let handler = Arc::new(Recorded {
            inner: ItkHandler::new(card.clone()),
            log: log.clone(),
        });
        let card_uri = format!("http://{}", http.local_addr().unwrap());
        let servers = serve(handler, card, http, grpc);
        Agent {
            card_uri,
            log,
            servers,
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.log.lock().unwrap().clone()
    }

    /// A client of the agent at `version`, over JSON-RPC.
    async fn client(
        &self,
        version: A2AVersion,
    ) -> a2a_client::client::A2AClient<Box<dyn a2a_client::Transport>> {
        let card = a2a_client::agent_card::AgentCardResolver::new(None)
            .resolve(&self.card_uri)
            .await
            .unwrap();
        A2AClientFactory::builder()
            .register(Arc::new(GrpcTransportFactory::new()))
            .preferred_bindings(vec![TRANSPORT_PROTOCOL_JSONRPC.to_string()])
            .minimum_version(version)
            .maximum_version(version)
            .build()
            .create_from_card(&card)
            .await
            .unwrap()
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.servers.0.abort();
        self.servers.1.abort();
    }
}

// ---------------------------------------------------------------------------
// Instructions, built as the harness builds them
// ---------------------------------------------------------------------------

fn reply(text: &str) -> Instruction {
    Instruction {
        step: Some(Step::ReturnResponse(ReturnResponse {
            response: text.to_string(),
            ..Default::default()
        })),
    }
}

/// A reply that also says the A2A version it was called at.
fn served(text: &str) -> Instruction {
    reply_with(text, |reply| reply.report_protocol_version = true)
}

fn reply_with(text: &str, set: impl FnOnce(&mut ReturnResponse)) -> Instruction {
    let mut instruction = reply(text);
    if let Some(Step::ReturnResponse(response)) = &mut instruction.step {
        set(response);
    }
    instruction
}

fn series(instructions: Vec<Instruction>) -> Instruction {
    Instruction {
        step: Some(Step::Steps(SeriesOfSteps {
            instructions,
            response_generator: 1,
        })),
    }
}

/// What a step that calls `callee` over `transport` needs to say.
struct Call<'a> {
    callee: &'a Agent,
    transport: &'a str,
    version: &'a str,
    streaming: bool,
    behavior: Option<Behavior>,
}

impl<'a> Call<'a> {
    fn new(callee: &'a Agent, transport: &'a str) -> Self {
        Call {
            callee,
            transport,
            version: "",
            streaming: false,
            behavior: None,
        }
    }

    fn at(mut self, version: &'a str) -> Self {
        self.version = version;
        self
    }

    fn streaming(mut self) -> Self {
        self.streaming = true;
        self
    }

    fn doing(mut self, behavior: Behavior) -> Self {
        self.behavior = Some(behavior);
        self
    }

    /// The call, which makes `inner` the callee's instruction.
    fn with(self, inner: Instruction) -> CallAgent {
        CallAgent {
            transport: self.transport.to_string(),
            agent_card_uri: self.callee.card_uri.clone(),
            instruction: Some(Box::new(inner)),
            streaming: self.streaming,
            behavior: self.behavior,
            protocol_version: self.version.to_string(),
        }
    }

    /// An instruction for the caller: a trace line, which it says as the
    /// harness has each agent say one, and the call.
    fn hop(self, trace: &str, inner: Instruction) -> Instruction {
        series(vec![
            served(trace),
            Instruction {
                step: Some(Step::CallAgent(Box::new(self.with(inner)))),
            },
        ])
    }
}

/// The call the harness makes to the first agent: its instruction, over
/// `transport`, at `version`. What the agent says, a line at a time.
async fn drive(
    agent: &Agent,
    transport: &str,
    version: &str,
    instruction: Instruction,
) -> Result<String, String> {
    let call = Call::new(agent, transport).at(version).with(instruction);
    let said = caller::call_agent(&call).await?;
    Ok(said.join("\n"))
}

/// Fails the test, naming what the agents said, unless it has every token.
#[track_caller]
fn assert_says(said: &str, tokens: &[&str]) {
    let missing: Vec<_> = tokens.iter().filter(|t| !said.contains(**t)).collect();
    assert!(missing.is_empty(), "missing {missing:?} in {said:?}");
}

// ---------------------------------------------------------------------------
// ReturnResponse.report_protocol_version, CallAgent.protocol_version
// ---------------------------------------------------------------------------

/// The version an agent reports is the one of the request it answers, on
/// every binding, whatever it speaks itself.
#[tokio::test]
async fn an_agent_says_the_version_it_is_called_at() {
    let a = Agent::start().await;
    for transport in TRANSPORTS {
        for version in ["1.0", "1.1"] {
            let said = drive(&a, transport, version, served("hello"))
                .await
                .unwrap();
            assert_eq!(said, format!("hello served:{version}"), "{transport}");
        }
        // Only an agent that is asked says it.
        let said = drive(&a, transport, "1.1", reply("hello")).await.unwrap();
        assert_eq!(said, "hello", "{transport}");
    }
}

/// A step that names a version makes its call at that version, over the
/// interface of the card that lists it, and so the called agent is called at
/// it: whichever the two versions of the hops are, each agent says its own.
#[tokio::test]
async fn a_step_calls_at_the_version_it_names() {
    let (a, b) = (Agent::start().await, Agent::start().await);
    for transport in TRANSPORTS {
        for (entry, hop) in [
            ("1.1", "1.1"),
            ("1.1", "1.0"),
            ("1.0", "1.1"),
            ("1.0", "1.0"),
        ] {
            let step = Call::new(&b, transport).at(hop).hop("a", served("b"));
            let said = drive(&a, transport, entry, step).await.unwrap();
            assert_eq!(
                said,
                format!("a served:{entry}\nb served:{hop}"),
                "{transport} entry {entry} hop {hop}"
            );
        }
    }
    let at: Vec<_> = b
        .seen()
        .into_iter()
        .filter_map(|seen| match seen {
            Seen::Send(version, _) => Some(version),
            _ => None,
        })
        .collect();
    assert!(
        at.contains(&A2AVersion::V1_0) && at.contains(&A2AVersion::V1_1),
        "{at:?}"
    );
}

/// A step that names no version calls at the one the SDK negotiates, the
/// newest the card lists.
#[tokio::test]
async fn a_step_that_names_no_version_calls_at_the_newest() {
    let (a, b) = (Agent::start().await, Agent::start().await);
    for transport in TRANSPORTS {
        let step = Call::new(&b, transport).hop("a", served("b"));
        let said = drive(&a, transport, "", step).await.unwrap();
        assert_eq!(said, "a served:1.1\nb served:1.1", "{transport}");
    }
}

/// A step fails when it names a version that this agent does not speak.
#[tokio::test]
async fn a_step_fails_for_a_version_it_cannot_make_the_call_at() {
    let (a, b) = (Agent::start().await, Agent::start().await);
    for version in ["0.3", "1.2", "2.0"] {
        let step = Call::new(&b, "jsonrpc").at(version).hop("a", reply("b"));
        let error = drive(&a, "jsonrpc", "1.1", step).await.unwrap_err();
        assert!(
            error.contains(&format!("does not speak A2A {version}")),
            "{error}"
        );
    }
}

fn card_of(interfaces: &[(&str, &str, &str)]) -> AgentCard {
    let interfaces = interfaces
        .iter()
        .map(|(url, binding, version)| {
            AgentInterface::new(*url, *binding).with_protocol_version(*version)
        })
        .collect();
    AgentCard::new("a", "a", "1").with_supported_interfaces(interfaces)
}

/// The card is narrowed to the transport and version of the step, and the
/// call fails when nothing is left, rather than go out on another.
#[test]
fn the_interface_is_the_one_for_the_transport_and_the_version() {
    let card = card_of(&[
        ("http://a/rpc", TRANSPORT_PROTOCOL_JSONRPC, "1.0"),
        ("http://a/rpc", TRANSPORT_PROTOCOL_JSONRPC, "1.1"),
        ("http://a/rest", TRANSPORT_PROTOCOL_HTTP_JSON, "1.0"),
        ("http://a:1", TRANSPORT_PROTOCOL_GRPC, "1.1"),
    ]);
    let listed = |transport, version| {
        caller::interfaces_for(&card, transport, version)
            .map(|card| {
                card.supported_interfaces
                    .iter()
                    .map(|i| (i.protocol_binding.clone(), i.protocol_version.clone()))
                    .collect::<Vec<_>>()
            })
            .map_err(|error| error.to_string())
    };
    let jsonrpc = |version: &str| (TRANSPORT_PROTOCOL_JSONRPC.to_string(), version.to_string());

    assert_eq!(
        listed("jsonrpc", None),
        Ok(vec![jsonrpc("1.0"), jsonrpc("1.1")])
    );
    assert_eq!(
        listed("jsonrpc", Some(A2AVersion::V1_1)),
        Ok(vec![jsonrpc("1.1")])
    );
    assert_eq!(
        listed("jsonrpc", Some(A2AVersion::V1_0)),
        Ok(vec![jsonrpc("1.0")])
    );
    assert_eq!(
        listed("grpc", None),
        Ok(vec![(
            TRANSPORT_PROTOCOL_GRPC.to_string(),
            "1.1".to_string()
        )])
    );
    assert!(
        listed("grpc", Some(A2AVersion::V1_0))
            .unwrap_err()
            .contains("at A2A 1.0")
    );
    assert!(
        listed("http_json", Some(A2AVersion::V1_1))
            .unwrap_err()
            .contains("at A2A 1.1")
    );
    let only_jsonrpc = card_of(&[("http://a/rpc", TRANSPORT_PROTOCOL_JSONRPC, "1.1")]);
    assert!(caller::interfaces_for(&only_jsonrpc, "grpc", None).is_err());

    // A transport the agent does not know is refused, not sent over JSON-RPC;
    // one that is left out is the default.
    assert!(
        listed("carrier-pigeon", None)
            .unwrap_err()
            .contains("transport")
    );
    assert!(listed("http-json", None).unwrap_err().contains("transport"));
    assert_eq!(listed("", None), listed("jsonrpc", None));
    assert_eq!(listed("HTTP+JSON", None), listed("http_json", None));
}

/// A refused opening names why, so a scenario that fails says what the callee
/// declined.
#[test]
fn a_refused_opening_of_a_live_exchange_says_what_was_refused() {
    let refused = StreamError::new("INVALID_ARGUMENT").with_message("not an instruction");
    let said = caller::not_opened(&StreamResponse::Error(refused));
    assert!(
        said.contains("INVALID_ARGUMENT") && said.contains("not an instruction"),
        "{said}"
    );
    let task = Task::new("t", "c", TaskStatus::new(TaskState::Working));
    let said = caller::not_opened(&StreamResponse::Task(task));
    assert!(said.contains("did not open"), "{said}");
}

// ---------------------------------------------------------------------------
// PushNotificationBehavior.protocol_version
// ---------------------------------------------------------------------------

#[test]
fn a_push_config_names_a_version_only_when_the_step_does() {
    let step = |version: &str| PushNotificationBehavior {
        url: "http://receiver".to_string(),
        protocol_version: version.to_string(),
    };
    let named = caller::push_config(&step("1.1"));
    assert_eq!(named.protocol_version.as_deref(), Some("1.1"));
    assert_eq!(named.url, "http://receiver/notifications");
    assert_eq!(named.token.as_deref(), Some("itk-token"));
    assert_eq!(caller::push_config(&step("")).protocol_version, None);
}

/// A tiny webhook receiver: what it was sent, as text.
async fn receiver() -> (String, Arc<Mutex<Vec<String>>>) {
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    let app = axum::Router::new().route(
        "/notifications",
        axum::routing::post(move |body: String| {
            let sink = sink.clone();
            async move {
                sink.lock().unwrap().push(body);
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, received)
}

/// The callee registers the config the step asks for, and pushes its task's
/// updates to it, at the version the step names.
#[tokio::test]
async fn a_push_notification_names_the_version_of_the_step() {
    let (a, b) = (Agent::start().await, Agent::start().await);
    let (url, received) = receiver().await;
    for transport in TRANSPORTS {
        for (version, named) in [("1.1", Some("1.1")), ("1.0", None)] {
            let behavior = Behavior::PushNotification(PushNotificationBehavior {
                url: url.clone(),
                // As the harness sets it: only on a call made at 1.1 or later.
                protocol_version: named.unwrap_or_default().to_string(),
            });
            let step = Call::new(&b, transport).at(version).doing(behavior);
            let step = step.hop("a", served(&format!("pushed:{transport}:{version}")));
            let said = drive(&a, transport, "1.1", step).await.unwrap();
            assert_says(
                &said,
                &[&format!("pushed:{transport}:{version} served:{version}")],
            );

            let config = b.seen().into_iter().rev().find_map(|seen| match seen {
                Seen::Send(v, req) if v.as_str() == version => {
                    req.configuration?.task_push_notification_config
                }
                _ => None,
            });
            let config = config.unwrap_or_else(|| panic!("{transport} {version}: no config"));
            assert_eq!(
                config.protocol_version.as_deref(),
                named,
                "{transport} {version}"
            );
        }
    }
    let received = received.lock().unwrap().join("\n");
    assert_says(
        &received,
        &[
            "pushed:grpc:1.1 served:1.1",
            "pushed:jsonrpc:1.0 served:1.0",
        ],
    );
}

// ---------------------------------------------------------------------------
// ResubscribeBehavior.from_last_seen_generation
// ---------------------------------------------------------------------------

/// The second subscription names the last generation of the first stream when
/// the step says so, and the reply is read from either kind of stream.
#[tokio::test]
async fn a_resubscribe_resumes_from_the_last_generation_seen() {
    let (a, b) = (Agent::start().await, Agent::start().await);
    for transport in TRANSPORTS {
        for resume in [true, false] {
            let behavior = Behavior::Resubscribe(ResubscribeBehavior {
                from_last_seen_generation: resume,
            });
            let held = reply_with(&format!("held:{transport}:{resume}"), |r| {
                r.hold_task = true;
                r.report_protocol_version = true;
            });
            let step = Call::new(&b, transport)
                .at("1.1")
                .streaming()
                .doing(behavior);
            let said = drive(&a, transport, "1.1", step.hop("a", held))
                .await
                .unwrap();
            assert_says(
                &said,
                &[
                    "a served:1.1",
                    &format!("held:{transport}:{resume} served:1.1"),
                ],
            );
            assert!(!said.contains("task-finished"), "{said:?}");

            let asked = b.seen().into_iter().rev().find_map(|seen| match seen {
                Seen::Subscribe(_, req) => Some(req),
                _ => None,
            });
            let asked = asked.unwrap_or_else(|| panic!("{transport}: no subscription"));
            if resume {
                assert!(
                    asked.last_seen_generation.is_some_and(|g| g > 0),
                    "{transport}: {asked:?}"
                );
            } else {
                assert_eq!(asked.last_seen_generation, None, "{transport}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// UserArtifactsBehavior
// ---------------------------------------------------------------------------

/// The artifact travels with the message that creates the task, as one text
/// part with no generation; the callee keeps it and says it received it.
#[tokio::test]
async fn a_user_artifact_is_sent_with_the_instruction_and_acknowledged() {
    let (a, b) = (Agent::start().await, Agent::start().await);
    for transport in TRANSPORTS {
        for streaming in [false, true] {
            let behavior = Behavior::UserArtifacts(UserArtifactsBehavior {
                text: format!("a->b/{transport}/{streaming}"),
            });
            let mut step = Call::new(&b, transport).at("1.1").doing(behavior);
            step.streaming = streaming;
            let said = drive(&a, transport, "1.1", step.hop("a", served("b")))
                .await
                .unwrap();
            let received = format!("artifact-received:a->b/{transport}/{streaming}");
            assert_says(&said, &["a served:1.1", "b served:1.1", &received]);
            // On a line of its own, after what the instruction made it say.
            let lines: Vec<_> = said.lines().collect();
            assert_eq!(lines.last(), Some(&received.as_str()), "{said:?}");
        }
    }

    let sent: Vec<_> = b
        .seen()
        .into_iter()
        .filter_map(|seen| match seen {
            Seen::Send(_, req) | Seen::Stream(_, req) => req.artifact_updates,
            _ => None,
        })
        .collect();
    assert_eq!(sent.len(), 6);
    for updates in sent {
        let [update] = updates.as_slice() else {
            panic!("{updates:?}")
        };
        assert_eq!(update.generation, None);
        assert!(update.task_id.is_empty());
        assert!(!update.artifact.artifact_id.is_empty());
        let [part] = update.artifact.parts.as_slice() else {
            panic!("{update:?}")
        };
        assert!(
            part.as_text().is_some_and(|text| text.starts_with("a->b/")),
            "{part:?}"
        );
    }

    // Stored, as the agent card promises.
    let mut list = ListTasksRequest::default();
    list.include_artifacts = Some(true);
    let tasks = b
        .client(A2AVersion::V1_1)
        .await
        .list_tasks(&list)
        .await
        .unwrap()
        .tasks;
    assert_eq!(tasks.len(), 6);
    for task in &tasks {
        let artifacts = task.artifacts.as_deref().unwrap_or_default();
        let [artifact] = artifacts else {
            panic!("{task:?}")
        };
        assert_eq!(artifact.role, Some(Role::User), "written by the client");
    }
}

/// An agent that relays a reply keeps every acknowledgement in it.
#[tokio::test]
async fn a_relayed_reply_keeps_every_acknowledgement() {
    let (a, b, c) = (
        Agent::start().await,
        Agent::start().await,
        Agent::start().await,
    );
    let artifact = |text: &str| {
        Behavior::UserArtifacts(UserArtifactsBehavior {
            text: text.to_string(),
        })
    };
    let b_to_c = Call::new(&c, "jsonrpc")
        .at("1.1")
        .doing(artifact("b->c"))
        .hop("b", served("c"));
    let a_to_b = Call::new(&b, "grpc")
        .at("1.1")
        .doing(artifact("a->b"))
        .hop("a", b_to_c);
    let said = drive(&a, "jsonrpc", "1.1", a_to_b).await.unwrap();
    assert_says(
        &said,
        &[
            "artifact-received:a->b",
            "artifact-received:b->c",
            "c served:1.1",
        ],
    );
}

/// A call made at 1.0 cannot send an artifact: it is refused and not sent as
/// a plain message.
#[tokio::test]
async fn a_user_artifact_is_refused_in_a_call_at_1_0() {
    let (a, b) = (Agent::start().await, Agent::start().await);
    let behavior = Behavior::UserArtifacts(UserArtifactsBehavior {
        text: "x".to_string(),
    });
    let step = Call::new(&b, "jsonrpc").at("1.0").doing(behavior);
    let error = drive(&a, "jsonrpc", "1.1", step.hop("a", reply("b")))
        .await
        .unwrap_err();
    assert!(error.contains("send_message failed"), "{error}");
    assert!(b.seen().is_empty());
}

// ---------------------------------------------------------------------------
// LongPollBehavior, ReturnResponse.hold_ms
// ---------------------------------------------------------------------------

/// The call sends with `returnImmediately` and reads the task with `GetTask`
/// at the last generation it saw, until the callee, which holds its task in
/// WORKING for `hold_ms`, completes it.
#[tokio::test]
async fn a_long_poll_waits_for_the_task_at_its_generation() {
    let (a, b) = (Agent::start().await, Agent::start().await);
    for transport in TRANSPORTS {
        b.log.lock().unwrap().clear();
        let held = reply_with("polled", |r| {
            r.hold_ms = 400;
            r.report_protocol_version = true;
        });
        let step = Call::new(&b, transport)
            .at("1.1")
            .doing(Behavior::LongPoll(LongPollBehavior {}));
        let started = Instant::now();
        let said = drive(&a, transport, "1.1", step.hop("a", held))
            .await
            .unwrap();
        assert!(
            started.elapsed() >= Duration::from_millis(400),
            "{transport}"
        );
        assert_says(&said, &["a served:1.1", "polled served:1.1"]);
        let generation = said
            .lines()
            .find_map(|line| line.strip_prefix("long-poll:"))
            .unwrap_or_else(|| panic!("{transport}: {said:?}"));
        assert!(
            generation.parse::<i64>().unwrap() >= 3,
            "{transport}: {said:?}"
        );

        let seen = b.seen();
        let returned_immediately = seen.iter().any(|seen| matches!(
            seen,
            Seen::Send(_, req) if req.configuration.as_ref().and_then(|c| c.return_immediately) == Some(true)
        ));
        assert!(returned_immediately, "{transport}: {seen:?}");
        let polls: Vec<_> = seen
            .iter()
            .filter_map(|seen| match seen {
                Seen::Get(version, req) => Some((*version, req.current_generation)),
                _ => None,
            })
            .collect();
        assert!(!polls.is_empty(), "{transport}");
        assert!(
            polls
                .iter()
                .all(|(v, g)| *v == A2AVersion::V1_1 && g.is_some_and(|g| g > 0)),
            "{transport}: {polls:?}"
        );
        // Held on the server, so a handful of reads and not a busy loop.
        assert!(polls.len() <= 6, "{transport}: {polls:?}");
    }
}

/// `hold_ms` keeps the task in WORKING with nothing to say, then completes
/// it with the reply. `hold_task` overrides it.
#[tokio::test]
async fn a_task_works_for_hold_ms_before_it_completes() {
    let b = Agent::start().await;
    let client = b.client(A2AVersion::V1_1).await;
    let events_of = |instruction: Instruction| {
        let client = &client;
        async move {
            let message = wrap_instruction(&instruction).unwrap();
            let mut stream = client
                .send_streaming_message(&SendMessageRequest::new(message))
                .await
                .unwrap();
            let mut events = Vec::new();
            while let Some(event) = stream.next().await {
                events.push((Instant::now(), event.unwrap()));
            }
            events
        }
    };
    let states = |events: &[(Instant, StreamResponse)]| -> Vec<(TaskState, Option<String>)> {
        events
            .iter()
            .filter_map(|(_, event)| match event {
                StreamResponse::StatusUpdate(update) => Some((
                    update.status.state.clone(),
                    update
                        .status
                        .message
                        .as_ref()
                        .and_then(|m| m.text())
                        .map(str::to_string),
                )),
                _ => None,
            })
            .collect()
    };

    let events = events_of(reply_with("done", |r| r.hold_ms = 300)).await;
    let states_of = states(&events);
    assert_eq!(
        states_of.last(),
        Some(&(TaskState::Completed, Some("done".to_string()))),
        "{states_of:?}"
    );
    let working = events.iter().position(|(_, event)| matches!(
        event,
        StreamResponse::StatusUpdate(u) if u.status.state == TaskState::Working && u.status.message.is_none()
    ));
    let working = working.unwrap_or_else(|| panic!("{states_of:?}"));
    let held = events.last().unwrap().0 - events[working].0;
    // Receipt times, so with room for a late event.
    assert!(held >= Duration::from_millis(200), "{held:?}");

    // The largest of the agent's own replies counts.
    let timed = series(vec![
        reply_with("a", |r| r.hold_ms = 100),
        reply_with("b", |r| r.hold_ms = 350),
    ]);
    let events = events_of(timed).await;
    let held = events.last().unwrap().0 - events[0].0;
    assert!(held >= Duration::from_millis(250), "{held:?}");

    // No hold: it completes with the reply. How long that takes is the
    // runner's, so nothing here waits on a clock.
    let events = events_of(reply("quick")).await;
    let states_of = states(&events);
    assert_eq!(
        states_of.last(),
        Some(&(TaskState::Completed, Some("quick".to_string()))),
        "{states_of:?}"
    );
}

// ---------------------------------------------------------------------------
// MultiTurnBehavior, ReturnResponse.await_input
// ---------------------------------------------------------------------------

/// The callee asks for input before it carries out the instruction, and the
/// call answers at the generation of the question, after an answer at the
/// one before it that has to be refused.
#[tokio::test]
async fn a_multi_turn_call_answers_the_question_at_its_generation() {
    let (a, b) = (Agent::start().await, Agent::start().await);
    for transport in TRANSPORTS {
        for stale in [true, false] {
            b.log.lock().unwrap().clear();
            let asked = reply_with("answered", |r| {
                r.await_input = true;
                r.report_protocol_version = true;
            });
            let behavior = Behavior::MultiTurn(MultiTurnBehavior {
                stale_attempt: stale,
            });
            let step = Call::new(&b, transport)
                .at("1.1")
                .streaming()
                .doing(behavior);
            let said = drive(&a, transport, "1.1", step.hop("a", asked))
                .await
                .unwrap();
            assert_says(&said, &["a served:1.1", "answered served:1.1"]);
            assert_eq!(
                said.contains("generation-mismatch:ok"),
                stale,
                "{transport}: {said:?}"
            );

            let answers: Vec<_> = b
                .seen()
                .into_iter()
                .filter_map(|seen| match seen {
                    Seen::Send(_, req) => req.configuration?.if_generation_match,
                    _ => None,
                })
                .collect();
            let question = *answers.last().unwrap();
            let expected = if stale {
                vec![question - 1, question]
            } else {
                vec![question]
            };
            assert_eq!(answers, expected, "{transport}");
            assert!(question >= 2, "{transport}");
        }
    }
}

/// The callee asks for input, and keeps asking when the client stops reading.
/// The next message carries the instruction out.
#[tokio::test]
async fn a_task_that_asks_for_input_waits_and_then_carries_the_instruction_out() {
    let b = Agent::start().await;
    let client = b.client(A2AVersion::V1_1).await;
    let asked = reply_with("carried out", |r| r.await_input = true);
    let message = wrap_instruction(&asked).unwrap();
    let mut stream = client
        .send_streaming_message(&SendMessageRequest::new(message))
        .await
        .unwrap();
    let mut seen = Vec::new();
    let question = loop {
        let event = stream.next().await.expect("the stream ended").unwrap();
        if let StreamResponse::StatusUpdate(update) = &event {
            seen.push(update.status.state.clone());
            if update.status.state == TaskState::InputRequired {
                break update.clone();
            }
        }
    };
    // It changed at least once before it asked.
    assert_eq!(seen, [TaskState::Working, TaskState::InputRequired]);
    drop(stream);

    tokio::time::sleep(Duration::from_millis(300)).await;
    let task = client
        .get_task(&GetTaskRequest::new(&question.task_id))
        .await
        .unwrap();
    assert_eq!(task.status.state, TaskState::InputRequired);
    assert_eq!(task.generation, question.generation);

    let answer = Message::new(Role::User, vec![Part::text("here is the input")])
        .with_task_id(&question.task_id);
    let request = SendMessageRequest::new(answer);
    let SendMessageResponse::Task(done) = client.send_message(&request).await.unwrap() else {
        panic!("not a task");
    };
    assert_eq!(done.status.state, TaskState::Completed);
    assert_eq!(
        done.status.message.as_ref().and_then(|m| m.text()),
        Some("carried out")
    );
}

// ---------------------------------------------------------------------------
// LiveMessageBehavior
// ---------------------------------------------------------------------------

fn live(follow_ups: i32, foreign_task_request: bool) -> Behavior {
    Behavior::LiveMessage(LiveMessageBehavior {
        follow_ups,
        foreign_task_request,
    })
}

/// The call opens a live exchange, sends two more messages and, over gRPC,
/// one for another task; the callee answers the n-th with `live-echo:<n>`
/// and refuses the one for another task, and the call cancels the task.
#[tokio::test]
async fn a_live_message_exchange_is_answered_message_by_message() {
    let (a, b) = (Agent::start().await, Agent::start().await);
    for transport in TRANSPORTS {
        let foreign = transport == "grpc";
        let held = reply_with("live", |r| {
            r.hold_task = true;
            r.report_protocol_version = true;
        });
        let step = Call::new(&b, transport).at("1.1").doing(live(2, foreign));
        let said = drive(&a, transport, "1.1", step.hop("a", held))
            .await
            .unwrap();
        let lines: Vec<_> = said.lines().collect();
        assert_eq!(
            &lines[..2],
            ["a served:1.1", "live served:1.1"],
            "{transport}: {said:?}"
        );
        let mut answers = lines[2..].to_vec();
        if foreign {
            let refused = answers.iter().position(|l| l.starts_with("stream-error:"));
            assert_eq!(
                answers.remove(refused.unwrap()),
                "stream-error:INVALID_ARGUMENT"
            );
        }
        assert_eq!(
            answers,
            ["live-echo:1", "live-echo:2"],
            "{transport}: {said:?}"
        );
        assert!(!said.contains("task-finished"), "{said:?}");

        // The messages were sent on the exchange, which on JSON-RPC and REST
        // is a `SendMessage` of each that returns at once, and it ended by
        // cancel.
        let returns_at_once = |req: &SendMessageRequest| {
            req.configuration
                .as_ref()
                .and_then(|c| c.return_immediately)
                == Some(true)
        };
        let sent: Vec<_> = b
            .seen()
            .into_iter()
            .filter_map(|seen| match seen {
                Seen::Live(version, request) => {
                    assert_eq!(version, A2AVersion::V1_1, "{transport}");
                    match request.payload {
                        StreamRequestPayload::Request(req) => {
                            req.message?.text().map(str::to_string)
                        }
                        _ => None,
                    }
                }
                Seen::Send(version, req) if returns_at_once(&req) => {
                    assert_eq!(version, A2AVersion::V1_1, "{transport}");
                    req.message?.text().map(str::to_string)
                }
                _ => None,
            })
            .collect();
        assert!(
            sent.iter().any(|text| text == "follow-up 2"),
            "{transport}: {sent:?}"
        );
        assert_eq!(
            sent.iter().any(|text| text == "for another task"),
            foreign,
            "{transport}"
        );
    }
    let tasks = b
        .client(A2AVersion::V1_1)
        .await
        .list_tasks(&ListTasksRequest::default())
        .await;
    let tasks = tasks.unwrap().tasks;
    assert_eq!(tasks.len(), 3);
    assert!(
        tasks
            .iter()
            .all(|task| task.status.state == TaskState::Canceled),
        "{tasks:?}"
    );
}

/// A message that comes while the callee still carries its instruction out is
/// answered then, not after: the callee here waits on a peer that works for a
/// while, and the answer is on the downlink before its reply.
#[tokio::test]
async fn a_message_is_answered_while_the_instruction_is_carried_out() {
    let (b, c) = (Agent::start().await, Agent::start().await);
    let slow = reply_with("slow", |r| r.hold_ms = 600);
    let to_c = Call::new(&c, "jsonrpc")
        .at("1.1")
        .doing(Behavior::LongPoll(LongPollBehavior {}))
        .with(slow);
    let waits_on_c = Instruction {
        step: Some(Step::CallAgent(Box::new(to_c))),
    };
    let held = series(vec![waits_on_c, reply_with("held", |r| r.hold_task = true)]);

    let client = b.client(A2AVersion::V1_1).await;
    let opening = SendMessageRequest::new(wrap_instruction(&held).unwrap());
    let opening = StreamRequest::new(StreamRequestPayload::Request(opening));
    let mut session = client.send_live_message(&opening).await.unwrap();
    let Some(Ok(StreamResponse::Task(task))) = session.next().await else {
        panic!("the downlink does not open with the task");
    };
    let message = Message::new(Role::User, vec![Part::text("follow-up")]).with_task_id(&task.id);
    let follow_up = SendMessageRequest::new(message);
    let follow_up = StreamRequest::new(StreamRequestPayload::Request(follow_up));
    session.send(follow_up).await.unwrap();

    let mut said = Vec::new();
    let read = async {
        while let Some(event) = session.next().await {
            if let StreamResponse::StatusUpdate(update) = event.unwrap() {
                let text = update.status.message.as_ref().and_then(|m| m.text());
                said.extend(text.map(str::to_string));
                if said
                    .last()
                    .is_some_and(|text| text.ends_with("task-finished"))
                {
                    break;
                }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), read)
        .await
        .expect("no reply");
    assert_eq!(
        said.first().map(String::as_str),
        Some("live-echo:1"),
        "{said:?}"
    );
    assert_says(said.last().unwrap(), &["slow", "held"]);
}

/// A turn that is canceled ends, whether it is held after its reply or still
/// carries its instruction out, and does not run on to the end of the hold.
#[tokio::test]
async fn a_canceled_turn_ends_at_once() {
    let ends = |mut events: BoxStream<'static, Result<StreamResponse, A2AError>>| async move {
        tokio::time::timeout(Duration::from_millis(1500), events.next())
            .await
            .expect("the turn did not end when it was canceled")
    };
    let turn = |instruction: &Instruction| {
        let mut ctx = ExecutorContext::new("t", "c");
        ctx.message = Some(wrap_instruction(instruction).unwrap());
        ctx
    };

    // Held after the reply.
    let ctx = turn(&reply_with("held", |r| r.hold_task = true));
    let cancel = ctx.cancel.clone();
    let mut events = ItkExecutor.execute(ctx);
    loop {
        let event = events.next().await.expect("no reply").unwrap();
        let text = match &event {
            StreamResponse::StatusUpdate(u) => u.status.message.as_ref().and_then(|m| m.text()),
            _ => None,
        };
        if text.is_some_and(|text| text.ends_with("task-finished")) {
            break;
        }
    }
    cancel.cancel();
    assert!(ends(events).await.is_none());

    // Waiting on a peer that works for long.
    let b = Agent::start().await;
    let slow = Call::new(&b, "jsonrpc").with(reply_with("slow", |r| r.hold_ms = 30_000));
    let waiting = Instruction {
        step: Some(Step::CallAgent(Box::new(slow))),
    };
    let ctx = turn(&waiting);
    let cancel = ctx.cancel.clone();
    let mut events = ItkExecutor.execute(ctx);
    let first = events.next().await.expect("no first event").unwrap();
    assert!(matches!(first, StreamResponse::StatusUpdate(_)));
    cancel.cancel();
    assert!(ends(events).await.is_none());
}

// ---------------------------------------------------------------------------
// Keeping 1.0 callers working
// ---------------------------------------------------------------------------

/// A traversal made at 1.0 end to end is the instruction it was before 1.1.
#[tokio::test]
async fn a_traversal_at_1_0_works_as_before() {
    let (a, b) = (Agent::start().await, Agent::start().await);
    for transport in TRANSPORTS {
        for streaming in [false, true] {
            let mut step = Call::new(&b, transport).at("1.0");
            step.streaming = streaming;
            let said = drive(&a, transport, "1.0", step.hop("a", served("b")))
                .await
                .unwrap();
            assert_eq!(
                said, "a served:1.0\nb served:1.0",
                "{transport} {streaming}"
            );
        }
        let held = reply_with("held", |r| r.hold_task = true);
        let step = Call::new(&b, transport)
            .at("1.0")
            .streaming()
            .doing(Behavior::Resubscribe(ResubscribeBehavior::default()));
        let said = drive(&a, transport, "1.0", step.hop("a", held))
            .await
            .unwrap();
        assert_says(&said, &["a served:1.0", "held"]);
    }
    // It never asked for a 1.1 field.
    for seen in b.seen() {
        match seen {
            Seen::Get(version, _) | Seen::Subscribe(version, _) => {
                assert_eq!(version, A2AVersion::V1_0)
            }
            Seen::Send(version, req) | Seen::Stream(version, req) => {
                assert_eq!(version, A2AVersion::V1_0);
                assert!(req.artifact_updates.is_none());
            }
            Seen::Live(..) => panic!("a live exchange at 1.0"),
        }
    }
    let plain = SendMessageBehavior {};
    let step = Call::new(&b, "jsonrpc").doing(Behavior::SendMessage(plain));
    let said = drive(&a, "jsonrpc", "1.0", step.hop("a", reply("b")))
        .await
        .unwrap();
    assert_says(&said, &["a served:1.0", "b"]);
}

// ---------------------------------------------------------------------------
// What a task that an instruction opened takes
// ---------------------------------------------------------------------------

fn running_task(opened_with: Message, state: TaskState) -> Task {
    let mut task = Task::new("t", "c", TaskStatus::new(state));
    task.history = Some(vec![opened_with]);
    task
}

fn accepted_live(admission: &Admission) -> bool {
    matches!(admission, Admission::Accept(Delivery::Live))
}

#[test]
fn a_message_to_a_working_instruction_task_is_taken_live() {
    let opening = wrap_instruction(&reply("x")).unwrap();
    let message = Message::new(Role::User, vec![Part::text("follow-up")]);
    let admit = |task: &Task, running: bool| {
        ItkExecutor.admit(&InputView::of_message(task, running, &message))
    };

    let working = running_task(opening.clone(), TaskState::Working);
    assert!(accepted_live(&admit(&working, true)));
    // No turn runs: the message starts one, as the default has it.
    assert!(matches!(
        admit(&working, false),
        Admission::Accept(Delivery::NextTurn)
    ));

    // A task that asks for input is answered by a turn of its own.
    let asking = running_task(opening, TaskState::InputRequired);
    assert!(!accepted_live(&admit(&asking, true)));
    assert!(matches!(admit(&asking, true), Admission::Decline(_)));

    // A task that no instruction opened is the default's.
    let plain = Message::new(Role::User, vec![Part::text("hello")]);
    let other = running_task(plain, TaskState::Working);
    let (ours, default) = (
        admit(&other, true),
        default_admission(&InputView::of_message(&other, true, &message)),
    );
    assert!(
        matches!((&ours, &default), (Admission::Decline(a), Admission::Decline(b)) if a.code == b.code)
    );

    // An artifact update alone is not a message to answer.
    let update = TaskArtifactUpdateEvent::new("t", "c", Artifact::new("x", vec![Part::text("y")]));
    let working = running_task(wrap_instruction(&reply("x")).unwrap(), TaskState::Working);
    let admission = ItkExecutor.admit(&InputView::of_artifact_update(&working, true, &update));
    assert!(!accepted_live(&admission));
}

/// An ACTS task keeps the rules its behavior sets.
#[test]
fn an_acts_task_is_admitted_as_acts_says() {
    let opening = Message::new(Role::User, vec![Part::text("tck-live-echo")]);
    let task = running_task(opening, TaskState::Working);
    let message = Message::new(Role::User, vec![Part::text("reject this")]);
    let view = InputView::of_message(&task, true, &message);
    assert!(accepted_live(&ItkExecutor.admit(&view)));
    let hold = running_task(
        Message::new(Role::User, vec![Part::text("tck-cancel")]),
        TaskState::Working,
    );
    let view = InputView::of_message(&hold, true, &message);
    assert!(matches!(ItkExecutor.admit(&view), Admission::Decline(_)));
}
