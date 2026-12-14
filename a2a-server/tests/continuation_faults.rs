// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! A message that continues a task, when the call fails or is dropped part
//! way: the task is left as it was, or its execution still ends.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use a2a::*;
use a2a_server::task_store::{StoredTask, TaskOrder, TaskVersion};
use a2a_server::{
    AgentExecutor, CallContext, DefaultRequestHandler, ExecutorContext, HttpPushSender,
    HttpPushSenderConfig, InMemoryPushConfigStore, InMemoryTaskStore, PushConfigStore,
    RequestHandler, TaskStore,
};
use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::{self, BoxStream};

/// A push config store whose `list` is slow once told to be.
struct Slow {
    inner: InMemoryPushConfigStore,
    slow: Arc<AtomicBool>,
}

#[async_trait]
impl PushConfigStore for Slow {
    async fn save(
        &self,
        config: TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        self.inner.save(config).await
    }

    async fn get(&self, task_id: &str, id: &str) -> Result<TaskPushNotificationConfig, A2AError> {
        self.inner.get(task_id, id).await
    }

    async fn list(&self, task_id: &str) -> Result<Vec<TaskPushNotificationConfig>, A2AError> {
        if self.slow.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        self.inner.list(task_id).await
    }

    async fn delete(&self, task_id: &str, id: &str) -> Result<(), A2AError> {
        self.inner.delete(task_id, id).await
    }

    async fn delete_all(&self, task_id: &str) -> Result<(), A2AError> {
        self.inner.delete_all(task_id).await
    }
}

/// The first turn asks for input and ends; a later one completes the task.
struct Asks;

impl AgentExecutor for Asks {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let (task_id, context_id) = (ctx.task_id.clone(), ctx.context_id.clone());
        let first = ctx.message.as_ref().and_then(Message::text) == Some("start");
        let event = if first {
            let status = TaskStatus::new(TaskState::InputRequired);
            StreamResponse::Task(Task::new(task_id, context_id, status))
        } else {
            let status = TaskStatus::new(TaskState::Completed);
            StreamResponse::StatusUpdate(TaskStatusUpdateEvent::new(task_id, context_id, status))
        };
        stream::iter([Ok(event)]).boxed()
    }

    fn cancel(&self, _: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        stream::empty().boxed()
    }
}

fn v1_1() -> CallContext {
    CallContext::default().with_version(A2AVersion::V1_1)
}

fn user(text: &str) -> Message {
    Message::new(Role::User, vec![Part::text(text)])
}

/// A handler with webhooks, and a task that waits for input.
async fn waiting(user_artifacts: bool) -> (DefaultRequestHandler, Arc<AtomicBool>, Task) {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let slow = Arc::new(AtomicBool::new(false));
    let store = Slow {
        inner: InMemoryPushConfigStore::new(),
        slow: Arc::clone(&slow),
    };
    let sender = HttpPushSender::new(Some(HttpPushSenderConfig {
        validate_urls: false,
        ..Default::default()
    }));
    let mut capabilities = AgentCapabilities::default();
    capabilities.user_artifacts = Some(user_artifacts);
    let handler = DefaultRequestHandler::new(Asks, InMemoryTaskStore::new())
        .with_capabilities(capabilities)
        .with_push_notifications(store, sender);
    let created = handler
        .send_message(&v1_1(), SendMessageRequest::new(user("start")))
        .await
        .unwrap();
    let SendMessageResponse::Task(task) = created else {
        panic!("not a task: {created:?}");
    };
    // The turn's executor ends its stream a moment after the task waits.
    tokio::time::sleep(Duration::from_millis(200)).await;
    (handler, slow, task)
}

/// A call dropped while the request's artifacts are queued for webhooks must
/// not leave the task's execution without a driver: it would refuse every
/// later message as in progress, for good.
#[tokio::test(start_paused = true)]
async fn a_continuation_dropped_while_its_webhooks_are_listed_still_runs() {
    let (handler, slow, task) = waiting(true).await;
    slow.store(true, Ordering::SeqCst);

    let update = TaskArtifactUpdateEvent::new(
        task.id.clone(),
        task.context_id.clone(),
        Artifact::new("a", vec![Part::text("x")]),
    );
    let request = SendMessageRequest::new(user("reply").with_task_id(task.id.clone()))
        .with_artifact_updates(vec![update]);
    let caller = v1_1();
    let call = handler.send_message(&caller, request);
    let dropped = tokio::time::timeout(Duration::from_millis(500), call).await;
    assert!(dropped.is_err(), "the call was meant to be cut short");
    slow.store(false, Ordering::SeqCst);

    // The turn runs on its own, and ends.
    tokio::time::sleep(Duration::from_secs(10)).await;
    let request = GetTaskRequest::new(task.id.clone());
    let task = handler.get_task(&v1_1(), request).await.unwrap();
    assert_eq!(task.status.state, TaskState::Completed);
    let said: Vec<_> = task
        .history
        .iter()
        .flatten()
        .filter_map(Message::text)
        .collect();
    // The executor's own first task carried no history.
    assert_eq!(said, ["reply"]);
}

