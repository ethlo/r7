//! The completed stage (`CompletedGatewayFilter`): once an exchange is over (its response body
//! delivered, broken, or abandoned by the client), the route's completed filters judge how its
//! upstream fared.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use hyper::body::{Body, Frame, SizeHint};

use crate::body::{BoxError, RtBody};
use crate::breaker::{Mark, Outcome, OutcomeKind};
use crate::filters::RtFilter;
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
        if self.inner.is_end_stream() {
            self.end(Ending::Delivered);
        } else if self.bodiless {
            // The client gets no body, but the upstream may still be sending one (a response
            // filter set 204 or 304): read it to its end, as Java does, so the verdict is the
            // upstream's and its connection can be used again
            let Some(record) = self.record.take() else { return };
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    let rest = Completing {
                        inner: std::mem::replace(&mut self.inner, crate::body::empty()),
                        record: Some(record),
                        bodiless: false,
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
        if let Some(journal) = self.record.as_ref().and_then(|r| r.journal.as_ref()) {
            ready!(journal.recorder().poll_ready(cx));
        }
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        match &polled {
            Poll::Ready(None) => self.end(Ending::Delivered),
            Poll::Ready(Some(Err(_))) => self.end(Ending::BodyFailed),
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref()
                    && let Some(record) = &mut self.record
                    && let Some(journal) = &record.journal
                    && !journal.recorder().response_body(data)
                {
                    // Not the upstream's failure: the client gets no more than was recorded
                    record.own_answer = true;
                    self.end(Ending::BodyFailed);
                    return Poll::Ready(Some(Err("response body not journaled".into())));
                }
            }
            Poll::Pending => {}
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
