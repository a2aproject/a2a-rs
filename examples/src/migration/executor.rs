// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! Executors in 1.1: the one that wraps another, and one that takes input
//! while it works.

// --8<-- [start:imports]
use a2a::event::{StreamResponse, TaskStatusUpdateEvent};
use a2a::*;
use a2a_server::executor::default_admission;
use a2a_server::{Admission, AgentExecutor, Delivery, ExecutorContext, InputView};
use futures::stream::{self, BoxStream};
// --8<-- [end:imports]

/// Logs what the executor it wraps is asked to do.
pub struct Logged<E>(pub E);

impl<E: AgentExecutor> AgentExecutor for Logged<E> {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        tracing::info!(task = %ctx.task_id, "execute");
        self.0.execute(ctx)
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        tracing::info!(task = %ctx.task_id, "cancel");
        self.0.cancel(ctx)
    }

    // --8<-- [start:forward]
    fn admit(&self, input: &InputView<'_>) -> Admission {
        self.0.admit(input)
    }
    // --8<-- [end:forward]
}

/// An agent that takes a message while it works.
pub struct Listener;

impl AgentExecutor for Listener {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let (task_id, context_id) = ctx.task_info();
        let done = TaskStatus::new(TaskState::Completed).with_timestamp(chrono::Utc::now());
        let event = TaskStatusUpdateEvent::new(task_id, context_id, done);
        Box::pin(stream::once(async {
            Ok(StreamResponse::StatusUpdate(event))
        }))
    }

    fn cancel(
        &self,
        _ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        Box::pin(stream::empty())
    }

    // --8<-- [start:admit]
    fn admit(&self, input: &InputView<'_>) -> Admission {
        if input.turn_running() && input.message().is_some() {
            return Admission::Accept(Delivery::Live);
        }
        default_admission(input)
    }
    // --8<-- [end:admit]
}

#[cfg(test)]
mod tests {
    use a2a::error_code;

    use super::*;

    fn task() -> Task {
        Task::new("t", "c", TaskStatus::new(TaskState::Working))
    }

    fn message() -> Message {
        Message::new(Role::User, vec![Part::text("and one more thing")])
    }

    /// A wrapper written for 1.0, which has no `admit` to forward.
    struct Forgetful<E>(E);

    impl<E: AgentExecutor> AgentExecutor for Forgetful<E> {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            self.0.execute(ctx)
        }

        fn cancel(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            self.0.cancel(ctx)
        }
    }

    #[test]
    fn an_executor_that_does_not_override_admit_declines_input_while_it_works() {
        let (task, message) = (task(), message());
        let view = InputView::of_message(&task, true, &message);
        let Admission::Decline(error) = crate::EchoExecutor.admit(&view) else {
            panic!("declined");
        };
        assert_eq!(error.code, error_code::INVALID_REQUEST);
        assert!(
            error.message.contains("already in progress"),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_wrapper_that_does_not_forward_admit_hides_the_override_of_the_executor_inside() {
        let (task, message) = (task(), message());
        let view = InputView::of_message(&task, true, &message);
        assert!(matches!(
            Forgetful(Listener).admit(&view),
            Admission::Decline(_)
        ));
        assert!(matches!(
            Logged(Listener).admit(&view),
            Admission::Accept(Delivery::Live)
        ));
    }

    #[test]
    fn the_default_takes_input_for_the_next_turn_when_nothing_runs() {
        let (task, message) = (task(), message());
        let view = InputView::of_message(&task, false, &message);
        let admission = default_admission(&view);
        assert!(matches!(admission, Admission::Accept(Delivery::NextTurn)));
    }

    #[test]
    fn an_override_decides_some_inputs_and_leaves_the_rest() {
        let (task, message) = (task(), message());
        let running = InputView::of_message(&task, true, &message);
        assert!(matches!(
            Listener.admit(&running),
            Admission::Accept(Delivery::Live)
        ));
        let idle = InputView::of_message(&task, false, &message);
        assert!(matches!(
            Listener.admit(&idle),
            Admission::Accept(Delivery::NextTurn)
        ));
    }
}
