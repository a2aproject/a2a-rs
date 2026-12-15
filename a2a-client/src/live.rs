// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! The caller's end of a live exchange (`SendLiveMessage`, A2A 1.1, §3.1.12).

use std::pin::Pin;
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
pub struct LiveSession {
    uplink: Option<mpsc::Sender<StreamRequest>>,
    downlink: BoxStream<'static, Result<StreamResponse, A2AError>>,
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
            downlink,
            tenant: None,
        }
    }

    /// Has every request sent on this session carry the tenant of the
    /// selected interface (§8.3.2 rule 4), as the client does for its calls.
    pub fn with_tenant(mut self, tenant: Option<String>) -> Self {
        self.tenant = tenant;
        self
    }

    /// Sends a request after the first. It fails once the uplink is closed or
    /// the server has ended the call.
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
    match &mut request.payload {
        StreamRequestPayload::Request(request) => request.tenant = Some(tenant.to_owned()),
        StreamRequestPayload::Subscribe(request) => request.tenant = Some(tenant.to_owned()),
        _ => {}
    }
    request
}

impl Stream for LiveSession {
    type Item = Result<StreamResponse, A2AError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.downlink.as_mut().poll_next(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use a2a::{Message, Part, Role, SendMessageRequest, SubscribeToTaskRequest};
    use futures::StreamExt;

    use super::*;

    fn request(tenant: &str) -> StreamRequest {
        let message = Message::new(Role::User, vec![Part::text("hello")]);
        let request = SendMessageRequest::new(message).with_tenant(tenant);
        StreamRequest::new(StreamRequestPayload::Request(request)).with_tenant(tenant)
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
        let sent = requests.recv().await.unwrap();
        assert_eq!(sent.tenant.as_deref(), Some("iface"));
        let StreamRequestPayload::Request(inner) = sent.payload else {
            panic!("not a request");
        };
        assert_eq!(inner.tenant.as_deref(), Some("iface"));

        let subscribe = SubscribeToTaskRequest::new("t").with_tenant("caller-chosen");
        let subscribe = StreamRequest::new(StreamRequestPayload::Subscribe(subscribe));
        session.send(subscribe).await.unwrap();
        let sent = requests.recv().await.unwrap();
        let StreamRequestPayload::Subscribe(inner) = sent.payload else {
            panic!("not a subscribe");
        };
        assert_eq!(inner.tenant.as_deref(), Some("iface"));

        // A session of no declared tenant sends what it is given.
        let (session, mut requests) = open_session(4);
        session.send(request("caller-chosen")).await.unwrap();
        let sent = requests.recv().await.unwrap();
        assert_eq!(sent.tenant.as_deref(), Some("caller-chosen"));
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

    struct Flag(Arc<AtomicBool>);

    impl Drop for Flag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// Dropping the session drops both halves of the call, which ends it: the
    /// downlink is what cancels the call, and the uplink what half-closes it.
    #[tokio::test]
    async fn dropping_the_session_drops_both_halves() {
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = Flag(Arc::clone(&dropped));
        let downlink = futures::stream::poll_fn(move |_| {
            let _ = &flag;
            std::task::Poll::Pending
        });
        let (uplink, mut requests) = mpsc::channel(1);
        let session = LiveSession::new(uplink, downlink.boxed());
        drop(session);
        assert!(dropped.load(Ordering::SeqCst));
        assert!(requests.recv().await.is_none());
    }
}
