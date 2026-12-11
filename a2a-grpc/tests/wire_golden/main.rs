// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Golden corpus of the A2A 1.0 wire output on JSON-RPC, REST and gRPC.
//!
//! Each flow writes one file under `snapshots/<transport>/`: the request and
//! the server's response. JSON is pretty-printed with sorted keys. gRPC
//! messages are their encoded bytes rendered as ProtoJSON, since the binary
//! frames are not readable in a diff. Server-generated UUIDs and clock
//! readings are normalised (see `golden`).
//!
//! It lives in this crate because it is the one that depends on every server
//! transport. Rerun with `A2A_UPDATE_GOLDEN=1` to accept an intended change.

mod golden;
mod grpc;
mod http;

use std::sync::Arc;
use std::time::Duration;

use a2a::*;
use a2a_server::{
    AgentExecutor, DefaultRequestHandler, ExecutorContext, InMemoryPushConfigStore,
    InMemoryTaskStore,
};
use futures::stream::{self, BoxStream};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// Completes every task with one artifact, except "wait", which stops at
/// `INPUT_REQUIRED`. Timestamps are fixed, in the fixture year 2001. With
/// `fill_1_1`, its events carry every 1.1 field too, which a 1.0 caller must
/// not see.
struct GoldenAgent {
    fill_1_1: bool,
}

/// Sets the 1.1 fields of an event, at `generation`.
fn fill_1_1(event: &mut Value, generation: usize) {
    let at = "2001-02-03T04:05:09.678Z";
    let generation = generation.to_string();
    let Some((kind, body)) = event.as_object_mut().and_then(|e| e.iter_mut().next()) else {
        return;
    };
    body["generation"] = json!(generation);
    match kind.as_str() {
        "task" => {
            let status = body["status"].clone();
            body["createdAt"] = json!(at);
            body["updatedAt"] = json!(at);
            body["timeline"] =
                json!([{"status": status, "generation": generation, "timestamp": at}]);
        }
        "artifactUpdate" => {
            let artifact = &mut body["artifact"];
            artifact["role"] = json!("ROLE_AGENT");
            artifact["startGeneration"] = json!(generation);
            artifact["endGeneration"] = json!(generation);
            artifact["updatedAt"] = json!(at);
        }
        _ => body["timestamp"] = json!(at),
    }
}

fn status(state: &str, text: Option<&str>, second: u32) -> Value {
    let message = text.map(|text| {
        let id = format!("agent-{second}");
        json!({"messageId": id, "role": "ROLE_AGENT", "parts": [{"text": text}]})
    });
    let timestamp = format!("2001-02-03T04:05:{second:02}.678Z");
    json!({"state": format!("TASK_STATE_{state}"), "message": message, "timestamp": timestamp})
}

impl AgentExecutor for GoldenAgent {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let text = ctx.message.as_ref().and_then(Message::text);
        let text = text.unwrap_or("").to_owned();
        let (task_id, context_id) = ctx.task_info();
        let update = |status: Value| {
            json!({"statusUpdate": {
                "taskId": task_id,
                "contextId": context_id,
                "status": status,
            }})
        };
        let mut events = vec![json!({"task": {
            "id": task_id,
            "contextId": context_id,
            "status": status("SUBMITTED", None, 0),
            "history": ctx.message.map(|message| [message]),
        }})];
        if text == "wait" {
            events.push(update(status("INPUT_REQUIRED", Some("What next?"), 1)));
        } else {
            events.push(json!({"artifactUpdate": {
                "taskId": task_id,
                "contextId": context_id,
                "artifact": {
                    "artifactId": "answer",
                    "name": "answer",
                    "parts": [{"text": format!("echo: {text}")}],
                },
                "lastChunk": true,
            }}));
            events.push(update(status("COMPLETED", Some("done"), 2)));
        }
        if self.fill_1_1 {
            for (n, event) in events.iter_mut().enumerate() {
                fill_1_1(event, n + 1);
            }
        }
        Box::pin(stream::iter(
            events.into_iter().map(|event| Ok(native(event))),
        ))
    }

    fn cancel(&self, _: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        Box::pin(stream::empty())
    }
}

fn card() -> AgentCard {
    native(json!({
        "name": "Golden Agent",
        "description": "Echoes text for the wire snapshots.",
        "version": "1.0.0",
        "supportedInterfaces": [{
            "url": "http://localhost:9999/",
            "protocolBinding": "JSONRPC",
            "protocolVersion": "1.0",
        }],
        "capabilities": capabilities(),
        "defaultInputModes": ["text/plain"],
        "defaultOutputModes": ["text/plain"],
        "skills": [
            {"id": "echo", "name": "Echo", "description": "Repeats the input.", "tags": ["echo"]}
        ]
    }))
}

fn capabilities() -> AgentCapabilities {
    native(json!({"streaming": true, "pushNotifications": true, "extendedAgentCard": true}))
}

fn handler() -> Arc<DefaultRequestHandler> {
    Arc::new(golden_handler(GoldenAgent { fill_1_1: false }))
}

/// Serves 1.1 too, with the 1.1 fields filled: a 1.0 caller still gets the
/// corpus.
#[cfg(feature = "unstable-1-1")]
fn handler_1_1() -> Arc<DefaultRequestHandler> {
    let versions = [A2AVersion::V1_0, A2AVersion::V1_1];
    Arc::new(golden_handler(GoldenAgent { fill_1_1: true }).with_protocol_versions(versions))
}

fn golden_handler(agent: GoldenAgent) -> DefaultRequestHandler {
    DefaultRequestHandler::new(agent, InMemoryTaskStore::new())
        .with_capabilities(capabilities())
        .with_push_config_store(InMemoryPushConfigStore::new())
        .with_extended_agent_card(card())
}

fn native<T: DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

/// The params of a `SendMessage` request carrying one user text part.
fn message(id: &str, text: &str) -> Value {
    json!({"message": {"messageId": id, "role": "ROLE_USER", "parts": [{"text": text}]}})
}

fn push_config(task_id: &str) -> Value {
    let url = "https://example.com/webhook";
    json!({"taskId": task_id, "id": "cfg-1", "url": url, "token": "secret"})
}

/// Task ids are UUIDv7: a pause keeps two tasks out of the same millisecond,
/// so `ListTasks` returns them in a stable order.
async fn tick() {
    tokio::time::sleep(Duration::from_millis(3)).await;
}

fn field(body: &str, pointer: &str) -> String {
    let value: Value = serde_json::from_str(body).unwrap();
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{pointer} missing in {body}"))
        .to_owned()
}
