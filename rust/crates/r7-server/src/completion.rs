//! The completed stage (`CompletedGatewayFilter`): once an exchange is over (its response body
//! delivered, broken, or abandoned by the client), the route's completed filters judge how its
//! upstream fared.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use hyper::body::{Body, Frame, SizeHint};

use crate::body::{BoxError, RtBody};
use crate::breaker::{Mark, Outcome, OutcomeKind};
use crate::filters::RtFilter;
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
        let outcome = self.outcome(ending);
        for filter in self.route.completed.iter().rev() {
            if let RtFilter::CircuitBreaker(breaker) = filter.as_ref() {
                let key = Arc::as_ptr(filter) as usize;
                let mark = self.marks.iter().find(|(k, _)| *k == key).map(|(_, m)| *m);
                breaker.completed(mark, outcome);
            }
        }
    }
}

/// The client response body, completing the exchange when it ends, fails or is dropped.
pub struct Completing {
    inner: RtBody,
    record: Option<Completion>,
    /// The response carries no body on the wire (`HEAD`, `1xx`, `204`, `304`), so hyper drops
    /// it unread: that is the exchange delivered, not a client gone
    bodiless: bool,
}

impl Completing {
    pub fn wrap(inner: RtBody, record: Completion, bodiless: bool) -> RtBody {
        RtBody::new(Self {
            inner,
            record: Some(record),
            bodiless,
        })
    }

    fn end(&mut self, ending: Ending) {
        if let Some(record) = self.record.take() {
            record.complete(ending);
        }
    }
}

impl Drop for Completing {
    fn drop(&mut self) {
        let ending = if self.bodiless || self.inner.is_end_stream() {
            Ending::Delivered
        } else {
            Ending::ClientAborted
        };
        self.end(ending);
    }
}

impl Body for Completing {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        match &polled {
            Poll::Ready(None) => self.end(Ending::Delivered),
            Poll::Ready(Some(Err(_))) => self.end(Ending::BodyFailed),
            _ => {}
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
