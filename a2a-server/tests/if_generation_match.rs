// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

// `ifGenerationMatch` (A2A 1.1 §3.2.2): a follow-up message names the generation it expects, and
// the server refuses it with `TaskGenerationMismatchError` when the task is at another one. Two
// clients that answer with the same generation get one success and one mismatch, in one process
// and across two handlers sharing a store.

use a2a::{
    A2AError, A2AVersion, ListTasksRequest, ListTasksResponse, Message, Part, Role,
    SendMessageConfiguration, SendMessageRequest, SendMessageResponse, StreamResponse, Task,
    TaskState, TaskStatus, TaskStatusUpdateEvent, error_code,
};
use a2a_server::task_store::{StoredTask, TaskOrder, TaskVersion};
use a2a_server::{
    AgentExecutor, CallContext, DefaultRequestHandler, ExecutorContext, InMemoryTaskStore,
    RequestHandler, TaskStore,
};
use async_trait::async_trait;
use futures::future::{Either, select};
use futures::stream::{self, BoxStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Barrier, Notify};
use tokio::time::timeout;

/// Asks for input on "start"; completes on an answer, once `release` is
/// notified when there is one.
#[derive(Clone, Default)]
struct Turns {
    calls: Arc<Mutex<Vec<String>>>,
    release: Option<Arc<Notify>>,
}

impl AgentExecutor for Turns {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let text = ctx
            .message
            .as_ref()
            .and_then(|m| m.text())
            .unwrap_or_default()
            .to_owned();
        self.calls.lock().unwrap().push(text.clone());
        let release = self.release.clone();
        Box::pin(stream::once(async move {
            let state = if text == "start" {
                TaskState::InputRequired
            } else {
                if let Some(release) = release {
                    release.notified().await;
                }
                TaskState::Completed
            };
            let status = TaskStatus::new(state);
            let update = TaskStatusUpdateEvent::new(ctx.task_id, ctx.context_id, status);
            Ok(StreamResponse::StatusUpdate(update))
        }))
    }

    fn cancel(
        &self,
        _ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        Box::pin(stream::empty())
    }
}

fn v1_1() -> CallContext {
    CallContext::default().with_version(A2AVersion::V1_1)
}

/// A message continuing `task_id`, or starting a task, with a precondition.
fn send(text: &str, task_id: Option<&str>, generation: Option<i64>) -> SendMessageRequest {
    let mut message = Message::new(Role::User, vec![Part::text(text)]);
    message.task_id = task_id.map(str::to_owned);
    let mut configuration = SendMessageConfiguration::default();
    configuration.if_generation_match = generation;
    SendMessageRequest::new(message).with_configuration(configuration)
}

fn task(response: SendMessageResponse) -> Task {
    match response {
        SendMessageResponse::Task(task) => task,
        other => panic!("expected a task, got {other:?}"),
    }
}

/// Starts a task that asks for input: its id and generation.
async fn ask(handler: &DefaultRequestHandler, ctx: &CallContext) -> (String, i64) {
    let response = handler.send_message(ctx, send("start", None, None));
    let task = task(response.await.unwrap());
    assert_eq!(task.status.state, TaskState::InputRequired);
    (task.id, task.generation.unwrap_or(0))
}

fn assert_mismatch(error: &A2AError, id: &str, expected: i64, current: i64) {
    let want = A2AError::task_generation_mismatch(id, expected, current);
    assert_eq!(
        (error.code, &error.message, &error.details),
        (want.code, &want.message, &want.details)
    );
}

/// Two clients answer a task with one generation, through `a` and `b`, after
/// `arm`. The winner's turn holds until released, so the loser ends first.
async fn race(
    a: Arc<DefaultRequestHandler>,
    b: Arc<DefaultRequestHandler>,
    executor: Turns,
    arm: impl FnOnce(),
) {
    let (id, generation) = ask(&a, &v1_1()).await;
    arm();
    let answer = |handler: Arc<DefaultRequestHandler>, text: &'static str| {
        let id = id.clone();
        tokio::spawn(async move {
            let request = send(text, Some(&id), Some(generation));
            handler.send_message(&v1_1(), request).await
        })
    };
    let (loser, winner) = match select(answer(a, "A"), answer(b, "B")).await {
        Either::Left((first, other)) | Either::Right((first, other)) => (first, other),
    };
    let error = loser.unwrap().expect_err("the second answer is refused");
    assert_mismatch(&error, &id, generation, generation + 1);

    executor.release.unwrap().notify_one();
    let winner = timeout(Duration::from_secs(5), winner).await.unwrap();
    assert_eq!(
        task(winner.unwrap().unwrap()).status.state,
        TaskState::Completed
    );
    assert_eq!(
        executor.calls.lock().unwrap().len(),
        2,
        "start and one answer"
    );
}

fn held() -> Turns {
    Turns {
        release: Some(Arc::default()),
        ..Turns::default()
    }
}

// One process: the admission lock orders the two answers, and the second
// finds the first's message.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_answers_with_one_generation_in_one_handler() {
    let executor = held();
    let handler = Arc::new(DefaultRequestHandler::new(
        executor.clone(),
        InMemoryTaskStore::new(),
    ));
    race(handler.clone(), handler, executor, || {}).await;
}

/// A store shared by two handlers. Its next `armed` updates wait for each
/// other, so both handlers have read the task before either writes.
#[derive(Clone)]
struct SharedStore {
    inner: Arc<InMemoryTaskStore>,
    barrier: Arc<Barrier>,
    armed: Arc<AtomicUsize>,
}

