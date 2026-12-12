// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! The JSON-RPC and REST flows, served in process by the axum routers.

use std::sync::Arc;

use a2a_server::agent_card::agent_card_router;
use a2a_server::jsonrpc::jsonrpc_router;
use a2a_server::rest::rest_router;
use a2a_server::{DefaultRequestHandler, StaticAgentCard};
use axum::body::Body;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::golden::{Golden, pretty};
use crate::{card, field, handler, message, push_config, tick};

type Headers<'a> = &'a [(&'a str, &'a str)];

struct Http(axum::Router);

/// A response whose body is still being read.
struct Open {
    text: String,
    body: Body,
    sse: bool,
    received: Vec<u8>,
}

impl Http {
    /// Returns the rendered exchange and the raw response body.
    async fn send(&self, method: &str, uri: &str, headers: Headers<'_>, body: &str) -> [String; 2] {
        self.open(method, uri, headers, body).await.finish().await
    }

    async fn open(&self, method: &str, uri: &str, headers: Headers<'_>, body: &str) -> Open {
        let mut request = http::Request::builder().method(method).uri(uri);
        let mut text = format!("{method} {uri}\n");
        for (name, value) in headers {
            request = request.header(*name, *value);
            text.push_str(&format!("{name}: {value}\n"));
        }
        if !body.is_empty() {
            text.push_str(&format!("\n{}\n", pretty(body)));
        }
        let request = request.body(Body::from(body.to_owned())).unwrap();
        let response = self.0.clone().oneshot(request).await.unwrap();
        text.push_str(&format!("\nHTTP {}\n", response.status().as_u16()));
        let mut names: Vec<_> = response.headers().keys().map(|k| k.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            for value in response.headers().get_all(name) {
                // The length follows the normalised timestamps, so it varies.
                let value = match name {
                    "content-length" => "<n>",
                    _ => value.to_str().unwrap(),
                };
                text.push_str(&format!("{name}: {value}\n"));
            }
        }
        let sse = response
            .headers()
            .get(http::header::CONTENT_TYPE)
            .is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"));
        Open {
            text,
            body: response.into_body(),
            sse,
            received: Vec::new(),
        }
    }
}

impl Open {
    /// Reads until one complete SSE event has arrived.
    async fn first_event(&mut self) {
        while !self.received.windows(2).any(|w| w == b"\n\n") {
            let frame = self.body.frame().await.expect("stream ended early");
            if let Ok(data) = frame.unwrap().into_data() {
                self.received.extend_from_slice(&data);
            }
        }
    }

    async fn finish(mut self) -> [String; 2] {
        let rest = self.body.collect().await.unwrap().to_bytes();
        self.received.extend_from_slice(&rest);
        let body = String::from_utf8(self.received).unwrap();
        let mut text = self.text;
        if !body.is_empty() {
            text.push('\n');
            if !self.sse {
                text.push_str(&pretty(&body));
            }
            for line in body.split_inclusive('\n').filter(|_| self.sse) {
                match line.strip_prefix("data: ") {
                    Some(data) => text.push_str(&format!("data: {}\n", pretty(data))),
                    None => text.push_str(line),
                }
            }
            if !text.ends_with('\n') {
                text.push('\n');
            }
        }
        [text, body]
    }
}

const JSON: Headers = &[("content-type", "application/json"), ("a2a-version", "1.0")];

fn request(method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string()
}

#[tokio::test]
async fn jsonrpc_wire_matches_the_golden_corpus() {
    jsonrpc_flows(handler()).await;
}

#[cfg(feature = "unstable-1-1")]
#[tokio::test]
async fn jsonrpc_wire_is_unchanged_for_a_1_0_caller_when_1_1_is_served() {
    jsonrpc_flows(crate::handler_1_1()).await;
}

