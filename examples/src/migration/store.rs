// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! A custom task store ported from 1.0: a table with one row per task, kept in
//! a map behind a mutex so the example needs no database.

// --8<-- [start:imports]
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use a2a::*;
use a2a_server::pagination::resolve_page_size;
use a2a_server::task_store::{StoredTask, TaskOrder, TaskStore, TaskVersion, conflict};
use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
// --8<-- [end:imports]

// --8<-- [start:row]
/// A row of the table. The whole task is the `body` column; the others are
/// what a SQL store would index.
struct Row {
    context_id: String,
    state: TaskState,
    status_at: Option<DateTime<Utc>>,
    created_at: Option<DateTime<Utc>>,
    body: String,
    version: TaskVersion,
}

impl Row {
    fn of(task: &Task, version: TaskVersion) -> Result<Row, A2AError> {
        Ok(Row {
            context_id: task.context_id.clone(),
            state: task.status.state.clone(),
            status_at: task.status.timestamp,
            created_at: task.created_at,
            body: serde_json::to_string(task).map_err(|e| A2AError::internal(e.to_string()))?,
            version,
        })
    }

    fn task(&self) -> Result<Task, A2AError> {
        serde_json::from_str(&self.body).map_err(|e| A2AError::internal(e.to_string()))
    }

    fn next_version(&self) -> TaskVersion {
        TaskVersion::new(self.version.get() + 1)
    }
}

/// The handle is cheap to clone, like a connection pool: clones share the
/// table.
#[derive(Clone, Default)]
pub struct TableStore {
    rows: Arc<Mutex<BTreeMap<String, Row>>>,
}
// --8<-- [end:row]

// --8<-- [start:order]
/// The timestamp of a row that a listing sorts by.
type SortKey = fn(&Row) -> Option<DateTime<Utc>>;

/// How a listing sorts: the tag its page tokens carry, and the timestamp it
/// sorts by. `TaskOrder` is non-exhaustive, so a store says what it does with
/// an order it does not know.
fn sort_by(order: TaskOrder) -> Result<(&'static str, SortKey), A2AError> {
    match order {
        TaskOrder::StatusTimestampDesc => Ok(("status", |row| row.status_at)),
        TaskOrder::CreatedAtDesc => Ok(("created", |row| row.created_at)),
        _ => Err(A2AError::unsupported_operation("unknown list order")),
    }
}

/// Where a row sits in a listing: newest first, rows without the timestamp
/// last, then by id.
type Place = (Reverse<Option<DateTime<Utc>>>, String);

/// The page token that resumes a listing after `place`. It names the last row
/// of the page rather than counting rows, so a task written between two pages
/// cannot shift the next one.
fn to_token(tag: &str, (Reverse(at), id): &Place) -> String {
    let at = at.map(|at| at.to_rfc3339_opts(SecondsFormat::Nanos, true));
    format!("{tag}|{}|{id}", at.unwrap_or_default())
}

/// The place a token resumes after. A token of another order is not valid.
fn from_token(tag: &str, token: &str) -> Result<Place, A2AError> {
    let invalid = || A2AError::invalid_params("invalid page token");
    let mut fields = token.splitn(3, '|');
    if fields.next() != Some(tag) {
        return Err(invalid());
    }
    let at = match fields.next().ok_or_else(invalid)? {
        "" => None,
        at => Some(
            DateTime::parse_from_rfc3339(at)
                .map_err(|_| invalid())?
                .with_timezone(&Utc),
        ),
    };
    let id = fields.next().ok_or_else(invalid)?;
    Ok((Reverse(at), id.to_string()))
}
// --8<-- [end:order]

#[async_trait]
impl TaskStore for TableStore {
    // --8<-- [start:create]
    async fn create(&self, task: &Task) -> Result<TaskVersion, A2AError> {
        let mut rows = self.rows.lock().unwrap();
        if rows.contains_key(&task.id) {
            return Err(conflict(&task.id));
        }
        let version = TaskVersion::new(1);
        rows.insert(task.id.clone(), Row::of(task, version)?);
        Ok(version)
    }
    // --8<-- [end:create]

    // --8<-- [start:update]
    async fn update(&self, task: &Task, expected: TaskVersion) -> Result<TaskVersion, A2AError> {
        let mut rows = self.rows.lock().unwrap();
        let row = rows
            .get_mut(&task.id)
            .ok_or_else(|| A2AError::task_not_found(&task.id))?;
        // The check and the write happen under one lock; in SQL, one
        // `UPDATE ... WHERE id = ? AND version = ?`.
        if row.version != expected {
            return Err(conflict(&task.id));
        }
        if row.state.is_terminal() && row.state != task.status.state {
            return Err(A2AError::invalid_request(format!(
                "task {} is already {:?}",
                task.id, row.state
            )));
        }
        *row = Row::of(task, row.next_version())?;
        Ok(row.version)
    }
    // --8<-- [end:update]

