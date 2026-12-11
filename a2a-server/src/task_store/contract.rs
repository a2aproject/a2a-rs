// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Checks that a [`TaskStore`] keeps the contract `DefaultRequestHandler`
//! relies on. Run [`check`] from a test of your own store:
//!
//! ```no_run
//! use a2a_server::task_store::{InMemoryTaskStore, contract};
//!
//! #[tokio::test]
//! async fn my_store_keeps_the_contract() {
//!     contract::check(InMemoryTaskStore::new).await;
//! }
//! ```
//!
//! Each check runs on a store `new_store` makes, with task ids of its own,
//! and panics with the rule it found broken.

use std::sync::Arc;

use a2a::*;

use super::{TaskStore, TaskVersion, is_conflict};

/// Rounds of the race between two writers.
pub const RACE_ROUNDS: usize = 200;

/// Runs every check.
pub async fn check<S: TaskStore>(new_store: impl Fn() -> S) {
    a_created_task_reads_back(&new_store()).await;
    a_second_create_conflicts(&new_store()).await;
    an_update_names_the_version_it_read(&new_store()).await;
    an_update_of_a_missing_task_is_not_found(&new_store()).await;
    a_terminal_state_never_changes(&new_store()).await;
    a_cancel_moves_the_version(&new_store()).await;
    two_writers_have_one_winner(Arc::new(new_store())).await;
}

fn task(state: TaskState) -> Task {
    let id = format!("contract-{}", uuid::Uuid::now_v7());
    Task::new(id, "contract", TaskStatus::new(state))
}

fn with_artifact(mut task: Task, name: &str) -> Task {
    let artifact = Artifact::new(name, vec![Part::text(name)]);
    task.artifacts.get_or_insert_with(Vec::new).push(artifact);
    task
}

async fn read<S: TaskStore + ?Sized>(store: &S, id: &str) -> (Task, TaskVersion) {
    let stored = store.get(id).await.expect("get").expect("the task exists");
    (stored.task, stored.version)
}

async fn a_created_task_reads_back<S: TaskStore>(store: &S) {
    let created = task(TaskState::Working);
    let version = store.create(&created).await.expect("create");
    assert_eq!(read(store, &created.id).await, (created, version));
    assert!(store.get("contract-absent").await.expect("get").is_none());
}

async fn a_second_create_conflicts<S: TaskStore>(store: &S) {
    let created = task(TaskState::Working);
    store.create(&created).await.expect("create");
    let error = store.create(&created).await.unwrap_err();
    assert!(is_conflict(&error), "a second create: {error:?}");
}

async fn an_update_names_the_version_it_read<S: TaskStore>(store: &S) {
    let created = task(TaskState::Working);
    let first = store.create(&created).await.expect("create");
    let updated = with_artifact(created.clone(), "a");
    let second = store.update(&updated, first).await.expect("update");
    assert_ne!(first, second, "an update moves the version");
    assert_eq!(read(store, &created.id).await, (updated.clone(), second));

    let stale = with_artifact(created.clone(), "b");
    let error = store.update(&stale, first).await.unwrap_err();
    assert!(
        is_conflict(&error),
        "an update at a stale version: {error:?}"
    );
    assert_eq!(read(store, &created.id).await, (updated, second));
}

async fn an_update_of_a_missing_task_is_not_found<S: TaskStore>(store: &S) {
    let missing = task(TaskState::Working);
    let error = store
        .update(&missing, TaskVersion::new(1))
        .await
        .unwrap_err();
    assert_eq!(error.code, error_code::TASK_NOT_FOUND, "{error:?}");
}

async fn a_terminal_state_never_changes<S: TaskStore>(store: &S) {
    let created = task(TaskState::Working);
    let version = store.create(&created).await.expect("create");
    let mut done = created.clone();
    done.status = TaskStatus::new(TaskState::Completed);
    let version = store.update(&done, version).await.expect("complete");

    let error = store.update(&created, version).await.unwrap_err();
    assert_eq!(error.code, error_code::INVALID_REQUEST, "{error:?}");
    let again = with_artifact(done, "a");
    let version = store.update(&again, version).await.expect("the same state");
    assert_eq!(read(store, &created.id).await, (again, version));
}

async fn a_cancel_moves_the_version<S: TaskStore>(store: &S) {
    let created = task(TaskState::Working);
    let version = store.create(&created).await.expect("create");
    let canceled = store.begin_cancel(&created.id).await.expect("cancel");
    assert_eq!(canceled.status.state, TaskState::Canceled);
    let (stored, moved) = read(store, &created.id).await;
    assert_eq!(stored.status.state, TaskState::Canceled);
    assert_ne!(moved, version, "a cancel moves the version");

    let error = store.update(&created, version).await.unwrap_err();
    assert!(
        is_conflict(&error),
        "an update from before the cancel: {error:?}"
    );
    let error = store.begin_cancel(&created.id).await.unwrap_err();
    assert_eq!(error.code, error_code::TASK_NOT_CANCELABLE, "{error:?}");
    let error = store.begin_cancel("contract-absent").await.unwrap_err();
    assert_eq!(error.code, error_code::TASK_NOT_FOUND, "{error:?}");
}

/// Two writers update a task from the same read: one wins, the other gets
/// a conflict, and the task holds the winner's change alone.
async fn two_writers_have_one_winner<S: TaskStore>(store: Arc<S>) {
    for round in 0..RACE_ROUNDS {
        let created = task(TaskState::Working);
        let version = store.create(&created).await.expect("create");
        let writers = ["a", "b"].map(|name| {
            let (store, task) = (Arc::clone(&store), with_artifact(created.clone(), name));
            tokio::spawn(async move { store.update(&task, version).await.map(|_| task) })
        });
        let mut winners = Vec::new();
        for writer in writers {
            match writer.await.expect("the writer runs") {
                Ok(task) => winners.push(task),
                Err(error) => assert!(is_conflict(&error), "round {round}: {error:?}"),
            }
        }
        assert_eq!(winners.len(), 1, "round {round}: one winner");
        assert_eq!(read(store.as_ref(), &created.id).await.0, winners[0]);
    }
}
