//! Bodies as they pass through the gateway: r7's own answers, the client's request body on its
//! way upstream, and the upstream's response body on its way to the client.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt;
use http_body_util::combinators::BoxBody;
use hyper::body::Incoming;
use tokio::time::{Instant, Sleep};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Every body the gateway sends, to the client or upstream.
pub type RtBody = BoxBody<Bytes, BoxError>;

pub fn full(bytes: impl Into<Bytes>) -> RtBody {
    http_body_util::Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed()
}

pub fn empty() -> RtBody {
    http_body_util::Empty::new().map_err(|never| match never {}).boxed()
}

/// Why the client's body stopped on its way upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientFailure {
    None = 0,
    /// More than the route or the server allows.
    TooLarge = 1,
    /// The client broke its framing or went away.
    Bad = 2,
}

/// What became of the client's body, read after the upstream exchange fails.
#[derive(Debug, Clone, Default)]
pub struct ClientOutcome(Arc<AtomicU8>);

impl ClientOutcome {
    pub fn get(&self) -> ClientFailure {
        match self.0.load(Ordering::Acquire) {
            1 => ClientFailure::TooLarge,
            2 => ClientFailure::Bad,
            _ => ClientFailure::None,
        }
    }

    fn set(&self, failure: ClientFailure) {
        let _ = self
            .0
            .compare_exchange(0, failure as u8, Ordering::AcqRel, Ordering::Acquire);
    }
}

#[derive(Debug)]
struct ClientBodyError(&'static str);

impl std::fmt::Display for ClientBodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ClientBodyError {}

/// The client's body, cut off with an error once it passes `limit` bytes.
pub struct ClientBody {
    inner: Incoming,
    limit: u64,
    read: u64,
    outcome: ClientOutcome,
}

impl ClientBody {
    pub fn new(inner: Incoming, limit: u64, outcome: ClientOutcome) -> Self {
        Self {
            inner,
            limit,
            read: 0,
            outcome,
        }
    }
}

impl Body for ClientBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = &mut *self;
        match ready!(Pin::new(&mut this.inner).poll_frame(cx)) {
            None => Poll::Ready(None),
            Some(Err(e)) => {
                this.outcome.set(ClientFailure::Bad);
                Poll::Ready(Some(Err(e.into())))
            }
            Some(Ok(frame)) => {
                let Ok(data) = frame.into_data() else {
                    // Trailers are not relayed
                    return Poll::Ready(None);
                };
                this.read += data.len() as u64;
                if this.read > this.limit {
                    this.outcome.set(ClientFailure::TooLarge);
                    return Poll::Ready(Some(Err(Box::new(ClientBodyError("request body too large")))));
                }
                Poll::Ready(Some(Ok(Frame::data(data))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[derive(Debug)]
pub struct ReadTimeout;

impl std::fmt::Display for ReadTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("upstream read timed out")
    }
}

impl std::error::Error for ReadTimeout {}

/// The upstream's body: each read bounded by the read timeout, and `on_end` called once it
/// has all arrived, which hands the connection back to its pool. Dropped before its end, the
/// connection closes.
pub struct UpstreamBody {
    inner: Incoming,
    read_timeout: Duration,
    timer: Pin<Box<Sleep>>,
    on_end: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl UpstreamBody {
    pub fn new(inner: Incoming, read_timeout: Duration, on_end: Box<dyn FnOnce() + Send + Sync>) -> Self {
        Self {
            inner,
            read_timeout,
            timer: Box::pin(tokio::time::sleep(read_timeout)),
            on_end: Some(on_end),
        }
    }
}

impl Drop for UpstreamBody {
    fn drop(&mut self) {
        // A body with nothing left to read, such as a HEAD answer's, is never polled
        if self.inner.is_end_stream()
            && let Some(on_end) = self.on_end.take()
        {
            on_end();
        }
    }
}

impl Body for UpstreamBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(None) => {
                if let Some(on_end) = this.on_end.take() {
                    on_end();
                }
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(e))) => {
                this.on_end = None;
                Poll::Ready(Some(Err(e.into())))
            }
            Poll::Ready(Some(Ok(frame))) => {
                let deadline = Instant::now() + this.read_timeout;
                this.timer.as_mut().reset(deadline);
                match frame.into_data() {
                    Ok(data) => Poll::Ready(Some(Ok(Frame::data(data)))),
                    // Trailers are not relayed
                    Err(_) => {
                        if let Some(on_end) = this.on_end.take() {
                            on_end();
                        }
                        Poll::Ready(None)
                    }
                }
            }
            Poll::Pending => {
                ready!(this.timer.as_mut().poll(cx));
                this.on_end = None;
                Poll::Ready(Some(Err(Box::new(ReadTimeout))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
