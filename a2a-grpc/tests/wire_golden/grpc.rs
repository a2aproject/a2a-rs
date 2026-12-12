// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! The gRPC flows, calling the tonic service implementation directly.

use std::pin::Pin;
use std::sync::Arc;

use a2a_grpc::GrpcHandler;
use a2a_pb::proto::a2a_service_server::A2aService;
use a2a_pb::{pbconv, proto, protojson};
use a2a_server::DefaultRequestHandler;
use futures::{Stream, StreamExt};
use prost::Message;
use serde_json::{Value, json};
use tonic::{Request, Response, Status};
use tonic_types::pb;

use crate::golden::{Golden, pretty};
use crate::{field, handler, message, native, push_config, tick};

/// A tonic message, rendered through its ProtoJSON twin.
trait Wire: Message + Default {
    type Json: Message + Default + serde::Serialize;

    fn json(&self) -> String {
        let decoded = Self::Json::decode(self.encode_to_vec().as_slice()).unwrap();
        pretty(&serde_json::to_string(&decoded).unwrap())
    }
}

macro_rules! wire {
    ($($name:ident),*) => { $(impl Wire for proto::$name { type Json = protojson::$name; })* };
}

wire! {
    SendMessageRequest, SendMessageResponse, StreamResponse, GetTaskRequest, Task,
    ListTasksRequest, ListTasksResponse, CancelTaskRequest, SubscribeToTaskRequest,
    TaskPushNotificationConfig, GetTaskPushNotificationConfigRequest,
    ListTaskPushNotificationConfigsRequest, ListTaskPushNotificationConfigsResponse,
    DeleteTaskPushNotificationConfigRequest, GetExtendedAgentCardRequest, AgentCard
}

/// `google.protobuf.Empty`.
impl Wire for () {
    type Json = ();

    fn json(&self) -> String {
        "{}".into()
    }
}

type Events = Pin<Box<dyn Stream<Item = Result<proto::StreamResponse, Status>> + Send>>;

/// A successful reply: one message, or a stream of events.
trait Reply {
    async fn render(self) -> String;
}

impl<T: Wire> Reply for T {
    async fn render(self) -> String {
        format!("\n{}\n", self.json())
    }
}

impl Reply for Events {
    async fn render(mut self) -> String {
        let mut text = String::new();
        while let Some(item) = self.next().await {
            match item {
                Ok(event) => text.push_str(&format!("\n{}\n", event.json())),
                Err(error) => text.push_str(&format!("\n{}", status(&error))),
            }
        }
        text
    }
}

fn status(status: &Status) -> String {
    let mut out = format!("{:?}\nmessage: {}\n", status.code(), status.message());
    let details = pb::Status::decode(status.details()).unwrap_or_default();
    for any in details.details {
        out.push_str(&format!("detail: {}\n", any.type_url));
        if let Ok(info) = pb::ErrorInfo::decode(any.value.as_slice()) {
            out.push_str(&format!(
                "  reason: {}\n  domain: {}\n",
                info.reason, info.domain
            ));
            let mut metadata: Vec<_> = info.metadata.into_iter().collect();
            metadata.sort();
            for (key, value) in metadata {
                out.push_str(&format!("  metadata.{key}: {value}\n"));
            }
        }
    }
    out
}

/// The method path, the metadata and the request.
fn head(method: &str, request: &impl Wire, version: bool) -> String {
    let method: String = method
        .split('_')
        .map(|w| w[..1].to_uppercase() + &w[1..])
        .collect();
    let version = if version { "a2a-version: 1.0\n" } else { "" };
    format!(
        "/lf.a2a.v1.A2AService/{method}\n{version}\n{}\n",
        request.json()
    )
}

fn with_version<T>(message: T, version: bool) -> Request<T> {
    let mut request = Request::new(message);
    if version {
        let metadata = request.metadata_mut();
        metadata.insert("a2a-version", "1.0".parse().unwrap());
    }
    request
}

/// Renders the head and the outcome; the body is the reply's ProtoJSON.
async fn render<R: Reply>(head: String, reply: Result<Response<R>, Status>) -> [String; 2] {
    match reply {
        Ok(response) => {
            let body = response.into_inner().render().await;
            [format!("{head}\nOk\n{body}"), body]
        }
        Err(error) => [format!("{head}\n{}", status(&error)), String::new()],
    }
}

