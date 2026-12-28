//! The completed stage (`CompletedGatewayFilter`): once an exchange is over (its response body
//! delivered, broken, or abandoned by the client), the route's completed filters judge how its
//! upstream fared.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use bytes::Bytes;
use hyper::body::{Body, Frame, SizeHint};
use r7_journal::Waiting;

use crate::body::{BoxError, ClientOutcome, RtBody, with_rest};
use crate::breaker::{Mark, Outcome, OutcomeKind};
use crate::extension::{self, Kept};
use crate::filters::{RtFilter, SimpleMetrics};
use crate::metrics::Ended;
use crate::recording::Finished;
use crate::runtime::Route;

/// What the completed filters are told about one exchange.
pub struct Completion {
    pub route: Arc<Route>,
    /// Each breaker's mark, by the address of its filter
    pub marks: Vec<(usize, Mark)>,
    /// Whether the upstream relay started
    pub proxied: bool,
    /// Whether the upstream caused r7's own 5xx answer (`upstreamFailedToAnswer`)
    pub upstream_failed: bool,
    /// The response head: how long after the relay started it came, and its status
    pub head: Option<(Duration, u16)>,
    pub upgraded: bool,
    /// Whether the client got r7's own answer after the relay failed, even past a head
    pub own_answer: bool,
    /// What is journaled of the exchange, if anything
    pub journal: Option<Arc<Finished>>,
    /// Whether the client gets the upstream's response, and not r7's own
    pub relayed: bool,
    /// Whether the client has all it gets, whatever still comes of the upstream's body
    pub sent: bool,
    /// What the route's `SimpleMetrics` count, if it has any
    pub counted: Option<Counted>,
    /// What an extension is shown of it, if the route has any
    pub kept: Option<Box<Kept>>,
}

/// What a `SimpleMetrics` counts of one exchange, apart from what its [`Completion`] says.
pub struct Counted {
    /// The route the request matched, whichever answered it
    pub matched: Arc<Route>,
    /// The filters whose request phase ran, by address: each counts the exchange as active
    pub started: Vec<usize>,
    pub since: Instant,
    pub status: u16,
    pub request_head_bytes: u64,
    /// The client's body, if it was read
    pub request_body: Option<ClientOutcome>,
    pub response_head_bytes: u64,
    /// What was read of the response's body for the client
    pub response_body_bytes: u64,
}

impl Counted {
    fn count(&self, filter: &Arc<RtFilter>, metrics: &SimpleMetrics, exchange: &Completion) {
        let counters = self.matched.counters(metrics);
        if self.started.contains(&(Arc::as_ptr(filter) as usize)) {
            counters.request_left();
        }
        counters.ended(&Ended {
            client: self.status,
            upstream: exchange.head.map(|(_, status)| status),
            proxied: exchange.proxied,
            request_head_bytes: self.request_head_bytes,
            request_body_bytes: self.request_body.as_ref().map_or(0, ClientOutcome::read),
            response_head_bytes: self.response_head_bytes,
            response_body_bytes: self.response_body_bytes,
            journal_bytes: exchange.journal.as_ref().map_or(0, |j| j.recorder().bytes_written()),
            duration: self.since.elapsed(),
        });
    }
}

/// How the response body ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    Delivered,
    BodyFailed,
    ClientAborted,
}

impl Completion {
    /// `ServerExchange.upstreamOutcome`.
    pub fn outcome(&self, ending: Ending) -> Outcome {
        let kind = if !self.proxied {
            OutcomeKind::NotAsked
        } else if self.head.is_none() {
            if self.upstream_failed {
                OutcomeKind::NoResponse
            } else {
                OutcomeKind::NotAsked
            }
        } else if self.own_answer && !self.upgraded {
            // A head and no end: the upstream's failure (an unsolicited 101) or r7's own
            // refusal (a 101 it cannot tunnel)
            if self.upstream_failed {
                OutcomeKind::NoResponse
            } else {
                OutcomeKind::NotAsked
            }
        } else if self.upgraded || ending == Ending::Delivered {
            OutcomeKind::Answered
        } else if ending == Ending::ClientAborted {
            OutcomeKind::ClientAborted
        } else {
            OutcomeKind::BodyFailed
        };
        Outcome {
            kind,
            head: self.head.map(|(d, _)| d),
            status: self.head.map(|(_, s)| s),
        }
    }

    /// Runs the completed filters, in reverse.
    pub fn complete(self, ending: Ending) {
        if let Some(journal) = &self.journal {
            journal.complete(self.relayed && ending == Ending::Delivered);
        }
        let outcome = self.outcome(ending);
        for filter in self.route.completed.iter().rev() {
            match filter.as_ref() {
                RtFilter::CircuitBreaker(breaker) => {
                    let key = Arc::as_ptr(filter) as usize;
                    let mark = self.marks.iter().find(|(k, _)| *k == key).map(|(_, m)| *m);
                    breaker.completed(mark, outcome);
                }
                RtFilter::SimpleMetrics(metrics) => {
                    if let Some(counted) = &self.counted {
                        counted.count(filter, metrics, &self);
                    }
                }
                RtFilter::Extension(filter) => extension::completed(filter.as_ref(), &self, outcome, ending),
                _ => {}
            }
        }
    }
}

