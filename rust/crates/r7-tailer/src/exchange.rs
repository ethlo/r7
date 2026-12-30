//! One exchange, put together from its journal entries.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Instant;

use r7_journal::events::{Checksum, Fields, IpSource, Level};

/// A header or attribute set in the order it was journaled, repeats included. Names and values
/// are the bytes that arrived, which the outputs read as [`r7_config::text::read`] does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Headers {
    /// Name, value, name, value, ...
    bytes: Vec<u8>,
    /// Where each name and each value ends.
    ends: Vec<(usize, usize)>,
}

impl Headers {
    pub fn push(&mut self, name: &[u8], value: &[u8]) {
        self.bytes.extend_from_slice(name);
        let name_end = self.bytes.len();
        self.bytes.extend_from_slice(value);
        self.ends.push((name_end, self.bytes.len()));
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    /// The name and value at `index`.
    pub fn at(&self, index: usize) -> (&[u8], &[u8]) {
        let start = index.checked_sub(1).map_or(0, |before| self.ends[before].1);
        let (name_end, value_end) = self.ends[index];
        (&self.bytes[start..name_end], &self.bytes[name_end..value_end])
    }

    pub fn iter(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        (0..self.len()).map(|index| self.at(index))
    }

    /// The first value of exactly `name`.
    pub fn first(&self, name: &str) -> Option<&[u8]> {
        self.iter().find(|(n, _)| *n == name.as_bytes()).map(|(_, value)| value)
    }

    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [u8]> {
        self.iter().filter(move |(n, _)| *n == name.as_bytes()).map(|(_, v)| v)
    }
}

impl Fields for Headers {
    fn count(&self) -> usize {
        self.len()
    }
    fn name(&self, index: usize) -> &[u8] {
        self.at(index).0
    }
    fn value(&self, index: usize) -> &[u8] {
        self.at(index).1
    }
}

impl<N: AsRef<[u8]>, V: AsRef<[u8]>> FromIterator<(N, V)> for Headers {
    fn from_iter<T: IntoIterator<Item = (N, V)>>(pairs: T) -> Headers {
        let mut headers = Headers::default();
        for (name, value) in pairs {
            headers.push(name.as_ref(), value.as_ref());
        }
        headers
    }
}

/// One of the four heads of an exchange, as far as it was journaled.
#[derive(Clone, Debug, Default)]
pub struct Head {
    pub level: Option<Level>,
    pub start_line: Option<Vec<u8>>,
    /// `None` when none were journaled, or when they could not be rebuilt from their delta.
    pub headers: Option<Arc<Headers>>,
}

/// A body as its journaled pieces.
#[derive(Clone, Debug, Default)]
pub struct Body {
    pub fragments: Vec<Vec<u8>>,
    /// Over the pieces read, to compare with what the gateway recorded.
    pub observed: Checksum,
}

impl Body {
    pub fn append(&mut self, piece: &[u8]) {
        let so_far = match self.observed {
            Checksum::NotRecorded => 0,
            Checksum::Recorded(crc) => crc,
        };
        self.observed = Checksum::Recorded(crc32c::crc32c_append(so_far, piece));
        self.fragments.push(piece.to_vec());
    }

    pub fn len(&self) -> usize {
        self.fragments.iter().map(Vec::len).sum()
    }

    pub fn sha256(&self) -> [u8; 32] {
        let mut digest = aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256);
        for fragment in &self.fragments {
            digest.update(fragment);
        }
        let mut sum = [0; 32];
        sum.copy_from_slice(digest.finish().as_ref());
        sum
    }

    pub fn is_empty(&self) -> bool {
        self.fragments.iter().all(Vec::is_empty)
    }
}

/// What the end event says. Times are epoch nanoseconds, -1 for an upstream time that never came.
#[derive(Clone, Debug, Default)]
pub struct End {
    pub client_start: i64,
    pub client_end: i64,
    pub proxy_start: i64,
    pub proxy_first_byte_received: i64,
    pub proxy_end: i64,
    pub status: u16,
    pub request_header_bytes: i64,
    pub request_body_bytes: i64,
    pub response_header_bytes: i64,
    pub response_body_bytes: i64,
    pub request_checksum: Checksum,
    pub response_checksum: Checksum,
    pub request_body_truncated: bool,
    pub response_body_truncated: bool,
    pub attributes: Headers,
}

#[derive(Clone, Debug)]
pub struct Exchange {
    pub request_id: String,
    pub remote_address: Option<IpAddr>,
    pub remote_address_source: Option<IpSource>,
    pub client_request: Head,
    pub upstream_request: Head,
    pub upstream_response: Head,
    /// False for an upstream head r7 refused to relay, answering the client itself: the response
    /// body is then r7's own.
    pub upstream_response_relayed: bool,
    pub client_response: Head,
    pub request_body: Body,
    pub response_body: Body,
    /// `None` for an exchange that was given up on before its end event.
    pub end: Option<End>,
    /// When its first event was read here.
    pub created: Instant,
}

