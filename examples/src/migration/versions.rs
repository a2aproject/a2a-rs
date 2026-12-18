// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! Serving and speaking 1.1 next to 1.0, behind `unstable-1-1`.

// --8<-- [start:imports]
use a2a::A2AVersion;
use a2a_client::A2AClientFactory;
use a2a_server::{DefaultRequestHandler, InMemoryTaskStore};
// --8<-- [end:imports]

use crate::EchoExecutor;

// --8<-- [start:server]
/// A server that answers a 1.0 caller as a 1.0 server did, and a 1.1 caller
/// with 1.1.
pub fn handler() -> DefaultRequestHandler {
    DefaultRequestHandler::new(EchoExecutor, InMemoryTaskStore::new())
        .with_protocol_versions([A2AVersion::V1_0, A2AVersion::V1_1])
}
// --8<-- [end:server]

// --8<-- [start:client]
/// A client that does not go above 1.0, though the agent card offers 1.1.
pub fn client_factory() -> A2AClientFactory {
    A2AClientFactory::builder()
        .maximum_version(A2AVersion::V1_0)
        .build()
}
// --8<-- [end:client]

#[cfg(test)]
mod tests {
    use a2a::*;
    use a2a_server::{CallContext, RequestHandler};

    use super::*;

    fn at(version: A2AVersion) -> CallContext {
        CallContext::new("GetTask", Default::default()).with_version(version)
    }

    // --8<-- [start:test]
    #[tokio::test]
    async fn a_1_0_caller_does_not_see_the_fields_of_1_1() {
        let handler = handler();
        let request = SendMessageRequest::new(Message::new(Role::User, vec![Part::text("hi")]));
        let answer = handler
            .send_message(&at(A2AVersion::V1_1), request)
            .await
            .unwrap();
        let SendMessageResponse::Task(task) = answer else {
            panic!("a task");
        };
        assert!(task.generation.is_some_and(|g| g > 0));
        assert!(task.created_at.is_some());
        assert!(task.timeline.is_some());

        let old = handler
            .get_task(&at(A2AVersion::V1_0), GetTaskRequest::new(task.id.clone()))
            .await
            .unwrap();
        assert_eq!(old.generation, None);
        assert_eq!(old.created_at, None);
        assert_eq!(old.updated_at, None);
        assert_eq!(old.timeline, None);
        let json = serde_json::to_value(&old).unwrap();
        for field in ["generation", "createdAt", "updatedAt", "timeline"] {
            assert!(json.get(field).is_none(), "{field}");
        }
    }
    // --8<-- [end:test]
}