/// The client response body, completing the exchange when it ends, fails or is dropped.
pub struct Completing {
    inner: RtBody,
    record: Option<Completion>,
    waiting: Waiting,
    /// The response carries no body on the wire (`HEAD`, `1xx`, `204`, `304`), so hyper drops
    /// it unread: that is the exchange delivered, not a client gone
    bodiless: bool,
    /// The same for a `205`, for which hyper would read it
    hidden: bool,
    /// Whether what is read of it is this exchange's, and counts
    counts: bool,
    /// What was read of the body and is more than the journal takes at once
    rest: Bytes,
}

impl Completing {
    pub fn wrap(inner: RtBody, record: Completion, bodiless: bool) -> RtBody {
        Self::boxed(inner, record, bodiless, true, false)
    }

    /// A body the client does not get, though hyper would send one.
    pub fn hidden(inner: RtBody, record: Completion) -> RtBody {
        Self::boxed(inner, record, true, true, true)
    }

    /// A body that r7's own answer went out in place of, to be read to its end.
    pub fn unsent(inner: RtBody, record: Completion) -> RtBody {
        Self::boxed(inner, record, false, false, false)
    }

    fn boxed(inner: RtBody, record: Completion, bodiless: bool, counts: bool, hidden: bool) -> RtBody {
        RtBody::new(Self {
            inner,
            record: Some(record),
            waiting: Waiting::default(),
            bodiless,
            hidden,
            counts,
            rest: Bytes::new(),
        })
    }

    fn is_read(&self) -> bool {
        self.rest.is_empty() && self.inner.is_end_stream()
    }

    fn end(&mut self, ending: Ending) {
        if let Some(record) = self.record.take() {
            record.complete(ending);
        }
    }
}

impl Drop for Completing {
    fn drop(&mut self) {
        if self.is_read() {
            self.end(Ending::Delivered);
        } else if self.bodiless {
            // The client gets no body, but the upstream may still be sending one (a response
            // filter set 204 or 304): read it to its end, as Java does, so the verdict is the
            // upstream's and its connection can be used again
            let Some(mut record) = self.record.take() else { return };
            record.sent = true;
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    let rest = Completing {
                        inner: std::mem::replace(&mut self.inner, crate::body::empty()),
                        record: Some(record),
                        waiting: Waiting::default(),
                        bodiless: false,
                        hidden: false,
                        counts: self.counts,
                        rest: std::mem::take(&mut self.rest),
                    };
                    handle.spawn(async move { drain(RtBody::new(rest)).await });
                }
                Err(_) => record.complete(Ending::Delivered),
            }
        } else {
            self.end(Ending::ClientAborted);
        }
    }
}

/// Reads a body nobody will see to its end.
pub async fn drain(mut body: RtBody) -> Ending {
    use http_body_util::BodyExt;
    loop {
        match body.frame().await {
            None => return Ending::Delivered,
            Some(Err(_)) => return Ending::BodyFailed,
            Some(Ok(_)) => {}
        }
    }
}

impl Body for Completing {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = &mut *self;
        if this.hidden {
            return Poll::Ready(None);
        }
        if let Some(journal) = this.record.as_ref().and_then(|r| r.journal.as_ref()) {
            ready!(journal.recorder().poll_ready(cx, &mut this.waiting));
        }
        if this.rest.is_empty() {
            match ready!(Pin::new(&mut this.inner).poll_frame(cx)) {
                None => {
                    this.end(Ending::Delivered);
                    return Poll::Ready(None);
                }
                Some(Err(e)) => {
                    this.end(Ending::BodyFailed);
                    return Poll::Ready(Some(Err(e)));
                }
                Some(Ok(frame)) => match frame.into_data() {
                    Ok(data) => this.rest = data,
                    Err(trailers) => return Poll::Ready(Some(Ok(trailers))),
                },
            }
        }
        let data = match &mut this.record {
            Some(Completion {
                journal: Some(journal),
                own_answer,
                ..
            }) => {
                let data = journal.recorder().next_of_response(&mut this.rest);
                if !journal.recorder().response_body(&data) {
                    // Not the upstream's failure: the client gets no more than was recorded
                    *own_answer = true;
                    this.end(Ending::BodyFailed);
                    return Poll::Ready(Some(Err("response body not journaled".into())));
                }
                data
            }
            _ => std::mem::take(&mut this.rest),
        };
        if this.counts
            && let Some(Completion {
                counted: Some(counted), ..
            }) = &mut this.record
        {
            counted.response_body_bytes += data.len() as u64;
        }
        Poll::Ready(Some(Ok(Frame::data(data))))
    }

    fn is_end_stream(&self) -> bool {
        self.hidden || self.is_read()
    }

    fn size_hint(&self) -> SizeHint {
        if self.hidden {
            return SizeHint::with_exact(0);
        }
        with_rest(&self.inner.size_hint(), &self.rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn a_suppressed_body_is_judged_by_how_it_ends() {
        assert_eq!(drain(crate::body::full("unseen")).await, Ending::Delivered);
        assert_eq!(drain(Broken(false).boxed()).await, Ending::BodyFailed);
    }

    /// One frame, then a failure.
    struct Broken(bool);

    impl Body for Broken {
        type Data = Bytes;
        type Error = BoxError;

        fn poll_frame(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
            if self.0 {
                return Poll::Ready(Some(Err("cut".into())));
            }
            self.0 = true;
            Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"part")))))
        }
    }
}
