// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Waiting for a task to change, and keeping a subscription going, with the
//! task's generation (A2A 1.1, §3.2.7).
//!
//! A task whose generation is 0 or unset belongs to a server that has none
//! (§3.2.7). So does one that sends a 0 or the same generation twice in a
//! row, and a client that speaks 1.0. The helpers here do not use generations
//! for it: no long-poll and no resume.

use std::time::Duration;

use a2a::*;
use futures::StreamExt;
use futures::stream::BoxStream;
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::client::A2AClient;
use crate::transport::Transport;

/// A long-poll answered sooner than this was not held by the server.
const MIN_HOLD: Duration = Duration::from_secs(1);

/// How long [`A2AClient::subscribe_resuming`] and
/// [`A2AClient::wait_for_change`] wait between attempts.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// The failures in a row after which a resumed stream gives up, and
    /// [`wait_for_change`](A2AClient::wait_for_change) returns the error of
    /// its read. A connection that delivers an event, or stays open for a
    /// second, starts the count again.
    pub max_retries: u32,
    /// The wait before the first retry. Each later one doubles it.
    pub initial_backoff: Duration,
    /// The longest wait between two attempts.
    pub max_backoff: Duration,
    /// The share of each wait, in percent (up to 100), that is cut at random,
    /// so clients that lost the same server do not come back in step.
    pub jitter_percent: u8,
}

impl RetryPolicy {
    /// A policy with these settings, and a wait cut by up to 20% at random.
    pub fn new(max_retries: u32, initial_backoff: Duration, max_backoff: Duration) -> Self {
        RetryPolicy {
            max_retries,
            initial_backoff,
            max_backoff,
            jitter_percent: 20,
        }
    }

    /// Cut each wait by up to `percent` (at most 100) at random. 0 makes the
    /// waits exact.
    pub fn with_jitter_percent(mut self, percent: u8) -> Self {
        self.jitter_percent = percent.min(100);
        self
    }

    /// The longest wait before attempt `attempt`, counted from 1.
    fn backoff(&self, attempt: u32) -> Duration {
        let doublings = attempt.saturating_sub(1).min(16);
        self.initial_backoff
            .saturating_mul(1 << doublings)
            .min(self.max_backoff)
    }

    /// The wait before attempt `attempt`: the backoff, less a random share.
    fn wait(&self, attempt: u32) -> Duration {
        let longest = self.backoff(attempt);
        let spread = longest
            .as_nanos()
            .saturating_mul(u128::from(self.jitter_percent.min(100)))
            / 100;
        // The low bits of a v7 UUID are random.
        let random = u128::from(Uuid::now_v7().as_u128() as u64);
        let cut = random % (spread + 1);
        longest.saturating_sub(Duration::from_nanos(u64::try_from(cut).unwrap_or(u64::MAX)))
    }
}

impl Default for RetryPolicy {
    /// Five retries, from 200 ms up to 5 s, each wait cut by up to 20%.
    fn default() -> Self {
        RetryPolicy::new(5, Duration::from_millis(200), Duration::from_secs(5))
    }
}

/// The generation a task, status, artifact or message update carries, if the
/// event is of a kind that has the field.
fn carried_generation(event: &StreamResponse) -> Option<Option<i64>> {
    match event {
        StreamResponse::Task(task) => Some(task.generation),
        StreamResponse::StatusUpdate(update) => Some(update.generation),
        StreamResponse::ArtifactUpdate(update) => Some(update.generation),
        StreamResponse::MessageUpdate(update) => Some(update.generation),
        _ => None,
    }
}

fn ends_task(event: &StreamResponse) -> bool {
    match event {
        StreamResponse::Task(task) => task.status.state.is_terminal(),
        StreamResponse::StatusUpdate(update) => update.status.state.is_terminal(),
        _ => false,
    }
}

impl<T: Transport> A2AClient<T> {
    /// A generation to use, if the helpers should: not 0, and a client that
    /// speaks 1.1.
    fn generation_in_use(&self, generation: Option<i64>) -> Option<i64> {
        generation
            .filter(|generation| *generation != 0)
            .filter(|_| self.version() >= A2AVersion::V1_1)
    }