impl Exchange {
    pub fn new(request_id: String) -> Exchange {
        Exchange {
            request_id,
            remote_address: None,
            remote_address_source: None,
            client_request: Head::default(),
            upstream_request: Head::default(),
            upstream_response: Head::default(),
            upstream_response_relayed: true,
            client_response: Head::default(),
            request_body: Body::default(),
            response_body: Body::default(),
            end: None,
            created: Instant::now(),
        }
    }

    /// Whether it went to an upstream: by its times, or without an end event by the heads there.
    pub fn was_proxied(&self) -> bool {
        match &self.end {
            Some(end) => end.proxy_start != -1,
            None => self.upstream_request.start_line.is_some() || self.upstream_response.start_line.is_some(),
        }
    }

    /// Whether the head r7 sent upstream was journaled and is not here. It is journaled at every
    /// level that has an end event.
    pub fn lost_upstream_request(&self) -> bool {
        self.end.as_ref().is_some_and(|end| end.proxy_start != -1) && self.upstream_request.level.is_none()
    }

    /// Whether the upstream's head was journaled and is not here. Without another trace of the
    /// response side it cannot be told from one that is not journaled.
    pub fn lost_upstream_response(&self) -> bool {
        self.end.as_ref().is_some_and(|end| {
            let journaled = self.client_response.level.is_some() || end.response_checksum != Checksum::NotRecorded;
            end.proxy_first_byte_received != -1 && journaled && self.upstream_response.level.is_none()
        })
    }

    /// As [`Self::lost_upstream_response`], for the head sent to the client.
    pub fn lost_client_response(&self) -> bool {
        self.end.as_ref().is_some_and(|end| {
            let journaled = self.upstream_response.level.is_some() || end.response_checksum != Checksum::NotRecorded;
            journaled && self.client_response.level.is_none()
        })
    }

    /// The checksum the gateway recorded of a body and that of what was read of it, if they
    /// differ. A recorded one is the whole condition: a body nothing was read of does not match it.
    pub fn mismatch(&self, kind: BodyKind) -> Option<(Checksum, Checksum)> {
        let end = self.end.as_ref()?;
        let (journaled, observed) = match kind {
            BodyKind::Request => (end.request_checksum, self.request_body.observed),
            BodyKind::Response => (end.response_checksum, self.response_body.observed),
        };
        (journaled != Checksum::NotRecorded && journaled != observed).then_some((journaled, observed))
    }
}

/// Why an exchange is not a whole record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Incomplete {
    /// Its end event came, but its start was never read.
    NoStartEvent,
    /// Its end event says no status.
    NoStatus,
    /// No end event within `max_age`.
    TimedOut,
    /// Given up on to make room.
    CapacityEvicted,
}

impl Incomplete {
    pub fn name(self) -> &'static str {
        match self {
            Incomplete::NoStartEvent => "NO_START_EVENT",
            Incomplete::NoStatus => "NO_STATUS",
            Incomplete::TimedOut => "TIMED_OUT",
            Incomplete::CapacityEvicted => "CAPACITY_EVICTED",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyKind {
    Request,
    Response,
}

impl BodyKind {
    pub fn name(self) -> &'static str {
        match self {
            BodyKind::Request => "REQUEST",
            BodyKind::Response => "RESPONSE",
        }
    }
}

/// Why a consumer did not take what it was given. The entry is offered again, and nothing after
/// it is read until it is taken.
pub type Refusal = Box<dyn std::error::Error + Send + Sync>;

/// What a tailer hands its exchanges to.
pub trait ExchangeListener {
    /// A whole exchange. Called again with the same exchange after a refusal.
    fn complete(&mut self, exchange: &Exchange) -> Result<(), Refusal>;

    /// Any exchange that is not a whole record; the two below say which kind.
    fn incomplete(&mut self, _exchange: &Exchange, _reason: Incomplete) -> Result<(), Refusal> {
        Ok(())
    }

    /// The end event came, but parts are missing.
    fn incomplete_end(&mut self, exchange: &Exchange, reason: Incomplete) -> Result<(), Refusal> {
        self.incomplete(exchange, reason)
    }

    /// Given up on without an end event. A refusal here is final: it is not offered again.
    fn abandoned(&mut self, exchange: &Exchange, reason: Incomplete) -> Result<(), Refusal> {
        self.incomplete(exchange, reason)
    }

    /// An end event of an exchange nothing else was read of.
    fn orphaned_end(&mut self, _request_id: &str) -> Result<(), Refusal> {
        Ok(())
    }

    /// A piece of a body of an exchange nothing else was read of.
    fn orphaned_body(&mut self, _request_id: &str, _kind: BodyKind) -> Result<(), Refusal> {
        Ok(())
    }

    /// Everything taken so far is on disk once this returns: the checkpoints are written next, and
    /// what they cover is not offered again. After an error they are not.
    fn sync(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    /// The body read is not the one the gateway recorded; told before `complete`.
    fn checksum_mismatch(
        &mut self,
        _exchange: &Exchange,
        _kind: BodyKind,
        _journaled: Checksum,
        _observed: Checksum,
    ) -> Result<(), Refusal> {
        Ok(())
    }
}
