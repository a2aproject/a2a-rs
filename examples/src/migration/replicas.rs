// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! Two servers on one store, which is what a deployment with several replicas
//! is, as far as the handler can tell.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use a2a::event::{StreamResponse, TaskStatusUpdateEvent};
use a2a::*;
use a2a_server::{AgentExecutor, CallContext, DefaultRequestHandler, ExecutorContext};
use futures::stream::BoxStream;
use tokio::sync::Notify;
use tokio_stream::wrappers::ReceiverStream;

use super::store::TableStore;

/// An agent whose turn works until it is released or its task is canceled.
pub struct Gated {
    release: Arc<Notify>,
    turns: Arc<AtomicUsize>,
    canceled: Arc<AtomicBool>,
    cancels: Arc<AtomicUsize>,
}

impl AgentExecutor for Gated {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        self.turns.fetch_add(1, Ordering::SeqCst);
        let (release, canceled) = (self.release.clone(), self.canceled.clone());
        let (task_id, context_id) = ctx.task_info();
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            let status = |state| {
                let status = TaskStatus::new(state).with_timestamp(chrono::Utc::now());
                let event = TaskStatusUpdateEvent::new(task_id.clone(), context_id.clone(), status);
                Ok(StreamResponse::StatusUpdate(event))
            };
            let _ = tx.send(status(TaskState::Working)).await;
            tokio::select! {
                _ = release.notified() => {
                    let _ = tx.send(status(TaskState::Completed)).await;
                }
                _ = ctx.cancel.cancelled() => canceled.store(true, Ordering::SeqCst),
            }
        });
        Box::pin(ReceiverStream::new(rx))
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        self.cancels.fetch_add(1, Ordering::SeqCst);
        let (task_id, context_id) = ctx.task_info();
        let status = TaskStatus::new(TaskState::Canceled).with_timestamp(chrono::Utc::now());
        let event = TaskStatusUpdateEvent::new(task_id, context_id, status);
        Box::pin(futures::stream::once(async {
            Ok(StreamResponse::StatusUpdate(event))
        }))
    }
}

const LONG_POLL: Duration = Duration::from_secs(1);

pub struct Replica {
    pub handler: DefaultRequestHandler,
    pub release: Arc<Notify>,
    pub turns: Arc<AtomicUsize>,
    pub canceled: Arc<AtomicBool>,
    pub cancels: Arc<AtomicUsize>,
}

impl Replica {
    pub fn on(store: &TableStore) -> Replica {
        let release = Arc::new(Notify::new());
        let turns = Arc::new(AtomicUsize::new(0));
        let canceled = Arc::new(AtomicBool::new(false));
        let cancels = Arc::new(AtomicUsize::new(0));
        let executor = Gated {
            release: release.clone(),
            turns: turns.clone(),
            canceled: canceled.clone(),
            cancels: cancels.clone(),
        };
        // --8<-- [start:handler]
        let handler = DefaultRequestHandler::new(executor, store.clone())
            .with_protocol_versions([A2AVersion::V1_0, A2AVersion::V1_1])
            .with_long_poll_timeout(LONG_POLL);
        // --8<-- [end:handler]
        Replica {
            handler,
            release,
            turns,
            canceled,
            cancels,
        }
    }
}

pub fn v1_1() -> CallContext {
    CallContext::default().with_version(A2AVersion::V1_1)
}

#[cfg(test)]
mod tests {
    use a2a_server::RequestHandler;
    use futures::StreamExt;
    use tokio::time::{Instant, sleep, timeout};

    use super::*;

    fn message(text: &str, task: Option<&str>) -> SendMessageRequest {
        let mut message = Message::new(Role::User, vec![Part::text(text)]);
        if let Some(task) = task {
            message = message.with_task_id(task);
        }
        let configuration = SendMessageConfiguration::default().with_return_immediately(true);
        SendMessageRequest::new(message).with_configuration(configuration)
    }

    /// Starts a turn on `replica` and waits until it is working.
    async fn start(replica: &Replica) -> Task {
        let SendMessageResponse::Task(task) = replica
            .handler
            .send_message(&v1_1(), message("go", None))
            .await
            .unwrap()
        else {
            panic!("a task");
        };
        sleep(Duration::from_millis(50)).await;
        task
    }

    async fn read(replica: &Replica, id: &str) -> Task {
        let request = GetTaskRequest::new(id);
        replica.handler.get_task(&v1_1(), request).await.unwrap()
    }

    async fn long_poll(replica: &Replica, id: &str) -> (Task, Duration) {
        let held = read(replica, id).await;
        let request = GetTaskRequest::new(id).with_current_generation(held.generation.unwrap());
        let began = Instant::now();
        let task = replica.handler.get_task(&v1_1(), request).await.unwrap();
        (task, began.elapsed())
    }

