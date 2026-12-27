//! Bodies as they pass through the gateway: r7's own answers, the client's request body on its
//! way upstream, and the upstream's response body on its way to the client.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt;
use http_body_util::combinators::BoxBody;
use hyper::body::Incoming;
use r7_journal::Waiting;
use tokio::time::{Instant, Sleep};

use crate::recording::Recorder;
use crate::upstream::Lease;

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
    /// It was to be journaled, and the journal refused it
    Unrecorded = 3,
}

/// What became of the client's body: whether it failed, read after the upstream exchange
/// fails, and when it was all sent, from which the wait for the response head is timed.
#[derive(Debug, Clone)]
pub struct ClientOutcome(Arc<OutcomeState>);

#[derive(Debug)]
struct OutcomeState {
    failure: AtomicU8,
    created: std::time::Instant,
    /// Bytes read of it
    read: AtomicU64,
    /// Milliseconds since `created` plus one when the body ended; 0 while it is still going
    sent: AtomicU64,
}

impl Default for ClientOutcome {
    fn default() -> Self {
        Self(Arc::new(OutcomeState {
            failure: AtomicU8::new(0),
            created: std::time::Instant::now(),
            read: AtomicU64::new(0),
            sent: AtomicU64::new(0),
        }))
    }
}

impl ClientOutcome {
    pub fn get(&self) -> ClientFailure {
        match self.0.failure.load(Ordering::Acquire) {
            1 => ClientFailure::TooLarge,
            2 => ClientFailure::Bad,
            3 => ClientFailure::Unrecorded,
            _ => ClientFailure::None,
        }
    }

    fn set(&self, failure: ClientFailure) {
        let _ = self
            .0
            .failure
            .compare_exchange(0, failure as u8, Ordering::AcqRel, Ordering::Acquire);
    }

    /// How much of the body the client sent before it was over.
    pub fn read(&self) -> u64 {
        self.0.read.load(Ordering::Relaxed)
    }

    fn mark_sent(&self) {
        let since = u64::try_from(self.0.created.elapsed().as_millis()).unwrap_or(u64::MAX - 1);
        let _ = self
            .0
            .sent
            .compare_exchange(0, since + 1, Ordering::AcqRel, Ordering::Acquire);
    }

    /// When the whole body had gone upstream, if it has.
    pub fn sent_at(&self) -> Option<std::time::Instant> {
        match self.0.sent.load(Ordering::Acquire) {
            0 => None,
            ms => Some(self.0.created + Duration::from_millis(ms - 1)),
        }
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
    recorder: Option<Recorder>,
    waiting: Waiting,
    /// What was read of the body and is more than the journal takes at once
    rest: Bytes,
}

impl ClientBody {
    pub fn new(inner: Incoming, limit: u64, outcome: ClientOutcome, recorder: Option<Recorder>) -> Self {
        Self {
            inner,
            limit,
            read: 0,
            outcome,
            recorder,
            waiting: Waiting::default(),
            rest: Bytes::new(),
        }
    }
}

impl Body for ClientBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = &mut *self;
        if let Some(recorder) = &this.recorder {
            ready!(recorder.poll_ready(cx, &mut this.waiting));
        }
        if this.rest.is_empty() {
            match ready!(Pin::new(&mut this.inner).poll_frame(cx)) {
                None => {
                    this.outcome.mark_sent();
                    return Poll::Ready(None);
                }
                Some(Err(e)) => {
                    this.outcome.set(ClientFailure::Bad);
                    return Poll::Ready(Some(Err(e.into())));
                }
                Some(Ok(frame)) => {
                    let Ok(data) = frame.into_data() else {
                        // Trailers are not relayed
                        this.outcome.mark_sent();
                        return Poll::Ready(None);
                    };
                    this.read += data.len() as u64;
                    this.outcome.0.read.store(this.read, Ordering::Relaxed);
                    if let Some(recorder) = &this.recorder {
                        recorder.count_request_body(data.len());
                    }
                    if this.read > this.limit {
                        this.outcome.set(ClientFailure::TooLarge);
                        return Poll::Ready(Some(Err(Box::new(ClientBodyError("request body too large")))));
                    }
                    this.rest = data;
                }
            }
        }
        let data = match &this.recorder {
            None => std::mem::take(&mut this.rest),
            Some(recorder) => {
                let data = recorder.next_of_request(&mut this.rest);
                if !recorder.request_body(&data) {
                    this.outcome.set(ClientFailure::Unrecorded);
                    return Poll::Ready(Some(Err(Box::new(ClientBodyError("request body not journaled")))));
                }
                data
            }
        };
        if this.is_end_stream() {
            this.outcome.mark_sent();
        }
        Poll::Ready(Some(Ok(Frame::data(data))))
    }

    fn is_end_stream(&self) -> bool {
        self.rest.is_empty() && self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        with_rest(&self.inner.size_hint(), &self.rest)
    }
}

/// The size of a body of which `rest` was read and has not been passed on.
pub fn with_rest(unread: &SizeHint, rest: &Bytes) -> SizeHint {
    let rest = rest.len() as u64;
    let mut size = SizeHint::new();
    if let Some(upper) = unread.upper() {
        size.set_upper(upper + rest);
    }
    size.set_lower(unread.lower() + rest);
    size
}

#[derive(Debug)]
pub struct ReadTimeout;

impl std::fmt::Display for ReadTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("upstream read timed out")
    }
}

impl std::error::Error for ReadTimeout {}

/// The upstream's body: each read bounded by the read timeout, and its connection's lease
/// released once it has all arrived, which hands the connection back to its pool. Dropped
/// before its end, the connection closes.
pub struct UpstreamBody {
    inner: Incoming,
    read_timeout: Duration,
    /// Made when a read first waits: a body that is there when asked for (most are, read with
    /// their head) never sets a timer
    timer: Option<Pin<Box<Sleep>>>,
    /// Whether `timer` times the read now waiting: it starts when a read first finds nothing,
    /// so time the client spends not reading (backpressure) never counts against the upstream
    armed: bool,
    lease: Option<Lease>,
}

impl UpstreamBody {
    pub fn new(inner: Incoming, read_timeout: Duration, lease: Lease) -> Self {
        Self {
            inner,
            read_timeout,
            timer: None,
            armed: false,
            lease: Some(lease),
        }
    }
}

impl Drop for UpstreamBody {
    fn drop(&mut self) {
        // A body with nothing left to read, such as a HEAD answer's, is never polled
        if self.inner.is_end_stream()
            && let Some(lease) = self.lease.take()
        {
            lease.release();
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
                if let Some(lease) = this.lease.take() {
                    lease.release();
                }
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(e))) => {
                this.lease = None;
                Poll::Ready(Some(Err(e.into())))
            }
            Poll::Ready(Some(Ok(frame))) => {
                this.armed = false;
                match frame.into_data() {
                    Ok(data) => Poll::Ready(Some(Ok(Frame::data(data)))),
                    // Trailers are not relayed
                    Err(_) => {
                        if let Some(lease) = this.lease.take() {
                            lease.release();
                        }
                        Poll::Ready(None)
                    }
                }
            }
            Poll::Pending => {
                let timer = match this.timer.take() {
                    Some(mut timer) => {
                        if !this.armed {
                            timer.as_mut().reset(Instant::now() + this.read_timeout);
                        }
                        timer
                    }
                    None => Box::pin(tokio::time::sleep(this.read_timeout)),
                };
                this.armed = true;
                ready!(this.timer.insert(timer).as_mut().poll(cx));
                this.lease = None;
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
