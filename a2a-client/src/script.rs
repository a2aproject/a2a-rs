// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! A transport that plays the answers a test scripts, and keeps what it was
//! asked, for tests that must not depend on a server's timing.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use a2a::*;
use async_trait::async_trait;
use futures::stream::{self, BoxStream, StreamExt};
use tokio::sync::Notify;

use crate::transport::{ServiceParams, Transport};

/// How a scripted `get_task` answers.
pub(crate) enum Get {
    Task(Task),
    /// After this long, which a test that pauses time can measure.
    After(Duration, Task),
    Fails(A2AError),
    /// Never, and `Script::asked` is notified when it is asked.
    Hangs,
}

pub(crate) type Item = Result<StreamResponse, A2AError>;

/// How a scripted `subscribe_to_task` answers.
pub(crate) enum Sub {
    /// These items, then the stream ends.
    Ends(Vec<Item>),
    /// These items, then nothing more, with the stream open.
    Stays(Vec<Item>),
    /// These items, then the stream ends after this long, as a proxy that
    /// cuts a connection would.
    EndsAfter(Duration, Vec<Item>),
    Refused(A2AError),
}

/// What the transport was asked, with the service params of the call.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Seen {
    Send(Box<SendMessageRequest>),
    Get(GetTaskRequest),
    List(ListTasksRequest),
    Subscribe(SubscribeToTaskRequest),
    Push(Box<TaskPushNotificationConfig>),
}

#[derive(Default)]
pub(crate) struct Script {
    pub gets: Mutex<VecDeque<Get>>,
    pub subscribes: Mutex<VecDeque<Sub>>,
    pub seen: Mutex<Vec<(Seen, ServiceParams)>>,
    pub asked: Notify,
}

impl Script {
    pub fn new(gets: Vec<Get>, subscribes: Vec<Sub>) -> (Arc<Script>, ScriptTransport) {
        let script = Arc::new(Script {
            gets: Mutex::new(gets.into()),
            subscribes: Mutex::new(subscribes.into()),
            ..Script::default()
        });
        (script.clone(), ScriptTransport(script))
    }

    /// The requests of one kind, in order.
    pub fn requests<R>(&self, pick: impl Fn(&Seen) -> Option<&R>) -> Vec<R>
    where
        R: Clone,
    {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .filter_map(|(seen, _)| pick(seen))
            .cloned()
            .collect()
    }

    pub fn gets(&self) -> Vec<GetTaskRequest> {
        self.requests(|seen| match seen {
            Seen::Get(request) => Some(request),
            _ => None,
        })
    }

    pub fn pushes(&self) -> Vec<TaskPushNotificationConfig> {
        self.requests(|seen| match seen {
            Seen::Push(config) => Some(&**config),
            _ => None,
        })
    }

    pub fn subscribes(&self) -> Vec<SubscribeToTaskRequest> {
        self.requests(|seen| match seen {
            Seen::Subscribe(request) => Some(request),
            _ => None,
        })
    }
}

pub(crate) struct ScriptTransport(Arc<Script>);

impl ScriptTransport {
    fn note(&self, seen: Seen, params: &ServiceParams) {
        self.0.seen.lock().unwrap().push((seen, params.clone()));
    }
}

fn unscripted<T>() -> Result<T, A2AError> {
    Err(A2AError::unsupported_operation("not scripted"))
}

#[async_trait]
impl Transport for ScriptTransport {
    async fn send_message(
        &self,
        params: &ServiceParams,
        req: &SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError> {
        self.note(Seen::Send(Box::new(req.clone())), params);
        let status = TaskStatus::new(TaskState::Completed);
        Ok(SendMessageResponse::Task(Task::new("t1", "c1", status)))
    }

    async fn send_streaming_message(
        &self,
        _: &ServiceParams,
        _: &SendMessageRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        unscripted()
    }

    async fn get_task(
        &self,
        params: &ServiceParams,
        req: &GetTaskRequest,
    ) -> Result<Task, A2AError> {
        self.note(Seen::Get(req.clone()), params);
        let next = self.0.gets.lock().unwrap().pop_front();
        match next.expect("a scripted answer for get_task") {
            Get::Task(task) => Ok(task),
            Get::After(wait, task) => {
                tokio::time::sleep(wait).await;
                Ok(task)
            }
            Get::Fails(error) => Err(error),
            Get::Hangs => {
                self.0.asked.notify_one();
                futures::future::pending().await
            }
        }
    }

    async fn list_tasks(
        &self,
        params: &ServiceParams,
        req: &ListTasksRequest,
    ) -> Result<ListTasksResponse, A2AError> {
        self.note(Seen::List(req.clone()), params);
        Ok(ListTasksResponse::new(vec![], String::new(), 0, 0))
    }

    async fn cancel_task(
        &self,
        _: &ServiceParams,
        _: &CancelTaskRequest,
    ) -> Result<Task, A2AError> {
        unscripted()
    }

    async fn subscribe_to_task(
        &self,
        params: &ServiceParams,
        req: &SubscribeToTaskRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.note(Seen::Subscribe(req.clone()), params);
        let next = self.0.subscribes.lock().unwrap().pop_front();
        match next.expect("a scripted answer for subscribe_to_task") {
            Sub::Ends(items) => Ok(stream::iter(items).boxed()),
            Sub::Stays(items) => Ok(stream::iter(items).chain(stream::pending()).boxed()),
            Sub::EndsAfter(wait, items) => {
                let cut = stream::once(tokio::time::sleep(wait)).filter_map(|()| async { None });
                Ok(stream::iter(items).chain(cut).boxed())
            }
            Sub::Refused(error) => Err(error),
        }
    }

    async fn create_push_config(
        &self,
        params: &ServiceParams,
        req: &TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        self.note(Seen::Push(Box::new(req.clone())), params);
        Ok(req.clone())
    }

    async fn get_push_config(
        &self,
        _: &ServiceParams,
        _: &GetTaskPushNotificationConfigRequest,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        unscripted()
    }

    async fn list_push_configs(
        &self,
        _: &ServiceParams,
        _: &ListTaskPushNotificationConfigsRequest,
    ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError> {
        unscripted()
    }

    async fn delete_push_config(
        &self,
        _: &ServiceParams,
        _: &DeleteTaskPushNotificationConfigRequest,
    ) -> Result<(), A2AError> {
        unscripted()
    }

    async fn get_extended_agent_card(
        &self,
        _: &ServiceParams,
        _: &GetExtendedAgentCardRequest,
    ) -> Result<AgentCard, A2AError> {
        unscripted()
    }

    async fn destroy(&self) -> Result<(), A2AError> {
        Ok(())
    }
}