#[async_trait]
impl TaskStore for SharedStore {
    async fn create(&self, task: &Task) -> Result<TaskVersion, A2AError> {
        self.inner.create(task).await
    }
    async fn update(&self, task: &Task, expected: TaskVersion) -> Result<TaskVersion, A2AError> {
        // Takes one of the armed waits, if any is left.
        let mut armed = self.armed.load(Ordering::SeqCst);
        while armed > 0 {
            let next = armed - 1;
            match self
                .armed
                .compare_exchange(armed, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => break,
                Err(seen) => armed = seen,
            }
        }
        if armed > 0 {
            self.barrier.wait().await;
        }
        self.inner.update(task, expected).await
    }
    async fn get(&self, task_id: &str) -> Result<Option<StoredTask>, A2AError> {
        self.inner.get(task_id).await
    }
    async fn list(
        &self,
        req: &ListTasksRequest,
        order: TaskOrder,
    ) -> Result<ListTasksResponse, A2AError> {
        self.inner.list(req, order).await
    }
    async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
        self.inner.begin_cancel(task_id).await
    }
}

// Two processes: each handler checks the generation and writes over the
// version it read. Both pass the check; the store's compare-and-swap lets one
// write, and the other's retry reads the task again and finds the mismatch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_answers_with_one_generation_in_two_handlers() {
    let store = SharedStore {
        inner: Arc::new(InMemoryTaskStore::new()),
        barrier: Arc::new(Barrier::new(2)),
        armed: Arc::default(),
    };
    let executor = held();
    let handler = || Arc::new(DefaultRequestHandler::new(executor.clone(), store.clone()));
    let arm = || store.armed.store(2, Ordering::SeqCst);
    race(handler(), handler(), executor.clone(), arm).await;
}

// A stale generation is a mismatch before any other refusal; a new task and a
// 1.0 caller ignore it.
#[tokio::test]
async fn a_stale_generation_is_refused_only_where_it_applies() {
    let handler = DefaultRequestHandler::new(Turns::default(), InMemoryTaskStore::new());
    let ctx = v1_1();
    let (id, generation) = ask(&handler, &ctx).await;
    let answer = |generation| send("A", Some(&id), Some(generation));

    let error = handler
        .send_streaming_message(&ctx, answer(generation + 5))
        .await
        .err()
        .expect("a stale stream is refused before it opens");
    assert_mismatch(&error, &id, generation + 5, generation);
    let done = task(
        handler
            .send_message(&ctx, answer(generation))
            .await
            .unwrap(),
    );
    assert_eq!(done.status.state, TaskState::Completed);
    let current = done.generation.unwrap();

    // The task is now terminal: refused as stale first, as ended at the
    // current generation.
    let error = handler.send_message(&ctx, answer(generation)).await;
    assert_mismatch(&error.unwrap_err(), &id, generation, current);
    let error = handler.send_message(&ctx, answer(current)).await;
    assert_eq!(error.unwrap_err().code, error_code::UNSUPPORTED_OPERATION);
    let error = handler
        .send_message(&ctx, send("A", Some("nope"), Some(1)))
        .await;
    assert_eq!(error.unwrap_err().code, error_code::TASK_NOT_FOUND);

    // A task the message creates has no generation to compare.
    let created = handler.send_message(&ctx, send("start", None, Some(99)));
    assert_eq!(
        task(created.await.unwrap()).status.state,
        TaskState::InputRequired
    );
    // 1.0 has no such field: a 1.0 caller is served as before.
    let v1_0 = CallContext::default();
    let (id, _) = ask(&handler, &v1_0).await;
    let answered = handler.send_message(&v1_0, send("A", Some(&id), Some(99)));
    assert_eq!(
        task(answered.await.unwrap()).status.state,
        TaskState::Completed
    );
}

// The precondition and its error on the wire: JSON-RPC -32010, REST 409
// ABORTED, both with the generations in the `ErrorInfo`.
#[cfg(feature = "unstable-1-1")]
#[tokio::test]
async fn a_stale_generation_is_refused_on_jsonrpc_and_rest() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    let handler = Arc::new(
        DefaultRequestHandler::new(Turns::default(), InMemoryTaskStore::new())
            .with_protocol_versions([A2AVersion::V1_0, A2AVersion::V1_1]),
    );
    let (id, generation) = ask(&handler, &v1_1()).await;
    let request = json!({
        "message": {"messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "A"}], "taskId": id},
        "configuration": {"ifGenerationMatch": (generation + 1).to_string()}
    });
    let post = |app: axum::Router, uri: &str, body: Value| {
        let request = Request::post(uri)
            .header("content-type", "application/json")
            .header("a2a-version", "1.1")
            .body(Body::from(body.to_string()))
            .unwrap();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        }
    };
    // REST adds a timestamp to the metadata.
    let generations = |info: &Value| {
        assert_eq!(info["reason"], "TASK_GENERATION_MISMATCH");
        let metadata = &info["metadata"];
        let want = [
            id.clone(),
            (generation + 1).to_string(),
            generation.to_string(),
        ];
        let keys = ["taskId", "expectedGeneration", "currentGeneration"];
        assert_eq!(
            keys.map(|key| metadata[key].as_str().unwrap().to_owned()),
            want
        );
    };

    let rpc = json!({"jsonrpc": "2.0", "id": 1, "method": "SendMessage", "params": request});
    let app = a2a_server::jsonrpc::jsonrpc_router(handler.clone());
    let (_, body) = post(app, "/", rpc).await;
    assert_eq!(body["error"]["code"], error_code::TASK_GENERATION_MISMATCH);
    generations(body["error"]["data"].as_array().unwrap().last().unwrap());

    let app = a2a_server::rest::rest_router(handler.clone());
    let (status, body) = post(app, "/message:send", request).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["status"], "ABORTED");
    generations(&body["error"]["details"][0]);
}