    // --8<-- [start:get]
    async fn get(&self, task_id: &str) -> Result<Option<StoredTask>, A2AError> {
        let rows = self.rows.lock().unwrap();
        let Some(row) = rows.get(task_id) else {
            return Ok(None);
        };
        Ok(Some(StoredTask::new(row.task()?, row.version)))
    }
    // --8<-- [end:get]

    // --8<-- [start:list]
    async fn list(
        &self,
        req: &ListTasksRequest,
        order: TaskOrder,
    ) -> Result<ListTasksResponse, A2AError> {
        let (tag, timestamp) = sort_by(order)?;
        let rows = self.rows.lock().unwrap();
        // SELECT ... WHERE context_id = ? AND state = ? AND status_at >= ?
        let mut matching: Vec<(Place, &Row)> = rows
            .iter()
            .filter(|(_, row)| req.context_id.as_ref().is_none_or(|c| *c == row.context_id))
            .filter(|(_, row)| req.status.as_ref().is_none_or(|s| *s == row.state))
            .filter(|(_, row)| {
                req.status_timestamp_after
                    .is_none_or(|after| row.status_at.is_some_and(|at| at >= after))
            })
            .map(|(id, row)| ((Reverse(timestamp(row)), id.clone()), row))
            .collect();
        // ORDER BY <timestamp> DESC NULLS LAST, id
        matching.sort_by(|a, b| a.0.cmp(&b.0));

        let page_size = resolve_page_size(req.page_size);
        let start = match req.page_token.as_deref() {
            None | Some("") => 0,
            Some(token) => {
                let after = from_token(tag, token)?;
                matching.partition_point(|(place, _)| *place <= after)
            }
        };
        let end = start.saturating_add(page_size).min(matching.len());
        let page = &matching[start..end];
        let next = match page.last() {
            Some((place, _)) if end < matching.len() => to_token(tag, place),
            _ => String::new(),
        };
        let tasks = page
            .iter()
            .map(|(_, row)| row.task())
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ListTasksResponse::new(
            tasks,
            next,
            page_size as i32,
            matching.len() as i32,
        ))
    }
    // --8<-- [end:list]

    // --8<-- [start:begin-cancel]
    async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
        let mut rows = self.rows.lock().unwrap();
        let row = rows
            .get_mut(task_id)
            .ok_or_else(|| A2AError::task_not_found(task_id))?;
        if row.state.is_terminal() {
            return Err(A2AError::task_not_cancelable(task_id));
        }
        let mut task = row.task()?;
        task.status.state = TaskState::Canceled;
        task.status.timestamp = Some(Utc::now());
        // The version moves, so a writer holding the old one gets a conflict.
        *row = Row::of(&task, row.next_version())?;
        Ok(task)
    }
    // --8<-- [end:begin-cancel]
}

#[cfg(test)]
mod tests {
    use super::*;