/// `call!(g, name => svc.method(request))` checks the exchange as `name` and
/// returns the reply's ProtoJSON. A trailing `, false` drops the version.
macro_rules! call {
    ($g:ident, $name:literal => $svc:ident.$method:ident($request:expr)) => {
        call!($g, $name => $svc.$method($request), true)
    };
    ($g:ident, $name:literal => $svc:ident.$method:ident($request:expr), $version:literal) => {{
        let version = $version;
        let request = $request;
        let head = head(stringify!($method), &request, version);
        let [text, body] = render(head, $svc.$method(with_version(request, version)).await).await;
        $g.check($name, &text);
        body
    }};
}

fn send(params: Value) -> proto::SendMessageRequest {
    pbconv::to_proto_send_message_request(&native(params))
}

fn get(id: &str) -> proto::GetTaskRequest {
    pbconv::to_proto_get_task_request(&native(json!({"id": id})))
}

fn cancel(id: &str) -> proto::CancelTaskRequest {
    pbconv::to_proto_cancel_task_request(&native(json!({"id": id})))
}

fn subscribe(id: &str) -> proto::SubscribeToTaskRequest {
    pbconv::to_proto_subscribe_to_task_request(&native(json!({"id": id})))
}

#[tokio::test]
async fn grpc_wire_matches_the_golden_corpus() {
    grpc_flows(handler()).await;
}

#[cfg(feature = "unstable-1-1")]
#[tokio::test]
async fn grpc_wire_is_unchanged_for_a_1_0_caller_when_1_1_is_served() {
    grpc_flows(crate::handler_1_1()).await;
}

async fn grpc_flows(handler: Arc<DefaultRequestHandler>) {
    let svc = GrpcHandler::new(handler);
    let g = Golden::new("grpc");

    let sent = call!(g, "send_message" => svc.send_message(send(message("m-1", "hello"))));
    let done = field(&sent, "/task/id");
    tick().await;
    let stream = send(message("m-2", "stream"));
    call!(g, "send_streaming_message" => svc.send_streaming_message(stream));
    tick().await;
    call!(g, "get_task" => svc.get_task(get(&done)));
    let list = pbconv::to_proto_list_tasks_request(&native(json!({})));
    call!(g, "list_tasks" => svc.list_tasks(list));

    let wait = send(message("m-3", "wait"));
    let waiting = call!(g, "send_message_input_required" => svc.send_message(wait));
    let waiting = field(&waiting, "/task/id");
    let request = subscribe(&waiting);
    let text = head("subscribe_to_task", &request, true);
    let subscription = svc.subscribe_to_task(with_version(request, true)).await;
    let mut events = subscription.unwrap().into_inner();
    let first = events.next().await.unwrap().unwrap();
    call!(g, "cancel_task" => svc.cancel_task(cancel(&waiting)));
    let text = format!("{text}\nOk\n\n{}\n{}", first.json(), events.render().await);
    g.check("subscribe_to_task", &text);

    let config = native(push_config(&done));
    let create = pbconv::to_proto_create_task_push_notification_config_request(&config);
    call!(g, "create_push_config" => svc.create_task_push_notification_config(create));
    let config = json!({"taskId": done, "id": "cfg-1"});
    let get_config = native(config.clone());
    let get_config = pbconv::to_proto_get_task_push_notification_config_request(&get_config);
    call!(g, "get_push_config" => svc.get_task_push_notification_config(get_config));
    let list = native(json!({"taskId": done}));
    let list = pbconv::to_proto_list_task_push_notification_configs_request(&list);
    call!(g, "list_push_configs" => svc.list_task_push_notification_configs(list));
    let delete = pbconv::to_proto_delete_task_push_notification_config_request(&native(config));
    call!(g, "delete_push_config" => svc.delete_task_push_notification_config(delete));
    let card = pbconv::to_proto_get_extended_agent_card_request(&native(json!({})));
    call!(g, "get_extended_agent_card" => svc.get_extended_agent_card(card));

    call!(g, "error_task_not_found" => svc.get_task(get("missing")));
    call!(g, "error_task_not_cancelable" => svc.cancel_task(cancel(&done)));
    call!(g, "error_subscribe_terminal_task" => svc.subscribe_to_task(subscribe(&done)));
    call!(g, "error_version_not_supported" => svc.get_task(get(&done)), false);
    let empty = proto::SendMessageRequest::default();
    call!(g, "error_invalid_argument" => svc.send_message(empty));
    g.finish();
}
