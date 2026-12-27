//! Journal events decoded from their FlatBuffers (`journal.fbs`), checked before any field is
//! read.

use std::net::IpAddr;
use std::sync::Arc;

use r7_journal::Entry;
use r7_journal::events::{Checksum, IpSource, Level};
use r7_journal_fbs as fbs;
use r7_journal_fbs::flatbuffers::{ForwardsUOffset, Vector};

use crate::exchange::{BodyKind, End, Headers};

/// What an entry of the journal says happened to one exchange.
pub struct Event<'a> {
    pub request_id: String,
    pub kind: Kind<'a>,
}

pub enum Kind<'a> {
    ClientRequest {
        level: Level,
        start_line: Vec<u8>,
        headers: Headers,
        remote_address: Option<IpAddr>,
        source: IpSource,
    },
    UpstreamRequest {
        level: Level,
        start_line: Vec<u8>,
        headers: HeaderSet<'a>,
    },
    UpstreamResponse {
        level: Level,
        start_line: Vec<u8>,
        headers: Headers,
        relayed: bool,
    },
    ClientResponse {
        level: Level,
        start_line: Vec<u8>,
        headers: HeaderSet<'a>,
    },
    Body(BodyKind, &'a [u8]),
    End(Box<End>),
}

/// Headers in full, or as their difference from another head's.
pub enum HeaderSet<'a> {
    Whole(Headers),
    Delta(fbs::HeaderDelta<'a>),
}

/// ISO-8859-1, which every byte string is something in.
pub fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

/// The event of `entry`, or why this build cannot decode it: the framing held, so the bytes are
/// what the writer wrote. `None` for a body event whose bytes were not journaled.
pub fn decode(entry: &Entry) -> Result<Option<Event<'_>>, String> {
    let event = fbs::root_as_journal_event(&entry.fb).map_err(|e| e.to_string())?;
    let missing = |what: &str| format!("event without {what}");
    macro_rules! head {
        ($accessor:ident) => {{
            let ev = event.$accessor().ok_or_else(|| missing("a payload"))?;
            let id = latin1(ev.req_id().ok_or_else(|| missing("a request id"))?.bytes());
            let level = Level::read(ev.journal_level())
                .ok_or_else(|| format!("journal level out of range: {}", ev.journal_level().0))?;
            let start_line = ev.start_line().ok_or_else(|| missing("a start line"))?.bytes().to_vec();
            (ev, id, level, start_line)
        }};
    }
    macro_rules! body {
        ($accessor:ident, $kind:expr) => {{
            let ev = event.$accessor().ok_or_else(|| missing("a payload"))?;
            let id = latin1(ev.req_id().ok_or_else(|| missing("a request id"))?.bytes());
            let length = ev.length() as usize;
            if length == 0 || entry.raw.is_empty() {
                return Ok(None);
            }
            let bytes = entry
                .raw
                .get(..length)
                .ok_or_else(|| format!("body length exceeds the entry's payload: {length}"))?;
            (id, Kind::Body($kind, bytes))
        }};
    }
    let (request_id, kind) = match event.event_type() {
        fbs::EventPayload::ClientRequest => {
            let (ev, id, level, start_line) = head!(event_as_client_request);
            let source = ev.client_ip_source();
            let kind = Kind::ClientRequest {
                level,
                start_line,
                headers: headers(ev.headers()),
                remote_address: address(ev.client_ip())?,
                source: IpSource::read(source).ok_or_else(|| format!("client address source {}", source.0))?,
            };
            (id, kind)
        }
        fbs::EventPayload::UpstreamRequest => {
            let (ev, id, level, start_line) = head!(event_as_upstream_request);
            let headers = match ev.header_delta() {
                Some(delta) => HeaderSet::Delta(delta),
                None => HeaderSet::Whole(headers(ev.headers())),
            };
            (
                id,
                Kind::UpstreamRequest {
                    level,
                    start_line,
                    headers,
                },
            )
        }
        fbs::EventPayload::UpstreamResponse => {
            let (ev, id, level, start_line) = head!(event_as_upstream_response);
            let kind = Kind::UpstreamResponse {
                level,
                start_line,
                headers: headers(ev.headers()),
                relayed: ev.relayed(),
            };
            (id, kind)
        }
        fbs::EventPayload::ClientResponse => {
            let (ev, id, level, start_line) = head!(event_as_client_response);
            let headers = match ev.header_delta() {
                Some(delta) => HeaderSet::Delta(delta),
                None => HeaderSet::Whole(headers(ev.headers())),
            };
            (
                id,
                Kind::ClientResponse {
                    level,
                    start_line,
                    headers,
                },
            )
        }
        fbs::EventPayload::RequestBody => body!(event_as_request_body, BodyKind::Request),
        fbs::EventPayload::ResponseBody => body!(event_as_response_body, BodyKind::Response),
        fbs::EventPayload::EndExchange => {
            let ev = event.event_as_end_exchange().ok_or_else(|| missing("a payload"))?;
            let id = latin1(ev.req_id().ok_or_else(|| missing("a request id"))?.bytes());
            let checksum = |stored: i64| {
                Checksum::read(stored).ok_or_else(|| format!("body checksum field out of range: {stored}"))
            };
            let end = End {
                client_start: ev.client_start(),
                client_end: ev.client_end(),
                proxy_start: ev.proxy_start(),
                proxy_first_byte_received: ev.proxy_first_byte_received(),
                proxy_end: ev.proxy_end(),
                status: ev.status(),
                request_header_bytes: ev.request_header_bytes(),
                request_body_bytes: ev.request_body_bytes(),
                response_header_bytes: ev.response_header_bytes(),
                response_body_bytes: ev.response_body_bytes(),
                request_checksum: checksum(ev.request_crc32c())?,
                response_checksum: checksum(ev.response_crc32c())?,
                request_body_truncated: ev.request_body_truncated(),
                response_body_truncated: ev.response_body_truncated(),
                attributes: headers(ev.attributes()),
            };
            (id, Kind::End(Box::new(end)))
        }
        other => return Err(format!("unknown event type: {}", other.0)),
    };
    Ok(Some(Event { request_id, kind }))
}

