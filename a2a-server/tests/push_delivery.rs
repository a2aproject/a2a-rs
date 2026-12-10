// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

use a2a::{
    A2AError, Message, Part, Role, SendMessageConfiguration, SendMessageRequest, StreamResponse,
    Task, TaskPushNotificationConfig, TaskState, TaskStatus, TaskStatusUpdateEvent,
};
use a2a_server::{
    AgentExecutor, DefaultRequestHandler, ExecutorContext, HttpPushSender, HttpPushSenderConfig,
    InMemoryPushConfigStore, InMemoryTaskStore, RequestHandler,
};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use std::time::Duration;
use tokio::sync::mpsc;

/// Submitted, then WORKING, then COMPLETED.
struct ThreeSteps;

impl AgentExecutor for ThreeSteps {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let status = |state| TaskStatus {
            state,
            message: None,
            timestamp: Some(chrono::Utc::now()),
        };
        let update = |state| {
            Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                task_id: ctx.task_id.clone(),
                context_id: ctx.context_id.clone(),
                status: status(state),
                metadata: None,
            }))
        };
        let events = vec![
            Ok(StreamResponse::Task(Task {
                id: ctx.task_id.clone(),
                context_id: ctx.context_id.clone(),
                status: status(TaskState::Submitted),
                artifacts: None,
                history: None,
                metadata: None,
            })),
            update(TaskState::Working),
            update(TaskState::Completed),
        ];
        Box::pin(stream::iter(events))
    }

    fn cancel(&self, _: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        Box::pin(stream::empty())
    }
}

/// `/hang` records the event and never answers; any other path answers 200.
async fn hook(
    State(seen): State<mpsc::UnboundedSender<(String, StreamResponse)>>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> StatusCode {
    seen.send((name.clone(), serde_json::from_slice(&body).unwrap()))
        .unwrap();
    if name == "hang" {
        std::future::pending::<()>().await;
    }
    StatusCode::OK
}

async fn start_hook() -> (String, mpsc::UnboundedReceiver<(String, StreamResponse)>) {
    let (seen, receiver) = mpsc::unbounded_channel();
    let app = axum::Router::new()
        .route("/{name}", axum::routing::post(hook))
        .with_state(seen);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    (format!("http://{address}"), receiver)
}

fn handler() -> DefaultRequestHandler {
    #[cfg(feature = "rustls-tls")]
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    // The default 30 s timeout: a test that waited on it would time out.
    DefaultRequestHandler::new(ThreeSteps, InMemoryTaskStore::new()).with_push_notifications(
        InMemoryPushConfigStore::new(),
        HttpPushSender::new(Some(HttpPushSenderConfig {
            validate_urls: false,
            ..Default::default()
        })),
    )
}

fn request(url: String) -> SendMessageRequest {
    SendMessageRequest {
        message: Message::new(Role::User, vec![Part::text("hi")]),
        configuration: Some(SendMessageConfiguration {
            accepted_output_modes: None,
            task_push_notification_config: Some(TaskPushNotificationConfig {
                task_id: String::new(),
                url,
                id: None,
                token: None,
                authentication: None,
                tenant: None,
            }),
            history_length: None,
            return_immediately: None,
        }),
        metadata: None,
        tenant: None,
    }
}

fn state(event: &StreamResponse) -> TaskState {
    match event {
        StreamResponse::Task(task) => task.status.state.clone(),
        StreamResponse::StatusUpdate(update) => update.status.state.clone(),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_webhook_that_never_answers_does_not_delay_the_stream() {
    let (base, mut seen) = start_hook().await;
    let handler = handler();
    let stream = handler
        .send_streaming_message(&Default::default(), request(format!("{base}/hang")))
        .await
        .unwrap();
    let states: Vec<_> = tokio::time::timeout(Duration::from_secs(10), stream.collect::<Vec<_>>())
        .await
        .expect("the stream waited for the webhook")
        .iter()
        .map(|event| state(event.as_ref().unwrap()))
        .collect();
    assert_eq!(
        states,
        [
            TaskState::Submitted,
            TaskState::Working,
            TaskState::Completed
        ]
    );
    // The first push is still in flight, and the rest wait behind it.
    let (name, first) = seen.recv().await.unwrap();
    assert_eq!(
        (name.as_str(), state(&first)),
        ("hang", TaskState::Submitted)
    );
    assert!(!handler.drain_push_notifications(Duration::ZERO).await);
}

#[tokio::test]
async fn every_event_is_pushed_in_order_and_then_drained() {
    let (base, mut seen) = start_hook().await;
    let handler = handler();
    handler
        .send_message(&Default::default(), request(format!("{base}/ok")))
        .await
        .unwrap();
    let mut pushed = Vec::new();
    while pushed.len() < 3 {
        let (_, event) = tokio::time::timeout(Duration::from_secs(10), seen.recv())
            .await
            .expect("a push is missing")
            .unwrap();
        pushed.push(state(&event));
    }
    assert_eq!(
        pushed,
        [
            TaskState::Submitted,
            TaskState::Working,
            TaskState::Completed
        ]
    );
    assert!(
        handler
            .drain_push_notifications(Duration::from_secs(10))
            .await
    );
}
