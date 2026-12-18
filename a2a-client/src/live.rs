// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! The caller's end of a live exchange (`SendLiveMessage`, A2A 1.1, §3.1.12).

use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::task::{Context, Poll};

use a2a::{A2AError, StreamRequest, StreamRequestPayload, StreamResponse};
use futures::Stream;
use futures::stream::BoxStream;
use tokio::sync::mpsc;

/// An open live exchange. It is a [`Stream`] of the downlink: the events of
/// the task the exchange is bound to, and the `StreamError` of each request
/// the agent declined. The stream ends when the server ends the call, at a
/// terminal state. Dropping the session cancels the call.
///
/// The request that opened the exchange has been sent. [`send`](Self::send)
/// sends the others, and [`close_uplink`](Self::close_uplink) half-closes:
/// the exchange goes on delivering until the task is terminal.
///
/// On JSON-RPC and REST (§5.9) the downlink is the response to the call that
/// opens it, and each request after the first is a `SendMessage` of its own,
/// with `returnImmediately`:
///
/// - The session reads the downlink into a buffer of its own, whether or not
///   the caller polls it. The later requests are ordered calls, each sent once
///   the one before it is answered, and only while that buffer has room for
///   the events it causes: a caller that sends faster than it reads waits in
///   [`send`](Self::send) instead of lagging the task's channel on the server.
/// - Every first request opens the downlink, as on gRPC. One that names a task
///   continues it, and the first event is the task with the request applied.
///   One that names none creates a task, and the first event is that task. A
///   first request the server refuses opens no session: the call fails with
///   the error a unary call would have.
/// - An accepted request is not answered on the downlink, whose events are
///   those it causes. A rejection is, as on gRPC, as a `StreamError` with the
///   `google.rpc.Code` of the error of the call, and so is the failure of a
///   call that is not the request's own, such as a task that does not exist.
/// - [`send`](Self::send) fails once the downlink has ended, and no request
///   is sent after that: one still waiting is dropped, and the outcome of a
///   call in flight is delivered before the end.
/// - The interceptors of the client (`before` and `after`) run once, when the
///   exchange opens. A later request is sent with the parameters of the
///   opening, so a short-lived token can go stale on a long session.
pub struct LiveSession {
    uplink: Option<mpsc::Sender<StreamRequest>>,
    // Behind a mutex only to make the session `Sync`: `send` takes `&self`, so
    // a future that sends on a session is `Send` only if `&LiveSession` is.
    downlink: Mutex<BoxStream<'static, Result<StreamResponse, A2AError>>>,
    tenant: Option<String>,
}

impl LiveSession {
    /// A session over a transport's channels: what is sent on `uplink` goes
    /// to the server, and `downlink` is what the server sends back.
    pub fn new(
        uplink: mpsc::Sender<StreamRequest>,
        downlink: BoxStream<'static, Result<StreamResponse, A2AError>>,
    ) -> Self {
        LiveSession {
            uplink: Some(uplink),
            downlink: Mutex::new(downlink),
            tenant: None,
        }
    }

    /// Has every request sent on this session carry the tenant of the
    /// selected interface (§8.3.2 rule 4), as the client does for its calls.
    pub fn with_tenant(mut self, tenant: Option<String>) -> Self {
        self.tenant = tenant;
        self
    }

    /// Sends a request after the first. It waits while the session is not
    /// ready for it, and fails once the uplink is closed or the server has
    /// ended the call.
    pub async fn send(&self, mut request: StreamRequest) -> Result<(), A2AError> {
        if let Some(tenant) = &self.tenant {
            request = for_tenant(request, tenant);
        }
        let closed = || A2AError::invalid_request("the live exchange accepts no more requests");
        let uplink = self.uplink.as_ref().ok_or_else(closed)?;
        uplink.send(request).await.map_err(|_| closed())
    }

    /// Half-closes the exchange: no request follows. The downlink goes on
    /// until the server ends it.
    pub fn close_uplink(&mut self) {
        self.uplink = None;
    }
}

