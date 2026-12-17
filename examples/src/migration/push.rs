// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! Push notification delivery in 1.1.

// --8<-- [start:imports]
use std::time::Duration;

use a2a_server::{
    DefaultRequestHandler, HttpPushSender, HttpPushSenderConfig, InMemoryPushConfigStore,
};
// --8<-- [end:imports]

use crate::EchoExecutor;
use crate::migration::store::TableStore;

// --8<-- [start:sender]
/// The sender of a 1.0 deployment that had set `fail_on_error`, in 1.1.
pub fn sender() -> HttpPushSender {
    HttpPushSender::new(Some(HttpPushSenderConfig {
        timeout: Duration::from_secs(10),
        max_consecutive_failures: 3,
        ..Default::default()
    }))
}
// --8<-- [end:sender]

pub fn handler() -> DefaultRequestHandler {
    DefaultRequestHandler::new(EchoExecutor, TableStore::default())
        .with_push_notifications(InMemoryPushConfigStore::new(), sender())
}

// --8<-- [start:drain]
/// Called on graceful shutdown: waits until every queued push has been
/// attempted, or ten seconds pass.
pub async fn shutdown(handler: &DefaultRequestHandler) -> bool {
    handler
        .drain_push_notifications(Duration::from_secs(10))
        .await
}
// --8<-- [end:drain]

#[cfg(test)]
mod tests {
    use a2a::*;
    use a2a_server::tls::rustls;
    use a2a_server::{CallContext, RequestHandler};

    use super::*;

    fn request_with_push(url: &str) -> SendMessageRequest {
        let message = Message::new(Role::User, vec![Part::text("hi")]);
        let config = TaskPushNotificationConfig::new("", url);
        let configuration =
            SendMessageConfiguration::default().with_task_push_notification_config(config);
        SendMessageRequest::new(message).with_configuration(configuration)
    }

    /// Sends a message that asks for pushes to an endpoint that hangs up, to a
    /// handler whose guard on push URLs is on or off. A closed port would do,
    /// but Windows takes seconds to refuse a connection, and a push is tried
    /// three times.
    async fn send(validate_urls: bool) -> (SendMessageResponse, Vec<Task>) {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let sender = HttpPushSender::new(Some(HttpPushSenderConfig {
            timeout: Duration::from_secs(5),
            validate_urls,
            ..Default::default()
        }));
        let handler = DefaultRequestHandler::new(EchoExecutor, TableStore::default())
            .with_push_notifications(InMemoryPushConfigStore::new(), sender);
        let ctx = CallContext::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        let hang_up = tokio::spawn(async move {
            while let Ok((connection, _)) = listener.accept().await {
                drop(connection);
            }
        });
        let request = request_with_push(&url);
        let answer = handler.send_message(&ctx, request).await.unwrap();
        let listed = handler
            .list_tasks(&ctx, ListTasksRequest::default())
            .await
            .unwrap();
        assert!(
            handler
                .drain_push_notifications(Duration::from_secs(10))
                .await
        );
        hang_up.abort();
        (answer, listed.tasks)
    }

    // --8<-- [start:test]
    #[tokio::test]
    async fn a_push_that_fails_does_not_fail_the_call_or_the_task() {
        // Blocked by the guard on push URLs, which 1.0 reported as the error
        // of the call; then dropped by the endpoint, which 1.0 ignored unless
        // `fail_on_error` was set.
        for validate_urls in [true, false] {
            let (answer, tasks) = send(validate_urls).await;
            assert!(matches!(answer, SendMessageResponse::Task(_)));
            assert_eq!(tasks[0].status.state, TaskState::Completed);
        }
    }
    // --8<-- [end:test]
}