    /// Waits until the task moves past `generation`, or ends, and returns it.
    ///
    /// This is a `GetTask` with `currentGeneration`, asked again each time
    /// the server returns the task unchanged at its timeout. A server that
    /// answers an unchanged task at once is not held on: the next attempt
    /// then waits as the client's [`RetryPolicy`] says. So does a read that
    /// fails with an internal error, as a dropped connection does: it is
    /// asked again after the same wait, and its error is returned once the
    /// retries in a row are used up. Any other error is returned at once.
    /// `Ok(None)` means `cancel` was triggered.
    ///
    /// With no generation (`None` or 0), or on a client that speaks 1.0,
    /// there is nothing to wait for: the task is read once and returned.
    pub async fn wait_for_change(
        &self,
        task_id: &str,
        generation: Option<i64>,
        cancel: &CancellationToken,
    ) -> Result<Option<Task>, A2AError> {
        let generation = self.generation_in_use(generation);
        let (mut quick, mut failures) = (0, 0);
        loop {
            let mut request = GetTaskRequest::new(task_id);
            request.current_generation = generation;
            let asked = Instant::now();
            let read = tokio::select! {
                _ = cancel.cancelled() => return Ok(None),
                read = self.get_task(&request) => read,
            };
            let task = match read {
                Ok(task) => task,
                Err(error) if generation.is_some() && error.code == error_code::INTERNAL_ERROR => {
                    failures += 1;
                    if failures > self.retry_policy().max_retries {
                        return Err(error);
                    }
                    tokio::select! {
                        _ = cancel.cancelled() => return Ok(None),
                        _ = sleep(self.retry_policy().wait(failures)) => {}
                    }
                    continue;
                }
                Err(error) => return Err(error),
            };
            failures = 0;
            if generation.is_none()
                || task.status.state.is_terminal()
                || task.generation != generation
            {
                return Ok(Some(task));
            }
            if asked.elapsed() >= MIN_HOLD {
                quick = 0;
                continue;
            }
            quick += 1;
            tokio::select! {
                _ = cancel.cancelled() => return Ok(None),
                _ = sleep(self.retry_policy().wait(quick)) => {}
            }
        }
    }

