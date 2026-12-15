// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! What a request may carry for the version it is sent as.
//!
//! A 1.0 agent may reject a field it does not know, so a request that goes
//! out as 1.0 loses the 1.1 fields.

use a2a::*;

/// A request that can carry fields only A2A 1.1 knows.
pub(crate) trait Since1_1: Clone {
    /// Whether any 1.1 field is set.
    fn uses_1_1(&self) -> bool;

    /// Clears the 1.1 fields. Refuses a request one of them guards, which
    /// would otherwise go out unguarded.
    fn downgrade(&mut self) -> Result<(), A2AError>;
}

impl Since1_1 for SendMessageRequest {
    fn uses_1_1(&self) -> bool {
        self.artifact_updates.is_some()
            || self.configuration.as_ref().is_some_and(|c| {
                c.if_generation_match.is_some()
                    || c.task_view.is_some()
                    || c.task_push_notification_config
                        .as_ref()
                        .is_some_and(|push| push.protocol_version.is_some())
            })
    }

    fn downgrade(&mut self) -> Result<(), A2AError> {
        // A write, which would otherwise be dropped, not refused.
        if self.artifact_updates.is_some() {
            return Err(A2AError::unsupported_operation(
                "artifactUpdates needs A2A 1.1, but this call goes out as 1.0",
            ));
        }
        if let Some(configuration) = &mut self.configuration {
            if configuration.if_generation_match.is_some() {
                return Err(A2AError::unsupported_operation(
                    "ifGenerationMatch needs A2A 1.1, but this call goes out as 1.0",
                ));
            }
            configuration.task_view = None;
            if let Some(push) = &mut configuration.task_push_notification_config {
                push.downgrade()?;
            }
        }
        Ok(())
    }
}

impl Since1_1 for StreamRequest {
    fn uses_1_1(&self) -> bool {
        true
    }

    fn downgrade(&mut self) -> Result<(), A2AError> {
        Err(A2AError::unsupported_operation(
            "SendLiveMessage needs A2A 1.1, but this call goes out as 1.0",
        ))
    }
}

impl Since1_1 for TaskPushNotificationConfig {
    fn uses_1_1(&self) -> bool {
        self.protocol_version.is_some()
    }

    fn downgrade(&mut self) -> Result<(), A2AError> {
        self.protocol_version = None;
        Ok(())
    }
}

impl Since1_1 for GetTaskRequest {
    fn uses_1_1(&self) -> bool {
        self.view.is_some() || self.current_generation.is_some()
    }

    fn downgrade(&mut self) -> Result<(), A2AError> {
        self.view = None;
        self.current_generation = None;
        Ok(())
    }
}

impl Since1_1 for ListTasksRequest {
    fn uses_1_1(&self) -> bool {
        self.view.is_some()
    }

    fn downgrade(&mut self) -> Result<(), A2AError> {
        self.view = None;
        Ok(())
    }
}

impl Since1_1 for SubscribeToTaskRequest {
    fn uses_1_1(&self) -> bool {
        self.last_seen_generation.is_some()
    }

    fn downgrade(&mut self) -> Result<(), A2AError> {
        self.last_seen_generation = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_1_1_field_is_found_and_cleared() {
        let message = Message::new(Role::User, vec![Part::text("hi")]);
        let mut send = SendMessageRequest::new(message.clone());
        assert!(!send.uses_1_1());
        send.configuration =
            Some(SendMessageConfiguration::default().with_task_view(TaskView::Summary));
        assert!(send.uses_1_1());
        send.downgrade().unwrap();
        assert!(!send.uses_1_1());

        // The hint of a push config is cleared, here and on its own.
        let push =
            TaskPushNotificationConfig::new("t", "https://hook").with_protocol_version("1.1");
        let mut send = SendMessageRequest::new(message.clone()).with_configuration(
            SendMessageConfiguration::default().with_task_push_notification_config(push.clone()),
        );
        assert!(send.uses_1_1());
        send.downgrade().unwrap();
        assert!(!send.uses_1_1());
        let kept = send.configuration.unwrap().task_push_notification_config;
        assert_eq!(
            kept,
            Some(TaskPushNotificationConfig::new("t", "https://hook"))
        );
        let mut push = push;
        assert!(push.uses_1_1());
        push.downgrade().unwrap();
        assert!(!push.uses_1_1());

        let mut get = GetTaskRequest::new("t").with_current_generation(2);
        assert!(get.uses_1_1());
        get.downgrade().unwrap();
        assert_eq!(get, GetTaskRequest::new("t"));

        let mut list = ListTasksRequest::default();
        list.view = Some(TaskView::Full);
        list.downgrade().unwrap();
        assert!(!list.uses_1_1());

        let mut subscribe = SubscribeToTaskRequest::new("t").with_last_seen_generation(2);
        subscribe.downgrade().unwrap();
        assert_eq!(subscribe, SubscribeToTaskRequest::new("t"));
    }

    /// A guard is refused, not dropped: a send that meant to be conditional
    /// must not go out unconditional.
    #[test]
    fn a_guarded_send_is_refused() {
        let message = Message::new(Role::User, vec![Part::text("hi")]);
        let mut send = SendMessageRequest::new(message);
        send.configuration = Some(SendMessageConfiguration::default().with_if_generation_match(3));
        let error = send.downgrade().unwrap_err();
        assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
    }

    /// An artifact the client writes is refused, not dropped: a 1.0 agent
    /// would otherwise take the message and never see the artifact.
    #[test]
    fn written_artifacts_are_refused() {
        let artifact = Artifact::new("a1", vec![Part::text("mine")]);
        let update = TaskArtifactUpdateEvent::new("t", "c", artifact);
        let message = Message::new(Role::User, vec![Part::text("hi")]);
        let mut send = SendMessageRequest::new(message).with_artifact_updates(vec![update]);
        assert!(send.uses_1_1());
        let error = send.downgrade().unwrap_err();
        assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
        assert!(
            error.message.contains("artifactUpdates"),
            "{}",
            error.message
        );
    }
}