fn headers(stored: Option<Vector<'_, ForwardsUOffset<fbs::Header<'_>>>>) -> Headers {
    let text = |field: Option<Vector<'_, u8>>| field.map(|f| f.bytes().to_vec()).unwrap_or_default();
    stored
        .iter()
        .flatten()
        .map(|header| (text(header.name()), text(header.value())))
        .collect()
}

fn address(stored: Option<Vector<'_, u8>>) -> Result<Option<IpAddr>, String> {
    let bytes = stored.map(|s| s.bytes()).unwrap_or_default();
    match bytes.len() {
        0 => Ok(None),
        4 => Ok(<[u8; 4]>::try_from(bytes).ok().map(IpAddr::from)),
        // An IPv4-mapped address is the IPv4 one, as in Java
        16 => Ok(<[u8; 16]>::try_from(bytes)
            .ok()
            .map(|octets| IpAddr::from(octets).to_canonical())),
        length => Err(format!("invalid IP address byte length: {length}")),
    }
}

/// The header set `delta` describes, given the one it is expressed against. The same set when
/// nothing was changed.
pub fn rebuild(base: Option<&Arc<Headers>>, delta: &fbs::HeaderDelta<'_>) -> Result<Arc<Headers>, String> {
    let base =
        base.ok_or("the entry this delta is expressed against was not read, so the headers it describes are unknown")?;
    let mut rebuilt = Headers::default();
    for (index, op) in delta.ops().iter().flatten().enumerate() {
        if op.kind() == fbs::DeltaOpKind::COPY {
            let start = op.base_index() as usize;
            let end = start + op.count() as usize;
            if end > base.len() {
                return Err(format!(
                    "op {index} copies base entries {start}..{} but the base holds {}",
                    end as i64 - 1,
                    base.len()
                ));
            }
            (start..end).for_each(|i| {
                let (name, value) = base.at(i);
                rebuilt.push(name, value);
            });
        } else {
            let text = |field: Option<Vector<'_, u8>>| field.map(|f| f.bytes().to_vec()).unwrap_or_default();
            rebuilt.push(&text(op.name()), &text(op.value()));
        }
    }
    Ok(if rebuilt == **base {
        base.clone()
    } else {
        Arc::new(rebuilt)
    })
}
