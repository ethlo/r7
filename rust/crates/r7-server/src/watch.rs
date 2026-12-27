//! A client connection's timeouts, as Java's listener keeps them: `idle_timeout` closes a
//! connection that sits between requests (or a WebSocket tunnel that carries nothing either way)
//! for that long, and `request_parse_timeout` closes one that started a request head and did not
//! finish it in time. hyper's own header read timeout is not used: it also runs while a kept-alive
//! connection waits for its next request, which would cut that wait to the parse timeout.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use hyper::body::{Body, Frame, SizeHint};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::body::{BoxError, RtBody};
use crate::stats::Served;

/// What a connection is doing, read by its watchdog.
pub struct Activity {
    opened: Instant,
    /// Requests the pipeline holds, from their head until their response body is done
    in_flight: AtomicUsize,
    /// Milliseconds since `opened` when the current request head started (0 when none is being
    /// read; stored plus one so that 0 stays free)
    head_started: AtomicU64,
    /// Milliseconds since `opened` of the last sign of life: a response finished, or a tunnel
    /// moved bytes
    last_active: AtomicU64,
    /// Wakes the watchdog when a head starts, so that its shorter clock runs from then
    head_begun: tokio::sync::Notify,
}

/// Why the watchdog ends a connection.
#[derive(Debug, PartialEq, Eq)]
pub enum Expired {
    Idle,
    Head,
}

impl Activity {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            opened: Instant::now(),
            in_flight: AtomicUsize::new(0),
            head_started: AtomicU64::new(0),
            last_active: AtomicU64::new(0),
            head_begun: tokio::sync::Notify::new(),
        })
    }

    fn now(&self) -> u64 {
        u64::try_from(self.opened.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Bytes arrived from the client: between requests, they start a head.
    fn read_some(&self) {
        if self.in_flight.load(Ordering::Acquire) == 0 && self.head_started.load(Ordering::Acquire) == 0 {
            self.head_started.store(self.now() + 1, Ordering::Release);
            self.head_begun.notify_one();
        }
    }

    /// Resolves when a request head starts.
    pub async fn head_begun(&self) {
        self.head_begun.notified().await;
    }

    /// A request head is complete and the pipeline has it.
    pub fn begin(&self) {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        self.head_started.store(0, Ordering::Release);
    }

    /// A response is done (its body written or dropped).
    pub fn end(&self) {
        self.touch();
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
    }

    /// A sign of life that restarts the idle clock.
    pub fn touch(&self) {
        self.last_active.store(self.now(), Ordering::Release);
    }

    /// Ok(how long to wait before asking again), or why the connection is over.
    pub fn check(&self, idle: Duration, head: Duration) -> Result<Duration, Expired> {
        let now = self.now();
        let left = |since: u64, limit: Duration| {
            let limit = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
            limit
                .checked_sub(now.saturating_sub(since))
                .filter(|&l| l > 0)
                .map(Duration::from_millis)
        };
        if self.in_flight.load(Ordering::Acquire) > 0 {
            return Ok(idle);
        }
        let started = self.head_started.load(Ordering::Acquire);
        if started > 0 {
            return left(started - 1, head).ok_or(Expired::Head);
        }
        left(self.last_active.load(Ordering::Acquire), idle).ok_or(Expired::Idle)
    }
}

/// The client's socket, telling `Activity` when bytes arrive.
pub struct Watched<S> {
    inner: S,
    activity: Arc<Activity>,
}

impl<S> Watched<S> {
    pub fn new(inner: S, activity: Arc<Activity>) -> Self {
        Self { inner, activity }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Watched<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(polled, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            self.activity.read_some();
        }
        polled
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// A response body that ends its request in `Activity` once it is done or dropped.
pub struct Tracked {
    inner: RtBody,
    activity: Arc<Activity>,
    served: Option<Served>,
}

impl Tracked {
    pub fn wrap(inner: RtBody, activity: Arc<Activity>, served: Option<Served>) -> RtBody {
        RtBody::new(Self {
            inner,
            activity,
            served,
        })
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.activity.end();
    }
}

impl Body for Tracked {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let frame = Pin::new(&mut self.inner).poll_frame(cx);
        if let (Poll::Ready(Some(Ok(frame))), Some(served)) = (&frame, &mut self.served) {
            served.body_bytes_sent += frame.data_ref().map_or(0, |data| data.len() as u64);
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Counts the bytes one direction of a tunnel carried on the client's side of it: those read from
/// the client, or those written to it.
#[derive(Clone, Copy)]
pub enum Carried<'a> {
    Read(&'a std::sync::atomic::AtomicU64),
    Written(&'a std::sync::atomic::AtomicU64),
}

impl Carried<'_> {
    fn read(self, bytes: usize) {
        if let Self::Read(count) = self {
            count.fetch_add(bytes as u64, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn written(self, bytes: usize) {
        if let Self::Written(count) = self {
            count.fetch_add(bytes as u64, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Copies one direction of a tunnel, each transfer a sign of life; ends with a shutdown of the
/// writing side once the reading side closes.
pub async fn pump<R, W>(mut from: R, mut to: W, activity: &Activity, carried: Carried<'_>) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        let read = from.read(&mut buffer).await?;
        if read == 0 {
            return to.shutdown().await;
        }
        carried.read(read);
        let mut rest = &buffer[..read];
        while !rest.is_empty() {
            let written = to.write(rest).await?;
            if written == 0 {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            carried.written(written);
            rest = &rest[written..];
        }
        to.flush().await?;
        activity.touch();
    }
}

/// Resolves once the tunnel has carried nothing either way for `idle`.
pub async fn tunnel_idle(activity: &Activity, idle: Duration) {
    loop {
        match activity.check(idle, idle) {
            Ok(wait) => tokio::time::sleep(wait).await,
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_and_head_clocks() {
        let a = Activity::new();
        let (idle, head) = (Duration::from_secs(30), Duration::from_secs(2));
        assert!(a.check(idle, head).unwrap() <= idle);
        a.read_some();
        assert!(a.check(idle, head).unwrap() <= head);
        a.begin();
        assert_eq!(a.check(idle, head), Ok(idle));
        // A body read during the request is no head
        a.read_some();
        a.end();
        assert!(a.check(idle, head).unwrap() > head);
        assert_eq!(a.check(Duration::ZERO, head), Err(Expired::Idle));
        a.read_some();
        assert_eq!(a.check(idle, Duration::ZERO), Err(Expired::Head));
    }
}
