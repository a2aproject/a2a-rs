// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! Live messaging (A2A 1.1): one exchange that carries a task's requests and
//! its events. The agent is the one of the `admit` example.

// --8<-- [start:imports]
use a2a::*;
use a2a_client::{A2AClient, Transport};
use futures::StreamExt;

use crate::scaffold::user_message;
// --8<-- [end:imports]

/// Opens an exchange, sends a message the agent takes while it works and one it
/// declines, and reads the task's events until it ends.
pub async fn run(client: &A2AClient<impl Transport>) -> Result<Vec<StreamResponse>, A2AError> {
    // --8<-- [start:open]
    // The first request creates the task, and binds the exchange to it.
    let say = |text: &str| {
        let request = SendMessageRequest::new(user_message(text));
        StreamRequest::new(StreamRequestPayload::Request(request))
    };
    let mut session = client.send_live_message(&say("rust")).await?;
    // The events come back on the session. It opens with the task, and the
    // requests that follow are read once it has.
    let opening = session.next().await.ok_or_else(ended)??;
    println!("{}", describe(&opening));
    let mut events = vec![opening];
    // --8<-- [end:open]

    // --8<-- [start:send]
    // Later requests go to that task, and the agent decides on each.
    session.send(say("also: go")).await?;
    // The agent declines this one. The exchange goes on.
    session.send(say("hurry up")).await?;
    // Nothing more to send. The events go on until the task ends.
    session.close_uplink();
    // --8<-- [end:send]

    // --8<-- [start:read]
    while let Some(event) = session.next().await {
        let event = event?;
        println!("{}", describe(&event));
        events.push(event);
    }
    // --8<-- [end:read]
    Ok(events)
}

fn ended() -> A2AError {
    A2AError::internal("the exchange ended before it opened")
}

// --8<-- [start:describe]
/// What an event of the exchange says, in a line.
pub fn describe(event: &StreamResponse) -> String {
    match event {
        StreamResponse::Task(task) => format!("task {:?}", task.status.state),
        StreamResponse::StatusUpdate(update) => format!("status {:?}", update.status.state),
        StreamResponse::MessageUpdate(update) => {
            format!("message {:?}", update.message.text().unwrap_or_default())
        }
        StreamResponse::ArtifactUpdate(update) => {
            let text = update.artifact.parts.first().and_then(Part::as_text);
            format!("artifact {} {:?}", update.artifact.artifact_id, text)
        }
        // The agent declined a request. The exchange is still open.
        StreamResponse::Error(error) => format!("declined {}: {:?}", error.code, error.message),
        // Later versions may add other events.
        _ => "an event this example does not know".to_string(),
    }
}
// --8<-- [end:describe]
