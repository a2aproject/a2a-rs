// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Push delivery off the write path, based on the push worker in #398.
//!
//! Each (task, config) pair is a lane: a bounded FIFO queue drained by its own
//! task, so a slow webhook delays only its own lane.

use super::HttpPushSender;
use crate::compat;
use a2a::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::mpsc::error::SendError;
use tokio::sync::{Semaphore, mpsc, watch};

/// How often an idle lane rechecks whether a writer gave up mid-send.
const IDLE_RECHECK: Duration = Duration::from_secs(1);

/// Sends of one push, and the pause after the first, doubled after each (§13.2).
const ATTEMPTS: u32 = 3;
const RETRY_PAUSE: Duration = Duration::from_millis(200);

type LaneKey = (TaskId, String);

struct Job {
    config: TaskPushNotificationConfig,
    event: Arc<StreamResponse>,
}

#[derive(Default)]
struct Lane {
    // Set while a delivery task runs. Writers clone it under the lock.
    queue: Option<Arc<mpsc::Sender<Job>>>,
    // Consecutive failed deliveries, kept across delivery tasks.
    failures: u32,
}

/// Delivers push notifications in the background, in order per (task, config).
pub(crate) struct PushWorker {
    shared: Arc<Shared>,
}

struct Shared {
    sender: HttpPushSender,
    lanes: Mutex<HashMap<LaneKey, Lane>>,
    permits: Semaphore,
    live: watch::Sender<usize>,
}

impl PushWorker {
    pub(crate) fn new(sender: HttpPushSender) -> Self {
        let permits = Semaphore::new(sender.max_concurrent_deliveries().max(1));
        PushWorker {
            shared: Arc::new(Shared {
                sender,
                lanes: Mutex::default(),
                permits,
                live: watch::Sender::new(0),
            }),
        }
    }

    /// Queues `event` for each config. Waits while a config's queue is full,
    /// so nothing is dropped.
    pub(crate) async fn enqueue(
        &self,
        task_id: &str,
        configs: Vec<TaskPushNotificationConfig>,
        event: &StreamResponse,
    ) {
        let event = Arc::new(event.clone());
        for config in configs {
            let key = (task_id.to_owned(), config_key(&config));
            let mut job = Job {
                config,
                event: event.clone(),
            };
            loop {
                let queue = self.shared.queue(&key);
                match queue.send(job).await {
                    Ok(()) => break,
                    // The lane's task ended without retiring (it panicked).
                    Err(SendError(back)) => {
                        self.shared.discard(&key, &queue);
                        job = back;
                    }
                }
            }
        }
    }

    /// Forgets the failures counted for a config, so delivery resumes.
    pub(crate) fn reset(&self, task_id: &str, config_id: &str) {
        self.shared
            .forget(&(task_id.to_owned(), config_id.to_owned()));
    }

    /// Waits until every queued event was attempted, or `deadline` passes.
    pub(crate) async fn drain(&self, deadline: Duration) -> bool {
        let mut live = self.shared.live.subscribe();
        tokio::time::timeout(deadline, live.wait_for(|lanes| *lanes == 0))
            .await
            .is_ok()
    }
}

fn config_key(config: &TaskPushNotificationConfig) -> String {
    config.id.clone().unwrap_or_else(|| config.url.clone())
}

fn is_terminal(event: &StreamResponse) -> bool {
    match event {
        StreamResponse::Task(task) => task.status.state.is_terminal(),
        StreamResponse::StatusUpdate(update) => update.status.state.is_terminal(),
        _ => false,
    }
}

impl Shared {
    fn lanes(&self) -> MutexGuard<'_, HashMap<LaneKey, Lane>> {
        self.lanes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The lane's queue, starting its delivery task if none runs.
    fn queue(self: &Arc<Self>, key: &LaneKey) -> Arc<mpsc::Sender<Job>> {
        let mut lanes = self.lanes();
        let lane = lanes.entry(key.clone()).or_default();
        if let Some(queue) = &lane.queue {
            return queue.clone();
        }
        let (queue, jobs) = mpsc::channel(self.sender.queue_capacity().max(1));
        let queue = Arc::new(queue);
        lane.queue = Some(queue.clone());
        self.live.send_modify(|live| *live += 1);
        tokio::spawn(run_lane(self.clone(), key.clone(), jobs));
        queue
    }