async fn jsonrpc_flows(handler: Arc<DefaultRequestHandler>) {
    let http = Http(jsonrpc_router(handler));
    let g = Golden::new("jsonrpc");
    let check = async |name: &str, headers, body: &str| {
        let [text, body] = http.send("POST", "/", headers, body).await;
        g.check(name, &text);
        body
    };
    let rpc = async |name, method, params| check(name, JSON, &request(method, params)).await;

    let sent = rpc("send_message", "SendMessage", message("m-1", "hello")).await;
    let done = field(&sent, "/result/task/id");
    let id = json!({"id": done});
    tick().await;
    let stream = message("m-2", "stream");
    rpc("send_streaming_message", "SendStreamingMessage", stream).await;
    tick().await;
    rpc("get_task", "GetTask", id.clone()).await;
    rpc("list_tasks", "ListTasks", json!({})).await;

    let wait = message("m-3", "wait");
    let waiting = rpc("send_message_input_required", "SendMessage", wait).await;
    let waiting = json!({"id": field(&waiting, "/result/task/id")});
    let subscribe = request("SubscribeToTask", waiting.clone());
    let mut subscription = http.open("POST", "/", JSON, &subscribe).await;
    subscription.first_event().await;
    rpc("cancel_task", "CancelTask", waiting).await;
    let [text, _] = subscription.finish().await;
    g.check("subscribe_to_task", &text);

    let config = json!({"taskId": done, "id": "cfg-1"});
    let create = "CreateTaskPushNotificationConfig";
    rpc("create_push_config", create, push_config(&done)).await;
    let get = "GetTaskPushNotificationConfig";
    rpc("get_push_config", get, config.clone()).await;
    let list = "ListTaskPushNotificationConfigs";
    rpc("list_push_configs", list, json!({"taskId": done})).await;
    let delete = "DeleteTaskPushNotificationConfig";
    rpc("delete_push_config", delete, config).await;
    rpc("get_extended_agent_card", "GetExtendedAgentCard", json!({})).await;

    let missing = json!({"id": "missing"});
    rpc("error_task_not_found", "GetTask", missing).await;
    rpc("error_task_not_cancelable", "CancelTask", id.clone()).await;
    let subscribe = "SubscribeToTask";
    rpc("error_subscribe_terminal_task", subscribe, id.clone()).await;
    let no_version = request("GetTask", id);
    check("error_version_not_supported", &JSON[..1], &no_version).await;
    rpc("error_method_not_found", "NoSuchMethod", json!({})).await;
    check("error_parse", JSON, "{not json").await;
    g.finish();
}

const REST: Headers = &[
    ("content-type", "application/a2a+json"),
    ("a2a-version", "1.0"),
];

#[tokio::test]
async fn rest_wire_matches_the_golden_corpus() {
    rest_flows(handler()).await;
}

#[cfg(feature = "unstable-1-1")]
#[tokio::test]
async fn rest_wire_is_unchanged_for_a_1_0_caller_when_1_1_is_served() {
    rest_flows(crate::handler_1_1()).await;
}

async fn rest_flows(handler: Arc<DefaultRequestHandler>) {
    let http = Http(rest_router(handler));
    let g = Golden::new("rest");
    let check = async |name: &str, method, uri: &str, body: Option<&str>| {
        let headers = if body.is_some() { REST } else { &REST[1..] };
        let [text, body] = http.send(method, uri, headers, body.unwrap_or("")).await;
        g.check(name, &text);
        body
    };
    let get = async |name, uri: &str| check(name, "GET", uri, None).await;
    let post = async |name, uri: &str, body: Value| {
        check(name, "POST", uri, Some(&body.to_string())).await
    };

    let sent = post("send_message", "/message:send", message("m-1", "hello")).await;
    let done = field(&sent, "/task/id");
    let task = format!("/tasks/{done}");
    tick().await;
    let stream = message("m-2", "stream");
    post("send_streaming_message", "/message:stream", stream).await;
    tick().await;
    get("get_task", &task).await;
    get("list_tasks", "/tasks").await;

    let wait = message("m-3", "wait");
    let waiting = post("send_message_input_required", "/message:send", wait).await;
    let waiting = format!("/tasks/{}", field(&waiting, "/task/id"));
    let subscribe = format!("{waiting}:subscribe");
    let mut subscription = http.open("GET", &subscribe, &REST[1..], "").await;
    subscription.first_event().await;
    post("cancel_task", &format!("{waiting}:cancel"), json!({})).await;
    let [text, _] = subscription.finish().await;
    g.check("subscribe_to_task", &text);

    let configs = format!("{task}/pushNotificationConfigs");
    let config = format!("{configs}/cfg-1");
    post("create_push_config", &configs, push_config(&done)).await;
    get("get_push_config", &config).await;
    get("list_push_configs", &configs).await;
    check("delete_push_config", "DELETE", &config, None).await;
    get("get_extended_agent_card", "/extendedAgentCard").await;

    get("error_task_not_found", "/tasks/missing").await;
    let cancel = format!("{task}:cancel");
    post("error_task_not_cancelable", &cancel, json!({})).await;
    let subscribe = format!("{task}:subscribe");
    get("error_subscribe_terminal_task", &subscribe).await;
    let [no_version, _] = http.send("GET", &task, &[], "").await;
    g.check("error_version_not_supported", &no_version);
    let [malformed, _] = http.send("POST", "/message:send", REST, "{not json").await;
    g.check("error_malformed_body", &malformed);
    g.finish();

    let cards = Http(agent_card_router(Arc::new(StaticAgentCard::new(card()))));
    let g = Golden::new("agent_card");
    let uri = "/.well-known/agent-card.json";
    let [card, _] = cards.send("GET", uri, &[], "").await;
    g.check("well_known_agent_card", &card);
    g.finish();
}