    // --8<-- [start:contract]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_store_keeps_the_contract() {
        a2a_server::task_store::contract::check(TableStore::default).await;
    }
    // --8<-- [end:contract]

    // --8<-- [start:helpers]
    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(seconds, 0).unwrap()
    }

    fn stamped(id: &str, created: Option<i64>, status: Option<i64>) -> Task {
        let mut task = Task::new(id, "c", TaskStatus::new(TaskState::Working));
        task.created_at = created.map(at);
        task.status.timestamp = status.map(at);
        task
    }

    async fn pages(store: &TableStore, order: TaskOrder, page_size: i32) -> Vec<Vec<String>> {
        let mut pages = Vec::new();
        let mut token = String::new();
        loop {
            let request = ListTasksRequest::default()
                .with_page_size(page_size)
                .with_page_token(token);
            let page = store.list(&request, order).await.unwrap();
            pages.push(page.tasks.into_iter().map(|task| task.id).collect());
            token = page.next_page_token;
            if token.is_empty() {
                return pages;
            }
        }
    }
    // --8<-- [end:helpers]

    // --8<-- [start:round-trip]
    /// The contract does not look at the fields A2A 1.1 added to the task.
    #[tokio::test]
    async fn the_fields_of_1_1_survive_a_round_trip() {
        let store = TableStore::default();
        let artifact = Artifact::new("a1", vec![Part::text("x")])
            .with_role(Role::Agent)
            .with_start_generation(2)
            .with_end_generation(3)
            .with_updated_at(at(40));
        let input = TimelineEntry::message(Message::new(Role::User, vec![Part::text("hi")]))
            .with_generation(1)
            .with_timestamp(at(10));
        let task = Task::new("t", "c", TaskStatus::new(TaskState::Working))
            .with_generation(3)
            .with_created_at(at(10))
            .with_updated_at(at(40))
            .with_timeline(vec![input])
            .with_artifacts(vec![artifact]);
        store.create(&task).await.unwrap();
        assert_eq!(store.get("t").await.unwrap().unwrap().task, task);
    }
    // --8<-- [end:round-trip]

    // --8<-- [start:list-test]
    /// The contract does not list either.
    #[tokio::test]
    async fn a_listing_is_newest_first_in_each_order_and_pages_by_cursor() {
        let store = TableStore::default();
        for task in [
            stamped("a", Some(10), Some(50)),
            stamped("b", Some(20), Some(40)),
            stamped("c", Some(30), Some(30)),
            stamped("d", Some(20), Some(40)),
            stamped("e", None, None),
        ] {
            store.create(&task).await.unwrap();
        }
        // Equal timestamps order by id; a task without one comes last.
        let by_creation = pages(&store, TaskOrder::CreatedAtDesc, 2).await;
        assert_eq!(by_creation, vec![vec!["c", "b"], vec!["d", "a"], vec!["e"]]);
        let by_status = pages(&store, TaskOrder::StatusTimestampDesc, 2).await;
        assert_eq!(by_status, vec![vec!["a", "b"], vec!["d", "c"], vec!["e"]]);

        // A token resumes the order that issued it, and no other.
        let first = ListTasksRequest::default().with_page_size(1);
        let page = store.list(&first, TaskOrder::CreatedAtDesc).await.unwrap();
        let resume = first.with_page_token(page.next_page_token);
        let error = store
            .list(&resume, TaskOrder::StatusTimestampDesc)
            .await
            .unwrap_err();
        assert_eq!(error.code, a2a::error_code::INVALID_PARAMS);
    }
    // --8<-- [end:list-test]

    /// The handler stamps every task it writes, a 1.0 server's included.
    #[tokio::test]
    async fn a_handler_that_serves_1_0_alone_stores_the_fields_of_1_1() {
        use a2a_server::{CallContext, DefaultRequestHandler, RequestHandler};

        let store = TableStore::default();
        let handler = DefaultRequestHandler::new(crate::EchoExecutor, store.clone());
        let message = Message::new(Role::User, vec![Part::text("hi")]);
        let request = SendMessageRequest::new(message);
        let ctx = CallContext::default();
        let SendMessageResponse::Task(sent) = handler.send_message(&ctx, request).await.unwrap()
        else {
            panic!("a task");
        };
        // The caller is told none of it, as a 1.0 caller was not.
        assert_eq!(sent.generation, None);
        let stored = store.get(&sent.id).await.unwrap().unwrap().task;
        assert!(stored.generation.is_some_and(|generation| generation > 0));
        assert!(stored.created_at.is_some());
        assert!(stored.timeline.is_some());
    }

    // --8<-- [start:saved-by-1-0]
    /// A task saved by a 1.0 server has none of the fields of 1.1.
    #[tokio::test]
    async fn a_task_saved_by_1_0_continues_under_1_1() {
        use a2a_server::{CallContext, DefaultRequestHandler, RequestHandler};

        let saved = serde_json::json!({
            "id": "old",
            "contextId": "c",
            "status": {"state": "TASK_STATE_INPUT_REQUIRED", "timestamp": "2025-06-01T12:00:00Z"},
        });
        let old: Task = serde_json::from_value(saved).unwrap();
        let store = TableStore::default();
        store.create(&old).await.unwrap();

        let handler = DefaultRequestHandler::new(crate::EchoExecutor, store.clone());
        let ctx = CallContext::default();
        let reply = Message::new(Role::User, vec![Part::text("yes")]).with_task_id("old");
        handler
            .send_message(&ctx, SendMessageRequest::new(reply))
            .await
            .unwrap();

        let task = store.get("old").await.unwrap().unwrap().task;
        assert_eq!(task.status.state, TaskState::Completed);
        assert!(task.generation.is_some_and(|generation| generation > 0));
        assert!(task.timeline.is_some());
        // Nothing back-fills the creation time of a task that had none, so it
        // sorts last when a 1.1 caller lists by creation.
        assert_eq!(task.created_at, None);
    }
    // --8<-- [end:saved-by-1-0]
}