    fn discard(&self, key: &LaneKey, queue: &Arc<mpsc::Sender<Job>>) {
        if let Some(lane) = self.lanes().get_mut(key) {
            if lane.queue.as_ref().is_some_and(|q| Arc::ptr_eq(q, queue)) {
                lane.queue = None;
            }
        }
    }

    /// Ends the lane's task if no job is queued and no writer holds the
    /// queue. Writers clone it under the same lock, so none can race this.
    fn retire(&self, key: &LaneKey, jobs: &mpsc::Receiver<Job>) -> bool {
        let mut lanes = self.lanes();
        // Only `retire` removes the entry of a lane whose task runs.
        let lane = lanes.get_mut(key).expect("a running lane has an entry");
        let held = lane
            .queue
            .as_ref()
            .is_some_and(|q| Arc::strong_count(q) > 1);
        if held || !jobs.is_empty() {
            return false;
        }
        lane.queue = None;
        if lane.failures == 0 {
            lanes.remove(key);
        }
        true
    }

    fn forget(&self, key: &LaneKey) {
        let mut lanes = self.lanes();
        if let Some(lane) = lanes.get_mut(key) {
            lane.failures = 0;
            if lane.queue.is_none() {
                lanes.remove(key);
            }
        }
    }

    fn stopped(&self, key: &LaneKey) -> bool {
        let max = self.sender.max_consecutive_failures();
        max > 0 && self.lanes().get(key).is_some_and(|l| l.failures >= max)
    }

    fn record(&self, key: &LaneKey, outcome: Result<(), A2AError>) {
        let mut lanes = self.lanes();
        let lane = lanes.get_mut(key).expect("a running lane has an entry");
        match outcome {
            Ok(()) => lane.failures = 0,
            Err(error) => {
                lane.failures += 1;
                let (task_id, config_id) = key;
                tracing::warn!(
                    %task_id, %config_id, failures = lane.failures, %error,
                    "push delivery failed"
                );
                if lane.failures == self.sender.max_consecutive_failures() {
                    tracing::warn!(
                        %task_id, %config_id,
                        "stopped pushing to this config after consecutive failures"
                    );
                }
            }
        }
    }

    /// Sends again when the endpoint was not reached: a connection the
    /// receiver closed while idle fails the first push sent on it (§13.2).
    /// The lane waits, so the order holds.
    async fn send(
        &self,
        config: &TaskPushNotificationConfig,
        payload: StreamResponse,
    ) -> Result<(), A2AError> {
        let mut pause = RETRY_PAUSE;
        for attempt in 1.. {
            let permit = self.permits.acquire().await;
            let outcome = self.sender.send_once(config, payload.clone()).await;
            drop(permit);
            match outcome {
                Err(failure) if failure.retry && attempt < ATTEMPTS => {
                    let error = &failure.error;
                    tracing::debug!(attempt, %error, "push not delivered; sending again");
                    tokio::time::sleep(pause).await;
                    pause *= 2;
                }
                outcome => return outcome.map_err(|failure| failure.error),
            }
        }
        unreachable!("the loop returns on its last attempt")
    }

    async fn deliver(&self, key: &LaneKey, job: Job) {
        // Shaped for the config's version; that version may have no such event.
        let payload = compat::push_event((*job.event).clone(), compat::push_version(&job.config));
        if let Some(payload) = payload.filter(|_| !self.stopped(key)) {
            let outcome = self.send(&job.config, payload).await;
            self.record(key, outcome);
        }
        // Nothing follows a terminal event, so its failures need not be kept.
        if is_terminal(&job.event) {
            self.forget(key);
        }
    }
}

/// Counts a lane's task as live until it ends, panics included.
struct Live(Arc<Shared>);

impl Drop for Live {
    fn drop(&mut self) {
        self.0.live.send_modify(|live| *live -= 1);
    }
}