/// A push config the store refuses fails the request with the task as it was:
/// the message is not saved, for a 1.0 caller too.
#[tokio::test(start_paused = true)]
async fn a_continuation_whose_push_config_is_refused_saves_nothing() {
    for ctx in [CallContext::default(), v1_1()] {
        let (handler, _, task) = waiting(false).await;
        let before = handler
            .get_task(&ctx, GetTaskRequest::new(task.id.clone()))
            .await
            .unwrap();

        // An empty URL.
        let refused = TaskPushNotificationConfig::new(String::new(), String::new());
        let configuration =
            SendMessageConfiguration::default().with_task_push_notification_config(refused);
        let request = SendMessageRequest::new(user("reply").with_task_id(task.id.clone()))
            .with_configuration(configuration);
        let error = handler.send_message(&ctx, request).await.unwrap_err();
        assert_eq!(error.code, error_code::INVALID_PARAMS, "{error:?}");

        tokio::time::sleep(Duration::from_millis(300)).await;
        let after = handler
            .get_task(&ctx, GetTaskRequest::new(task.id.clone()))
            .await
            .unwrap();
        assert_eq!(after.history, before.history);
        assert_eq!(after.generation, before.generation);
        assert_eq!(after.status.state, TaskState::InputRequired);
    }
}

/// The task store, shared with the test.
struct Shared(Arc<InMemoryTaskStore>);

#[async_trait]
impl TaskStore for Shared {
    async fn create(&self, task: &Task) -> Result<TaskVersion, A2AError> {
        self.0.create(task).await
    }

    async fn update(&self, task: &Task, expected: TaskVersion) -> Result<TaskVersion, A2AError> {
        self.0.update(task, expected).await
    }

    async fn get(&self, task_id: &str) -> Result<Option<StoredTask>, A2AError> {
        self.0.get(task_id).await
    }

    async fn list(
        &self,
        request: &ListTasksRequest,
        order: TaskOrder,
    ) -> Result<ListTasksResponse, A2AError> {
        self.0.list(request, order).await
    }

    async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
        self.0.begin_cancel(task_id).await
    }
}

/// A push config store in which another client cancels the task right after a
/// config is saved, once armed: the message that saved it is then refused.
struct CancelsAfterSave {
    inner: Arc<InMemoryPushConfigStore>,
    tasks: Arc<InMemoryTaskStore>,
    armed: Arc<AtomicBool>,
}

#[async_trait]
impl PushConfigStore for CancelsAfterSave {
    async fn save(
        &self,
        config: TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        let saved = self.inner.save(config).await?;
        if self.armed.swap(false, Ordering::SeqCst) {
            self.tasks.begin_cancel(&saved.task_id).await.unwrap();
        }
        Ok(saved)
    }

    async fn get(&self, task_id: &str, id: &str) -> Result<TaskPushNotificationConfig, A2AError> {
        self.inner.get(task_id, id).await
    }

    async fn list(&self, task_id: &str) -> Result<Vec<TaskPushNotificationConfig>, A2AError> {
        self.inner.list(task_id).await
    }

    async fn delete(&self, task_id: &str, id: &str) -> Result<(), A2AError> {
        self.inner.delete(task_id, id).await
    }

    async fn delete_all(&self, task_id: &str) -> Result<(), A2AError> {
        self.inner.delete_all(task_id).await
    }
}

/// A message the task refuses after its push config was saved takes back the
/// config it made, for a 1.0 caller as for a 1.1 one.
#[tokio::test(start_paused = true)]
async fn a_refused_continuation_takes_back_the_push_config_it_made() {
    for ctx in [CallContext::default(), v1_1()] {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let tasks = Arc::new(InMemoryTaskStore::new());
        let configs = Arc::new(InMemoryPushConfigStore::new());
        let armed = Arc::new(AtomicBool::new(false));
        let store = CancelsAfterSave {
            inner: Arc::clone(&configs),
            tasks: Arc::clone(&tasks),
            armed: Arc::clone(&armed),
        };
        let sender = HttpPushSender::new(Some(HttpPushSenderConfig {
            validate_urls: false,
            ..Default::default()
        }));
        let handler =
            DefaultRequestHandler::new(Asks, Shared(tasks)).with_push_notifications(store, sender);
        let created = handler
            .send_message(&ctx, SendMessageRequest::new(user("start")))
            .await
            .unwrap();
        let SendMessageResponse::Task(task) = created else {
            panic!("not a task: {created:?}");
        };
        tokio::time::sleep(Duration::from_millis(200)).await;

        armed.store(true, Ordering::SeqCst);
        let made = TaskPushNotificationConfig::new(String::new(), "http://a.example/hook");
        let configuration =
            SendMessageConfiguration::default().with_task_push_notification_config(made);
        let request = SendMessageRequest::new(user("reply").with_task_id(task.id.clone()))
            .with_configuration(configuration);
        assert!(handler.send_message(&ctx, request).await.is_err());
        assert!(configs.list(&task.id).await.unwrap().is_empty());
    }
}