/// `request` for the tenant of the selected interface (§8.3.2 rule 4): it
/// replaces the tenant of the stream request and that of its payload, which
/// the server would otherwise prefer.
pub(crate) fn for_tenant(mut request: StreamRequest, tenant: &str) -> StreamRequest {
    request.tenant = Some(tenant.to_owned());
    if let StreamRequestPayload::Request(inner) = &mut request.payload {
        inner.tenant = Some(tenant.to_owned());
    }
    if let StreamRequestPayload::Subscribe(inner) = &mut request.payload {
        inner.tenant = Some(tenant.to_owned());
    }
    request
}

impl Stream for LiveSession {
    type Item = Result<StreamResponse, A2AError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let downlink = self.downlink.get_mut();
        downlink
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .poll_next(cx)
    }
}

#[cfg(test)]
mod tests {
    use a2a::{Message, Part, Role, SendMessageRequest, SubscribeToTaskRequest};
    use futures::StreamExt;

    use super::*;

    fn request(tenant: &str) -> StreamRequest {
        let message = Message::new(Role::User, vec![Part::text("hello")]).with_message_id("m");
        let request = SendMessageRequest::new(message).with_tenant(tenant);
        StreamRequest::new(StreamRequestPayload::Request(request)).with_tenant(tenant)
    }

    fn subscribe(tenant: &str) -> StreamRequest {
        let request = SubscribeToTaskRequest::new("t").with_tenant(tenant);
        StreamRequest::new(StreamRequestPayload::Subscribe(request)).with_tenant(tenant)
    }

    fn open_session(buffer: usize) -> (LiveSession, mpsc::Receiver<StreamRequest>) {
        let (uplink, requests) = mpsc::channel(buffer);
        (
            LiveSession::new(uplink, futures::stream::empty().boxed()),
            requests,
        )
    }

    /// The interface's tenant replaces the caller's, on the stream request
    /// and on the payload the server would otherwise read it from.
    #[tokio::test]
    async fn the_selected_tenant_replaces_a_callers() {
        let (session, mut requests) = open_session(4);
        let session = session.with_tenant(Some("iface".into()));
        session.send(request("caller-chosen")).await.unwrap();
        assert_eq!(requests.recv().await.unwrap(), request("iface"));
        session.send(subscribe("caller-chosen")).await.unwrap();
        assert_eq!(requests.recv().await.unwrap(), subscribe("iface"));

        // A session of no declared tenant sends what it is given.
        let (session, mut requests) = open_session(4);
        session.send(request("caller-chosen")).await.unwrap();
        assert_eq!(requests.recv().await.unwrap(), request("caller-chosen"));
    }

    /// A future that sends on a session is `Send`, so an agent can drive an
    /// exchange from a task it spawns.
    #[tokio::test]
    async fn a_session_can_send_from_a_send_future() {
        fn is_send<T: Send>(_: &T) {}
        let (session, mut requests) = open_session(1);
        let sending = async move { session.send(request("t")).await };
        is_send(&sending);
        sending.await.unwrap();
        assert_eq!(requests.recv().await.unwrap(), request("t"));
    }

    /// Half-closing twice is the same as once, and a request after it is
    /// refused, not lost.
    #[tokio::test]
    async fn a_half_close_is_final() {
        let (mut session, mut requests) = open_session(4);
        session.close_uplink();
        session.close_uplink();
        let error = session.send(request("t")).await.unwrap_err();
        assert_eq!(error.code, a2a::error_code::INVALID_REQUEST);
        assert!(requests.recv().await.is_none());
    }

    /// A call the server has ended takes no more requests: the send fails
    /// instead of waiting.
    #[tokio::test]
    async fn a_request_after_the_call_ended_is_refused() {
        let (session, requests) = open_session(1);
        drop(requests);
        let error = session.send(request("t")).await.unwrap_err();
        assert_eq!(error.code, a2a::error_code::INVALID_REQUEST);
    }

    /// Dropping the session drops both halves of the call, which ends it: the
    /// downlink is what cancels the call, and the uplink what half-closes it.
    #[tokio::test]
    async fn dropping_the_session_drops_both_halves() {
        let (events, downlink) = mpsc::channel(1);
        let (uplink, mut requests) = mpsc::channel(1);
        let downlink = tokio_stream::wrappers::ReceiverStream::new(downlink);
        let session = LiveSession::new(uplink, downlink.boxed());
        assert!(!events.is_closed());
        drop(session);
        assert!(events.is_closed());
        assert!(requests.recv().await.is_none());
    }
}