    fn release_soon(replica: &Replica) {
        let release = replica.release.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(50)).await;
            release.notify_one();
        });
    }

    #[tokio::test]
    async fn a_long_poll_wakes_on_the_replica_that_runs_the_task() {
        let store = TableStore::default();
        let a = Replica::on(&store);
        let task = start(&a).await;
        release_soon(&a);
        let (after, waited) = long_poll(&a, &task.id).await;
        assert_eq!(after.status.state, TaskState::Completed);
        assert!(waited < LONG_POLL / 2, "{waited:?}");
    }

    // --8<-- [start:long-poll-test]
    #[tokio::test]
    async fn a_long_poll_on_another_replica_returns_at_the_timeout() {
        let store = TableStore::default();
        let (a, b) = (Replica::on(&store), Replica::on(&store));
        let task = start(&a).await;
        release_soon(&a);
        let (after, waited) = long_poll(&b, &task.id).await;
        // The task is read from the store when the wait ends, so it is current.
        assert_eq!(after.status.state, TaskState::Completed);
        assert!(waited >= LONG_POLL, "{waited:?}");
    }
    // --8<-- [end:long-poll-test]

    // --8<-- [start:subscribe-test]
    #[tokio::test]
    async fn a_subscriber_on_another_replica_gets_the_task_and_then_nothing() {
        let store = TableStore::default();
        let (a, b) = (Replica::on(&store), Replica::on(&store));
        let task = start(&a).await;
        let request = SubscribeToTaskRequest::new(task.id.clone());
        let mut on_a = a
            .handler
            .subscribe_to_task(&v1_1(), request.clone())
            .await
            .unwrap();
        let mut on_b = b.handler.subscribe_to_task(&v1_1(), request).await.unwrap();
        // Both open with the task as stored.
        assert!(matches!(
            on_a.next().await,
            Some(Ok(StreamResponse::Task(_)))
        ));
        assert!(matches!(
            on_b.next().await,
            Some(Ok(StreamResponse::Task(_)))
        ));

        a.release.notify_one();
        let wait = Duration::from_secs(5);
        let seen = timeout(wait, on_a.next()).await.unwrap();
        assert!(matches!(seen, Some(Ok(StreamResponse::StatusUpdate(_)))));
        // B hears none of it: its stream stays open and silent.
        let silent = timeout(Duration::from_millis(500), on_b.next()).await;
        assert!(silent.is_err());
        assert_eq!(read(&b, &task.id).await.status.state, TaskState::Completed);
    }
    // --8<-- [end:subscribe-test]

    // --8<-- [start:cancel-test]
    #[tokio::test]
    async fn a_cancel_on_another_replica_is_stored_but_does_not_reach_the_turn() {
        let store = TableStore::default();
        let (a, b) = (Replica::on(&store), Replica::on(&store));
        let task = start(&a).await;
        let request = CancelTaskRequest::new(task.id.clone());
        let canceled = b.handler.cancel_task(&v1_1(), request).await.unwrap();
        assert_eq!(canceled.status.state, TaskState::Canceled);

        sleep(Duration::from_millis(100)).await;
        assert!(
            !a.canceled.load(Ordering::SeqCst),
            "the turn was told to stop"
        );
        // The turn goes on and finishes, and the store still holds the cancel.
        a.release.notify_one();
        sleep(Duration::from_millis(100)).await;
        assert_eq!(read(&a, &task.id).await.status.state, TaskState::Canceled);
    }
    // --8<-- [end:cancel-test]

    // --8<-- [start:message-test]
    #[tokio::test]
    async fn a_message_to_another_replica_starts_a_second_turn() {
        let store = TableStore::default();
        let (a, b) = (Replica::on(&store), Replica::on(&store));
        let task = start(&a).await;

        // The replica running the turn knows it, and declines.
        let refused = a
            .handler
            .send_message(&v1_1(), message("more", Some(&task.id)))
            .await
            .unwrap_err();
        assert_eq!(refused.code, a2a::error_code::INVALID_REQUEST);
        assert_eq!(b.turns.load(Ordering::SeqCst), 0);

        // The other sees an idle task in the store, and runs a turn of its own.
        b.handler
            .send_message(&v1_1(), message("more", Some(&task.id)))
            .await
            .unwrap();
        sleep(Duration::from_millis(50)).await;
        assert_eq!(a.turns.load(Ordering::SeqCst), 1);
        assert_eq!(b.turns.load(Ordering::SeqCst), 1);
    }
    // --8<-- [end:message-test]
}
