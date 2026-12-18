// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

// --8<-- [start:store-contract]
use a2a_server::task_store::{InMemoryTaskStore, contract};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_store_keeps_the_contract() {
    contract::check(InMemoryTaskStore::new).await;
}
// --8<-- [end:store-contract]