async fn run_lane(shared: Arc<Shared>, key: LaneKey, mut jobs: mpsc::Receiver<Job>) {
    let _live = Live(shared.clone());
    loop {
        let job = match jobs.try_recv() {
            Ok(job) => job,
            // Nothing queued: end, unless a writer still holds the queue.
            Err(_) if shared.retire(&key, &jobs) => return,
            Err(_) => match tokio::time::timeout(IDLE_RECHECK, jobs.recv()).await {
                Ok(Some(job)) => job,
                // Idle for a while, or the queue closed: check again.
                _ => continue,
            },
        };
        shared.deliver(&key, job).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HttpPushSenderConfig;
    use crate::test_util::install_crypto_provider;
    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use futures::FutureExt;

    type Seen = mpsc::UnboundedReceiver<(String, StreamResponse)>;

    struct Hook {
        seen: mpsc::UnboundedSender<(String, StreamResponse)>,
        gate: Semaphore,
    }

    /// `/ok` answers 200, `/fail` 500, `/hang` never, `/gate` once a permit
    /// is added. Each records the event first.
    async fn hook(
        State(hook): State<Arc<Hook>>,
        Path(name): Path<String>,
        body: axum::body::Bytes,
    ) -> StatusCode {
        let event = serde_json::from_slice(&body).unwrap();
        hook.seen.send((name.clone(), event)).unwrap();
        match name.as_str() {
            "fail" => StatusCode::INTERNAL_SERVER_ERROR,
            "hang" => std::future::pending().await,
            "gate" => {
                hook.gate.acquire().await.unwrap().forget();
                StatusCode::OK
            }
            _ => StatusCode::OK,
        }
    }

    async fn start_hook() -> (String, Seen, Arc<Hook>) {
        let (seen, receiver) = mpsc::unbounded_channel();
        let state = Arc::new(Hook {
            seen,
            gate: Semaphore::new(0),
        });
        let app = axum::Router::new()
            .route("/{name}", axum::routing::post(hook))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        (format!("http://{address}"), receiver, state)
    }

    fn worker(config: HttpPushSenderConfig) -> PushWorker {
        install_crypto_provider();
        PushWorker::new(HttpPushSender::new(Some(HttpPushSenderConfig {
            validate_urls: false,
            ..config
        })))
    }

    fn config(base: &str, name: &str) -> TaskPushNotificationConfig {
        TaskPushNotificationConfig::new("t1", format!("{base}/{name}")).with_id(name)
    }

    fn event(seq: u64, state: TaskState) -> StreamResponse {
        StreamResponse::StatusUpdate(
            TaskStatusUpdateEvent::new("t1", "c1", TaskStatus::new(state))
                .with_metadata([("seq".to_string(), serde_json::json!(seq))].into()),
        )
    }

    fn seq(event: &StreamResponse) -> u64 {
        let json = serde_json::to_value(event).unwrap();
        let seq = json.pointer("/statusUpdate/metadata/seq");
        seq.and_then(serde_json::Value::as_u64)
            .expect("a status update with a seq")
    }

    async fn next(seen: &mut Seen) -> (String, u64) {
        let (name, event) = tokio::time::timeout(Duration::from_secs(5), seen.recv())
            .await
            .expect("no push arrived")
            .unwrap();
        (name, seq(&event))
    }

    fn count(seen: &mut Seen) -> usize {
        std::iter::from_fn(|| seen.try_recv().ok()).count()
    }

    #[tokio::test]
    async fn test_delivers_in_order_per_config_and_concurrently_across_configs() {
        let (base, mut seen, _hook) = start_hook().await;
        let worker = worker(HttpPushSenderConfig::default());
        let configs = vec![config(&base, "hang"), config(&base, "ok")];
        for n in 0..5 {
            let event = event(n, TaskState::Working);
            worker.enqueue("t1", configs.clone(), &event).await;
        }
        let mut ok = Vec::new();
        while ok.len() < 5 {
            match next(&mut seen).await {
                (name, n) if name == "ok" => ok.push(n),
                (_, n) => assert_eq!(n, 0, "the hung lane went on"),
            }
        }
        assert_eq!(ok, [0, 1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn test_a_webhook_is_shaped_for_its_config_version() {
        let (base, mut seen, _hook) = start_hook().await;
        let worker = worker(HttpPushSenderConfig::default());
        let mut v1_1 = config(&base, "v1_1");
        v1_1.protocol_version = Some("1.1".into());
        let configs = vec![config(&base, "v1_0"), v1_1];
        let message = Message::new(Role::User, vec![Part::text("more")]);
        let input = StreamResponse::MessageUpdate(TaskMessageUpdateEvent::new("t1", "c1", message));
        let mut update =
            TaskStatusUpdateEvent::new("t1", "c1", TaskStatus::new(TaskState::Working));
        update.generation = Some(2);
        let status = StreamResponse::StatusUpdate(update);
        worker.enqueue("t1", configs.clone(), &input).await;
        worker.enqueue("t1", configs, &status).await;

        let mut by_config: HashMap<String, Vec<StreamResponse>> = HashMap::new();
        for _ in 0..3 {
            let (name, event) = tokio::time::timeout(Duration::from_secs(5), seen.recv())
                .await
                .expect("no push arrived")
                .unwrap();
            by_config.entry(name).or_default().push(event);
        }
        // A 1.0 webhook gets no message update, and no generation.
        let stripped = compat::event(status.clone(), A2AVersion::V1_0).unwrap();
        assert_eq!(by_config["v1_0"], [stripped]);
        assert_eq!(by_config["v1_1"], [input, status]);
    }

    #[tokio::test]
    async fn test_a_full_queue_makes_the_writer_wait() {
        let (base, mut seen, hook) = start_hook().await;
        let worker = worker(HttpPushSenderConfig {
            queue_capacity: 1,
            ..Default::default()
        });
        let configs = vec![config(&base, "gate")];
        let working = |n| event(n, TaskState::Working);
        worker.enqueue("t1", configs.clone(), &working(0)).await;
        assert_eq!(next(&mut seen).await, ("gate".into(), 0));
        // 0 is in flight, 1 fills the queue, so 2 waits.
        worker.enqueue("t1", configs.clone(), &working(1)).await;
        let third = working(2);
        let mut waiting = Box::pin(worker.enqueue("t1", configs.clone(), &third));
        assert!((&mut waiting).now_or_never().is_none());
        hook.gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("the writer stayed blocked");
        hook.gate.add_permits(2);
        assert_eq!(next(&mut seen).await, ("gate".into(), 1));
        assert_eq!(next(&mut seen).await, ("gate".into(), 2));
    }

    #[tokio::test]
    async fn test_stops_after_consecutive_failures_until_reset() {
        // Lanes run on this test's thread, so they log through this.
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_test_writer()
            .finish();
        let _log = tracing::subscriber::set_default(subscriber);
        let (base, mut seen, _hook) = start_hook().await;
        let worker = worker(HttpPushSenderConfig {
            max_consecutive_failures: 2,
            ..Default::default()
        });
        let configs = vec![config(&base, "fail")];
        let push = |n| {
            let configs = configs.clone();
            let worker = &worker;
            async move {
                worker
                    .enqueue("t1", configs, &event(n, TaskState::Working))
                    .await;
                assert!(worker.drain(Duration::from_secs(5)).await);
            }
        };
        for n in 0..4 {
            push(n).await;
        }
        assert_eq!(count(&mut seen), 2);
        worker.reset("t1", "fail");
        push(4).await;
        assert_eq!(count(&mut seen), 1);
        // A stopped lane keeps its count until the task ends.
        push(5).await;
        push(6).await;
        assert_eq!(count(&mut seen), 1);
        assert_eq!(worker.shared.lanes().len(), 1);
        let canceled = event(7, TaskState::Canceled);
        worker.enqueue("t1", configs.clone(), &canceled).await;
        assert!(worker.drain(Duration::from_secs(5)).await);
        assert_eq!(count(&mut seen), 0);
        assert!(worker.shared.lanes().is_empty());
    }

    #[tokio::test]
    async fn test_a_dead_lane_is_replaced() {
        let (base, mut seen, _hook) = start_hook().await;
        let worker = worker(HttpPushSenderConfig::default());
        // A lane whose task ended without retiring: its queue has no receiver.
        let (dead, _) = mpsc::channel(1);
        let lane = Lane {
            queue: Some(Arc::new(dead)),
            failures: 0,
        };
        let key = ("t1".to_owned(), "ok".to_owned());
        worker.shared.lanes().insert(key, lane);
        let configs = vec![config(&base, "ok")];
        worker
            .enqueue("t1", configs, &event(0, TaskState::Working))
            .await;
        assert_eq!(next(&mut seen).await, ("ok".into(), 0));
        assert!(worker.drain(Duration::from_secs(5)).await);
        assert!(worker.shared.lanes().is_empty());
    }

    // A writer that lost a race on a dead queue leaves the lane alone.
    #[test]
    fn test_discard_leaves_a_missing_or_newer_queue_alone() {
        let worker = worker(HttpPushSenderConfig::default());
        let key = ("t1".to_owned(), "ok".to_owned());
        let old = Arc::new(mpsc::channel(1).0);
        worker.shared.discard(&key, &old);
        assert!(worker.shared.lanes().is_empty());
        let new = Arc::new(mpsc::channel(1).0);
        let lane = Lane {
            queue: Some(new.clone()),
            failures: 0,
        };
        worker.shared.lanes().insert(key.clone(), lane);
        worker.shared.discard(&key, &old);
        let lanes = worker.shared.lanes();
        assert!(
            lanes[&key]
                .queue
                .as_ref()
                .is_some_and(|q| Arc::ptr_eq(q, &new))
        );
    }

    #[tokio::test]
    async fn test_a_lane_waits_for_a_writer_mid_send() {
        let (base, mut seen, _hook) = start_hook().await;
        let worker = worker(HttpPushSenderConfig::default());
        // A writer that took the lane's queue and has not sent yet.
        let key = ("t1".to_owned(), "ok".to_owned());
        let held = worker.shared.queue(&key);
        // Long enough for the idle lane to recheck at least once.
        tokio::time::sleep(IDLE_RECHECK + Duration::from_millis(200)).await;
        assert!(!worker.drain(Duration::ZERO).await, "the lane retired");
        let job = Job {
            config: config(&base, "ok"),
            event: Arc::new(event(0, TaskState::Working)),
        };
        assert!(held.send(job).await.is_ok());
        assert_eq!(next(&mut seen).await, ("ok".into(), 0));
        drop(held);
        assert!(worker.drain(Duration::from_secs(5)).await);
        assert!(worker.shared.lanes().is_empty());
    }

    #[tokio::test]
    async fn test_drain_waits_for_queued_deliveries() {
        let (base, mut seen, hook) = start_hook().await;
        let worker = worker(HttpPushSenderConfig::default());
        assert!(worker.drain(Duration::ZERO).await);
        let configs = vec![config(&base, "gate"), config(&base, "ok")];
        for n in 0..2 {
            let event = event(n, TaskState::Working);
            worker.enqueue("t1", configs.clone(), &event).await;
        }
        assert!(!worker.drain(Duration::ZERO).await);
        hook.gate.add_permits(2);
        assert!(worker.drain(Duration::from_secs(5)).await);
        assert_eq!(count(&mut seen), 4);
        assert!(worker.shared.lanes().is_empty());
    }

    /// A webhook whose keep-alive timeout fires as a request arrives: it
    /// answers the first request, reads the second and closes the connection
    /// with no reply, and answers every other one.
    async fn start_closing_hook() -> (String, Seen) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (seen, receiver) = mpsc::unbounded_channel();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (seen, requests) = (seen.clone(), requests.clone());
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    loop {
                        let mut chunk = [0; 4096];
                        let read = stream.read(&mut chunk).await.unwrap_or(0);
                        if read == 0 {
                            return;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                        let Some(head) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
                            continue;
                        };
                        let text = String::from_utf8_lossy(&buffer[..head]).to_lowercase();
                        let length = text
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buffer.len() < head + 4 + length {
                            continue;
                        }
                        let body: Vec<u8> =
                            buffer.drain(..head + 4 + length).skip(head + 4).collect();
                        let event = serde_json::from_slice(&body).unwrap();
                        seen.send(("closing".to_owned(), event)).unwrap();
                        if requests.fetch_add(1, Ordering::SeqCst) == 1 {
                            return;
                        }
                        let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
                        stream.write_all(reply).await.unwrap();
                    }
                });
            }
        });
        (format!("http://{address}/closing"), receiver)
    }

    #[tokio::test]
    async fn test_a_push_lost_to_a_closed_connection_is_sent_again() {
        let (url, mut seen) = start_closing_hook().await;
        let worker = worker(HttpPushSenderConfig::default());
        let configs = vec![TaskPushNotificationConfig::new("t1", url).with_id("closing")];
        let push = |n| {
            let (worker, configs) = (&worker, configs.clone());
            async move {
                worker
                    .enqueue("t1", configs, &event(n, TaskState::Working))
                    .await
            }
        };
        push(0).await;
        assert_eq!(next(&mut seen).await.1, 0);
        // Let the connection back into the pool, where the next push reuses it.
        tokio::time::sleep(Duration::from_millis(100)).await;
        push(1).await;
        // The closed attempt, then the one that gets through.
        assert_eq!(next(&mut seen).await.1, 1);
        assert_eq!(next(&mut seen).await.1, 1);
        assert!(worker.drain(Duration::from_secs(5)).await);
        assert!(worker.shared.lanes().is_empty(), "the failure was kept");
    }
}