    /// Subscribes to a task, and goes on from where it left off when the
    /// connection drops.
    ///
    /// The first connection is made before this returns, and its failure is
    /// returned (SLIM RPC sends the call when the stream is first polled, so
    /// there the failure is the stream's first item, and is handled as one
    /// that comes later). After that, a connection that drops, or fails with an
    /// internal error, is replaced by one with `lastSeenGeneration` set to the
    /// last generation delivered, after a wait set by the client's
    /// [`RetryPolicy`]. An event whose generation was delivered already is
    /// skipped. An update that skips a generation was missed, or was not sent
    /// as an event: the task is read and delivered as a `Task`, and what it
    /// covers is not delivered again. The stream ends after the task's terminal
    /// state, with the last error once the retries are used up, or with any
    /// other error. If the
    /// task ended while the stream was down, the server refuses the new
    /// subscription, and the stream ends with the task as it is now.
    ///
    /// `last_seen_generation` is the hint for the first connection, such as
    /// the generation of a task read before. With no generation, or on a
    /// client that speaks 1.0, the stream does not resume: it is
    /// [`subscribe_to_task`](Self::subscribe_to_task), and a drop ends it
    /// with the error.
    pub async fn subscribe_resuming<'a>(
        &'a self,
        task_id: &str,
        last_seen_generation: Option<i64>,
    ) -> Result<BoxStream<'a, Result<StreamResponse, A2AError>>, A2AError> {
        let task_id = task_id.to_owned();
        let mut last = self.generation_in_use(last_seen_generation);
        let mut tracking = self.version() >= A2AVersion::V1_1;
        let mut request = SubscribeToTaskRequest::new(&task_id);
        request.last_seen_generation = last;
        let mut events = self.subscribe_to_task(&request).await?;

        Ok(Box::pin(async_stream::stream! {
            let mut failures = 0;
            loop {
                let opened = Instant::now();
                let mut previous = None;
                let mut failure = None;
                while let Some(item) = events.next().await {
                    let event = match item {
                        Ok(event) => event,
                        Err(error) => {
                            failure = Some(error);
                            break;
                        }
                    };
                    if let Some(carried) = carried_generation(&event) {
                        // A 0 or a repeat: the server has no generations.
                        if carried.is_none() || carried == previous {
                            tracking = false;
                        }
                        previous = carried;
                        if let (true, Some(generation)) = (tracking, carried) {
                            if last.is_some_and(|seen| generation <= seen) {
                                continue;
                            }
                            // An update more than one past the last was missed,
                            // or not sent as an event: read the task (§3.2.7).
                            let gap = last.is_some_and(|seen| generation > seen.saturating_add(1));
                            if gap && !matches!(event, StreamResponse::Task(_)) {
                                let read = self.get_task(&GetTaskRequest::new(&task_id)).await;
                                if let Ok(task) = read {
                                    failures = 0;
                                    let over = task.status.state.is_terminal();
                                    // A snapshot at the event or past it says all it does.
                                    let covers = task.generation.filter(|now| *now >= generation);
                                    last = Some(covers.unwrap_or(generation));
                                    yield Ok(StreamResponse::Task(task));
                                    if over {
                                        return;
                                    }
                                    if covers.is_some() {
                                        continue;
                                    }
                                }
                            }
                            last = Some(generation);
                        }
                    }
                    failures = 0;
                    let ended = ends_task(&event);
                    yield Ok(event);
                    if ended {
                        return;
                    }
                }
                if !tracking {
                    if let Some(error) = failure {
                        yield Err(error);
                    }
                    return;
                }
                // A quiet task's connection is cut now and then: one that was
                // held did not fail.
                if opened.elapsed() >= MIN_HOLD {
                    failures = 0;
                }

                // The connection is gone: connect again, or give up.
                events = loop {
                    if failure.as_ref().is_some_and(|e| e.code != error_code::INTERNAL_ERROR) {
                        // Refused: the task may have ended meanwhile.
                        match self.get_task(&GetTaskRequest::new(&task_id)).await {
                            Ok(task) if task.status.state.is_terminal() => {
                                yield Ok(StreamResponse::Task(task));
                            }
                            _ => {
                                if let Some(error) = failure {
                                    yield Err(error);
                                }
                            }
                        }
                        return;
                    }
                    failures += 1;
                    if failures > self.retry_policy().max_retries {
                        yield Err(failure.unwrap_or_else(|| {
                            A2AError::internal("the stream ended before the task did")
                        }));
                        return;
                    }
                    sleep(self.retry_policy().wait(failures)).await;
                    request.last_seen_generation = last;
                    match self.subscribe_to_task(&request).await {
                        Ok(next) => break next,
                        Err(error) => failure = Some(error),
                    }
                };
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::{Get, Item, Script, Sub};
    use std::time::Duration;

    fn task(state: TaskState, generation: Option<i64>) -> Task {
        let mut task = Task::new("t1", "c1", TaskStatus::new(state));
        task.generation = generation;
        task
    }

    fn status(state: TaskState, generation: Option<i64>) -> Item {
        let mut update = TaskStatusUpdateEvent::new("t1", "c1", TaskStatus::new(state));
        update.generation = generation;
        Ok(StreamResponse::StatusUpdate(update))
    }

    fn working(generation: i64) -> Item {
        status(TaskState::Working, Some(generation))
    }

    fn completed(generation: i64) -> Item {
        status(TaskState::Completed, Some(generation))
    }

    fn dropped() -> Item {
        Err(A2AError::internal("connection reset"))
    }

    fn scripted(
        gets: Vec<Get>,
        subs: Vec<Sub>,
    ) -> (Arc<Script>, A2AClient<crate::script::ScriptTransport>) {
        let (script, transport) = Script::new(gets, subs);
        let client = A2AClient::new(transport).with_version(A2AVersion::V1_1);
        (script, client)
    }

    use std::sync::Arc;

    const TIMEOUT: Duration = Duration::from_secs(30);

    async fn waited(
        client: &A2AClient<crate::script::ScriptTransport>,
        generation: Option<i64>,
    ) -> Task {
        client
            .wait_for_change("t1", generation, &CancellationToken::new())
            .await
            .unwrap()
            .expect("not cancelled")
    }

    /// What a stream delivers until it ends. A stream that stays open fails
    /// the test, on the paused clock, rather than hanging it.
    async fn collected(stream: BoxStream<'_, Item>) -> Vec<Item> {
        let all = stream.collect();
        tokio::time::timeout(Duration::from_secs(600), all)
            .await
            .expect("the stream ended")
    }

    /// The generations of what a stream delivered, `-1` for an error.
    async fn delivered(stream: BoxStream<'_, Item>) -> Vec<i64> {
        let items = collected(stream).await;
        items
            .into_iter()
            .map(|item| match item {
                Ok(event) => carried_generation(&event).flatten().unwrap_or(0),
                Err(_) => -1,
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn wait_returns_when_the_generation_passes() {
        let (script, client) = scripted(vec![Get::Task(task(TaskState::Working, Some(5)))], vec![]);
        let task = waited(&client, Some(4)).await;
        assert_eq!(task.generation, Some(5));
        assert_eq!(script.gets()[0].current_generation, Some(4));
    }

    /// An unchanged task at the server's timeout is asked about again, with no
    /// pause, as the server held the request.
    #[tokio::test(start_paused = true)]
    async fn wait_asks_again_after_a_timeout() {
        let unchanged = || Get::After(TIMEOUT, task(TaskState::Working, Some(4)));
        let (script, client) = scripted(
            vec![
                unchanged(),
                unchanged(),
                Get::Task(task(TaskState::Working, Some(5))),
            ],
            vec![],
        );
        let start = Instant::now();
        assert_eq!(waited(&client, Some(4)).await.generation, Some(5));
        assert_eq!(start.elapsed(), 2 * TIMEOUT);
        let asked: Vec<_> = script
            .gets()
            .iter()
            .map(|get| get.current_generation)
            .collect();
        assert_eq!(asked, [Some(4); 3]);
    }

    /// A server that answers at once is paced by the retry policy, not asked in
    /// a loop.
    #[tokio::test(start_paused = true)]
    async fn wait_paces_a_server_that_does_not_hold() {
        let unchanged = || Get::Task(task(TaskState::Working, Some(4)));
        let gets = vec![
            unchanged(),
            unchanged(),
            unchanged(),
            Get::Task(task(TaskState::Working, Some(5))),
        ];
        let (_, client) = scripted(gets, vec![]);
        let policy = RetryPolicy::new(5, Duration::from_millis(100), Duration::from_secs(1))
            .with_jitter_percent(0);
        let client = client.with_retry_policy(policy);
        let start = Instant::now();
        waited(&client, Some(4)).await;
        assert_eq!(start.elapsed(), Duration::from_millis(100 + 200 + 400));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_returns_the_error_of_a_failed_read() {
        let failure = Get::Fails(A2AError::task_not_found("t1"));
        let (_, client) = scripted(vec![failure], vec![]);
        let cancel = CancellationToken::new();
        let error = client.wait_for_change("t1", Some(4), &cancel).await;
        assert_eq!(error.unwrap_err().code, error_code::TASK_NOT_FOUND);
    }

    /// A read that fails with an internal error, as a dropped connection
    /// does, is asked again after the policy's wait.
    #[tokio::test(start_paused = true)]
    async fn wait_asks_again_after_a_failed_read() {
        let down = || Get::Fails(A2AError::internal("connection reset"));
        let gets = vec![down(), down(), Get::Task(task(TaskState::Working, Some(5)))];
        let (script, client) = scripted(gets, vec![]);
        let policy = RetryPolicy::new(5, Duration::from_millis(100), Duration::from_secs(1))
            .with_jitter_percent(0);
        let client = client.with_retry_policy(policy);
        let start = Instant::now();
        assert_eq!(waited(&client, Some(4)).await.generation, Some(5));
        assert_eq!(start.elapsed(), Duration::from_millis(100 + 200));
        assert_eq!(script.gets().len(), 3);
    }

    /// The retries are bounded, and a good read starts the count again.
    #[tokio::test(start_paused = true)]
    async fn wait_gives_up_after_its_retries() {
        let down = || Get::Fails(A2AError::internal("connection reset"));
        let unchanged = || Get::Task(task(TaskState::Working, Some(4)));
        let gets = vec![down(), down(), unchanged(), down(), down(), down()];
        let (script, client) = scripted(gets, vec![]);
        let policy = RetryPolicy::new(2, Duration::from_millis(100), Duration::from_secs(1))
            .with_jitter_percent(0);
        let client = client.with_retry_policy(policy);
        let cancel = CancellationToken::new();
        let error = client.wait_for_change("t1", Some(4), &cancel).await;
        assert_eq!(error.unwrap_err().message, "connection reset");
        assert_eq!(script.gets().len(), 6);
    }

    /// Only a long-poll is asked again: a plain read returns what failed.
    #[tokio::test(start_paused = true)]
    async fn wait_does_not_retry_a_plain_read() {
        let down = || Get::Fails(A2AError::internal("connection reset"));
        let (script, client) = scripted(vec![down()], vec![]);
        let cancel = CancellationToken::new();
        let error = client.wait_for_change("t1", None, &cancel).await;
        assert_eq!(error.unwrap_err().code, error_code::INTERNAL_ERROR);
        assert_eq!(script.gets().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_can_be_cancelled_between_retries() {
        let down = || Get::Fails(A2AError::internal("connection reset"));
        let (script, client) = scripted(vec![down()], vec![]);
        let cancel = CancellationToken::new();
        let waiting = client.wait_for_change("t1", Some(4), &cancel);
        let (waiting, ()) = tokio::join!(waiting, async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel.cancel();
        });
        assert!(waiting.unwrap().is_none());
        assert_eq!(script.gets().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_ends_with_the_task() {
        let (script, client) =
            scripted(vec![Get::Task(task(TaskState::Completed, Some(4)))], vec![]);
        let task = waited(&client, Some(4)).await;
        assert_eq!(task.status.state, TaskState::Completed);
        assert_eq!(script.gets().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_can_be_cancelled() {
        let (script, client) = scripted(vec![Get::Hangs], vec![]);
        let cancel = CancellationToken::new();
        let (waiting, ()) = tokio::join!(client.wait_for_change("t1", Some(4), &cancel), async {
            script.asked.notified().await;
            cancel.cancel();
        });
        assert!(waiting.unwrap().is_none());
    }

    /// With no generation to wait for, or no 1.1, the task is read once.
    #[tokio::test(start_paused = true)]
    async fn wait_does_not_long_poll_without_a_generation() {
        for generation in [None, Some(0)] {
            let (script, client) =
                scripted(vec![Get::Task(task(TaskState::Working, None))], vec![]);
            assert_eq!(waited(&client, generation).await.generation, None);
            assert_eq!(script.gets().len(), 1);
            assert_eq!(script.gets()[0].current_generation, None);
        }
        // A server that answers a generation with none has none: the answer ends the wait.
        let (script, client) = scripted(vec![Get::Task(task(TaskState::Working, None))], vec![]);
        assert_eq!(waited(&client, Some(4)).await.generation, None);
        assert_eq!(script.gets().len(), 1);

        let (script, transport) =
            Script::new(vec![Get::Task(task(TaskState::Working, Some(4)))], vec![]);
        let client = A2AClient::new(transport);
        assert_eq!(waited(&client, Some(4)).await.generation, Some(4));
        assert_eq!(script.gets()[0].current_generation, None);
    }

    /// A dropped connection is replaced by one that names the last generation
    /// delivered, and the task's end ends the stream.
    #[tokio::test(start_paused = true)]
    async fn resume_names_the_last_generation_seen() {
        let (script, client) = scripted(
            vec![],
            vec![
                Sub::Ends(vec![working(3), working(4), dropped()]),
                Sub::Ends(vec![working(5), completed(6)]),
            ],
        );
        let stream = client.subscribe_resuming("t1", None).await.unwrap();
        assert_eq!(delivered(stream).await, [3, 4, 5, 6,]);
        let asked: Vec<_> = script
            .subscribes()
            .iter()
            .map(|s| s.last_seen_generation)
            .collect();
        assert_eq!(asked, [None, Some(4)]);
    }

    /// What the new connection repeats is skipped, and nothing after it is lost.
    #[tokio::test(start_paused = true)]
    async fn resume_skips_what_it_delivered() {
        let (_, client) = scripted(
            vec![],
            vec![
                Sub::Ends(vec![working(3), working(4), dropped()]),
                Sub::Ends(vec![working(3), working(4), working(5), completed(6)]),
            ],
        );
        let stream = client.subscribe_resuming("t1", Some(2)).await.unwrap();
        assert_eq!(delivered(stream).await, [3, 4, 5, 6]);
    }

    /// A snapshot past the last generation is news, a snapshot at it is not.
    #[tokio::test(start_paused = true)]
    async fn resume_delivers_a_snapshot_only_when_it_is_ahead() {
        let snapshot = |generation| {
            Ok(StreamResponse::Task(task(
                TaskState::Working,
                Some(generation),
            )))
        };
        let (_, client) = scripted(
            vec![],
            vec![
                Sub::Ends(vec![working(3), dropped()]),
                Sub::Ends(vec![snapshot(3), dropped()]),
                Sub::Ends(vec![snapshot(9), completed(10)]),
            ],
        );
        let stream = client.subscribe_resuming("t1", Some(2)).await.unwrap();
        assert_eq!(delivered(stream).await, [3, 9, 10]);
    }

    /// The terminal event ends the stream, whether or not the server closes it.
    #[tokio::test(start_paused = true)]
    async fn resume_stops_at_the_terminal_state() {
        let (script, client) = scripted(vec![], vec![Sub::Stays(vec![working(3), completed(4)])]);
        let stream = client.subscribe_resuming("t1", None).await.unwrap();
        assert_eq!(delivered(stream).await, [3, 4]);
        assert_eq!(script.subscribes().len(), 1);
    }

    /// The retries are bounded, and wait longer each time.
    #[tokio::test(start_paused = true)]
    async fn resume_gives_up_after_its_retries() {
        let (script, client) = scripted(
            vec![],
            vec![
                Sub::Ends(vec![working(3), dropped()]),
                Sub::Ends(vec![dropped()]),
                Sub::Refused(A2AError::internal("down")),
                Sub::Ends(vec![dropped()]),
            ],
        );
        let policy = RetryPolicy::new(3, Duration::from_millis(100), Duration::from_secs(1))
            .with_jitter_percent(0);
        let client = client.with_retry_policy(policy);
        let start = Instant::now();
        let stream = client.subscribe_resuming("t1", None).await.unwrap();
        let items = collected(stream).await;
        assert!(
            matches!(items.as_slice(), [Ok(_), Err(error)] if error.message == "connection reset")
        );
        assert_eq!(script.subscribes().len(), 4);
        assert_eq!(start.elapsed(), Duration::from_millis(100 + 200 + 400));
    }

    /// A connection that delivered something is a fresh start, so a long task
    /// outlives more drops than it has retries.
    #[tokio::test(start_paused = true)]
    async fn resume_counts_failures_in_a_row() {
        let (_, client) = scripted(
            vec![],
            vec![
                Sub::Ends(vec![working(3), dropped()]),
                Sub::Ends(vec![working(4), dropped()]),
                Sub::Ends(vec![working(5), dropped()]),
                Sub::Ends(vec![completed(6)]),
            ],
        );
        let client = client.with_retry_policy(RetryPolicy::new(1, Duration::ZERO, Duration::ZERO));
        let stream = client.subscribe_resuming("t1", None).await.unwrap();
        assert_eq!(delivered(stream).await, [3, 4, 5, 6]);
    }

    /// A quiet task delivers nothing new, and a proxy cuts the connection
    /// now and then: a connection that was held is not a failure, so the
    /// stream outlives more of them than it has retries.
    #[tokio::test(start_paused = true)]
    async fn resume_does_not_count_a_held_connection_as_a_failure() {
        let snapshot = || {
            Ok(StreamResponse::Task(task(
                TaskState::InputRequired,
                Some(5),
            )))
        };
        let cut = || Sub::EndsAfter(Duration::from_secs(60), vec![snapshot()]);
        let mut subs: Vec<Sub> = (0..8).map(|_| cut()).collect();
        subs.push(Sub::Ends(vec![completed(6)]));
        let (script, client) = scripted(vec![], subs);
        let stream = client.subscribe_resuming("t1", Some(5)).await.unwrap();
        assert_eq!(delivered(stream).await, [6]);
        assert_eq!(script.subscribes().len(), 9);
    }

    /// A connection that is accepted and dropped at once is still a failure,
    /// whatever it sends first.
    #[tokio::test(start_paused = true)]
    async fn resume_counts_a_connection_dropped_at_once() {
        let snapshot = || {
            Ok(StreamResponse::Task(task(
                TaskState::InputRequired,
                Some(5),
            )))
        };
        let subs = (0..4).map(|_| Sub::Ends(vec![snapshot()])).collect();
        let (script, client) = scripted(vec![], subs);
        let policy = RetryPolicy::new(3, Duration::from_millis(100), Duration::from_secs(1));
        let client = client.with_retry_policy(policy);
        let stream = client.subscribe_resuming("t1", Some(5)).await.unwrap();
        let items = collected(stream).await;
        assert!(
            matches!(items.as_slice(), [Err(error)] if error.code == error_code::INTERNAL_ERROR)
        );
        assert_eq!(script.subscribes().len(), 4);
    }

    /// An update that skips a generation was missed, or was not sent as an
    /// event: the task is read, as the spec asks, and what the snapshot covers
    /// is not delivered again.
    #[tokio::test(start_paused = true)]
    async fn resume_reads_the_task_on_a_gap() {
        let (script, client) = scripted(
            vec![Get::Task(task(TaskState::Working, Some(5)))],
            vec![Sub::Ends(vec![working(3), working(5), completed(6)])],
        );
        let stream = client.subscribe_resuming("t1", Some(2)).await.unwrap();
        let kinds: Vec<_> = collected(stream)
            .await
            .into_iter()
            .map(|item| match item.unwrap() {
                StreamResponse::StatusUpdate(update) => ("update", update.generation),
                StreamResponse::Task(task) => ("task", task.generation),
                _ => ("other", None),
            })
            .collect();
        assert_eq!(
            kinds,
            [("update", Some(3)), ("task", Some(5)), ("update", Some(6))]
        );
        assert_eq!(script.gets().len(), 1);
    }

    /// A snapshot that is past the event stands for it, and the end of the
    /// task in it ends the stream.
    #[tokio::test(start_paused = true)]
    async fn resume_ends_with_a_snapshot_read_on_a_gap() {
        let (_, client) = scripted(
            vec![Get::Task(task(TaskState::Completed, Some(9)))],
            vec![Sub::Stays(vec![working(3), working(5)])],
        );
        let stream = client.subscribe_resuming("t1", Some(2)).await.unwrap();
        assert_eq!(delivered(stream).await, [3, 9]);
    }

    /// A read that fails does not end the stream: the update is delivered, and
    /// the stream goes on from it.
    #[tokio::test(start_paused = true)]
    async fn resume_goes_on_when_the_read_on_a_gap_fails() {
        let (script, client) = scripted(
            vec![Get::Fails(A2AError::internal("connection reset"))],
            vec![Sub::Ends(vec![working(3), working(5), completed(6)])],
        );
        let stream = client.subscribe_resuming("t1", Some(2)).await.unwrap();
        assert_eq!(delivered(stream).await, [3, 5, 6]);
        assert_eq!(script.gets().len(), 1);
    }

    /// A refusal is not retried, and the end of the task is not lost to it.
    #[tokio::test(start_paused = true)]
    async fn resume_reads_the_task_when_a_new_subscription_is_refused() {
        let refused = || Sub::Refused(A2AError::unsupported_operation("task is terminal"));
        let (script, client) = scripted(
            vec![Get::Task(task(TaskState::Completed, Some(8)))],
            vec![Sub::Ends(vec![working(3), dropped()]), refused()],
        );
        let stream = client.subscribe_resuming("t1", None).await.unwrap();
        assert_eq!(delivered(stream).await, [3, 8]);
        assert_eq!(script.subscribes().len(), 2);

        // A task still running refuses for another reason: the error stands.
        let (_, client) = scripted(
            vec![Get::Task(task(TaskState::Working, Some(4)))],
            vec![Sub::Ends(vec![working(3), dropped()]), refused()],
        );
        let stream = client.subscribe_resuming("t1", None).await.unwrap();
        let items = collected(stream).await;
        assert!(
            matches!(items.as_slice(), [Ok(_), Err(error)] if error.code == error_code::UNSUPPORTED_OPERATION)
        );
    }

    /// The first connection is the caller's to handle.
    #[tokio::test(start_paused = true)]
    async fn resume_returns_the_failure_of_the_first_connection() {
        let (script, client) = scripted(vec![], vec![Sub::Refused(A2AError::task_not_found("t1"))]);
        let error = client.subscribe_resuming("t1", None).await.err().unwrap();
        assert_eq!(error.code, error_code::TASK_NOT_FOUND);
        assert_eq!(script.subscribes().len(), 1);
    }

    /// With no generation the stream does not resume, and says nothing of it.
    #[tokio::test(start_paused = true)]
    async fn resume_is_off_without_generations() {
        let plain = |generation| vec![status(TaskState::Working, generation), dropped()];
        let cases = [
            // A server whose events have none, and one that repeats a generation.
            (Some(5), plain(None)),
            (Some(5), vec![working(3), working(3), dropped()]),
        ];
        for (hint, items) in cases {
            let (script, client) = scripted(vec![], vec![Sub::Ends(items)]);
            let stream = client.subscribe_resuming("t1", hint).await.unwrap();
            let items = collected(stream).await;
            assert!(
                matches!(items.last(), Some(Err(error)) if error.message == "connection reset")
            );
            assert_eq!(script.subscribes().len(), 1);
        }

        // A client that speaks 1.0 sends no hint either.
        let (script, transport) = Script::new(vec![], vec![Sub::Ends(vec![working(3), dropped()])]);
        let client = A2AClient::new(transport);
        let stream = client.subscribe_resuming("t1", Some(2)).await.unwrap();
        assert_eq!(delivered(stream).await, [3, -1]);
        assert_eq!(script.subscribes()[0].last_seen_generation, None);
        assert_eq!(script.subscribes().len(), 1);
    }

    /// A wait is the backoff less a random share of it, no more than the
    /// policy says, and exact with no jitter.
    #[test]
    fn a_wait_is_cut_by_the_jitter_and_no_more() {
        let exact = RetryPolicy::new(5, Duration::from_millis(200), Duration::from_secs(5))
            .with_jitter_percent(0);
        let jittered = RetryPolicy::default();
        assert_eq!(jittered.jitter_percent, 20);
        assert_eq!(jittered.with_jitter_percent(250).jitter_percent, 100);
        for attempt in 1..=8 {
            let longest = jittered.backoff(attempt);
            assert_eq!(exact.wait(attempt), exact.backoff(attempt));
            let waits: Vec<_> = (0..200).map(|_| jittered.wait(attempt)).collect();
            assert!(waits.iter().all(|wait| *wait <= longest));
            assert!(waits.iter().all(|wait| *wait >= longest.mul_f64(0.8)));
            assert!(waits.iter().any(|wait| *wait != waits[0]), "{attempt}");
        }
        let whole = jittered.with_jitter_percent(100);
        assert!((0..200).all(|_| whole.wait(3) <= whole.backoff(3)));
        let none = RetryPolicy::new(1, Duration::ZERO, Duration::ZERO);
        assert_eq!(none.wait(1), Duration::ZERO);
    }

    /// A stream that lost its connection does not come back at the same
    /// instant as the others that lost it.
    #[tokio::test(start_paused = true)]
    async fn resume_waits_less_than_the_backoff_by_the_jitter() {
        let (_, client) = scripted(
            vec![],
            vec![
                Sub::Ends(vec![working(3), dropped()]),
                Sub::Ends(vec![completed(4)]),
            ],
        );
        let policy = RetryPolicy::new(3, Duration::from_secs(1), Duration::from_secs(10))
            .with_jitter_percent(50);
        let client = client.with_retry_policy(policy);
        let start = Instant::now();
        let stream = client.subscribe_resuming("t1", None).await.unwrap();
        assert_eq!(delivered(stream).await, [3, 4]);
        let waited = start.elapsed();
        assert!(waited < Duration::from_secs(1), "{waited:?}");
        assert!(waited >= Duration::from_millis(500), "{waited:?}");
    }
}
