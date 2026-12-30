//! One JSON line per exchange (`docs/journaling_reference.md`, "The JSON line").

use std::cmp::Ordering;
use std::io::{self, Write};

use r7_journal::events::{Checksum, Level};

use crate::exchange::{Body, Exchange, Head, Headers, Incomplete};

pub const ROUTE_ID: &str = "gateway.route.id";
pub const UPSTREAM_TARGET: &str = "gateway.target";
const IDENTITY_FIELDS: [(&str, &str); 4] = [
    ("scheme", "gateway.identity.scheme"),
    ("issuer", "gateway.identity.issuer"),
    ("subject", "gateway.identity.subject"),
    ("username", "gateway.identity.username"),
];
const IDENTITY_SUBJECT: &str = IDENTITY_FIELDS[2].1;

/// Bytes of a file: where a body or an exchange's WARC records are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub file: String,
    pub offset: u64,
    pub length: u64,
}

/// What a line says about the bodies.
#[derive(Clone, Copy, Debug, Default)]
pub enum Bodies<'a> {
    /// That there were some, by their sizes and checksums.
    #[default]
    None,
    /// In the line itself, those that are true.
    Inline { request: bool, response: bool },
    /// Where they are stored, request then response.
    Stored(Option<&'a Location>, Option<&'a Location>),
}

/// Appends the line of `exchange`, with its line feed.
pub fn write_line(
    out: &mut Vec<u8>,
    exchange: &Exchange,
    incomplete: Option<Incomplete>,
    bodies: Bodies<'_>,
    warc: Option<&Location>,
) {
    let end = exchange.end.as_ref();
    let attributes = end.map(|end| &end.attributes);
    let mut line = Object::open(out);
    line.text("request_id", &exchange.request_id);
    if let Some(reason) = incomplete {
        line.text("incomplete", reason.name());
    }
    line.bytes("route_id", attributes.and_then(|a| a.first(ROUTE_ID)));
    if let Some(end) = end {
        line.time("start", end.client_start);
        line.time("end", end.client_end);
        line.duration("duration", end.client_end.wrapping_sub(end.client_start));
    }
    if let Some(address) = exchange.remote_address {
        line.text("remote_address", &address.to_string());
    }
    if let Some(source) = exchange.remote_address_source {
        line.text("remote_address_source", source.name());
    }
    if let Some(attributes) = attributes.filter(|a| a.first(IDENTITY_SUBJECT).is_some()) {
        let mut identity = line.object("identity");
        for (field, attribute) in IDENTITY_FIELDS {
            identity.bytes(field, attributes.first(attribute));
        }
        identity.close();
    }

    let (stored_request, stored_response) = match bodies {
        Bodies::Stored(request, response) => (request, response),
        _ => (None, None),
    };
    let (request_inline, response_inline) = match bodies {
        Bodies::Inline { request, response } => (request, response),
        _ => (false, false),
    };
    let body = |object: &mut Object<'_>, body: &Body, inline: bool, stored: Option<&Location>, truncated: bool| {
        if truncated {
            object.name("body_truncated");
            object.out.extend_from_slice(b"true");
        }
        if inline && !body.fragments.is_empty() {
            object.body("body", body);
        }
        if let Some(stored) = stored {
            object.location("body_ref", stored);
        }
    };

    let mut request = line.object("client_request");
    request.level(&exchange.client_request);
    request.request_line(&exchange.client_request);
    request.headers("headers", exchange.client_request.headers.as_deref());
    if let Some(end) = end {
        request.number("header_bytes", end.request_header_bytes);
        request.number("body_bytes", end.request_body_bytes);
    }
    let truncated = end.is_some_and(|e| e.request_body_truncated);
    body(
        &mut request,
        &exchange.request_body,
        request_inline,
        stored_request,
        truncated,
    );
    request.checksums(end.map(|e| e.request_checksum), exchange.request_body.observed);
    request.close();

    if exchange.was_proxied() {
        let mut request = line.object("upstream_request");
        request.level(&exchange.upstream_request);
        request.missing("head_missing", exchange.lost_upstream_request());
        request.request_line(&exchange.upstream_request);
        if let Some(attributes) = attributes {
            request.strings("targets", attributes.all(UPSTREAM_TARGET));
        }
        request.headers("headers", exchange.upstream_request.headers.as_deref());
        request.close();

        let mut response = line.object("upstream_response");
        response.level(&exchange.upstream_response);
        response.missing("head_missing", exchange.lost_upstream_response());
        response.response_line(&exchange.upstream_response, None);
        response.headers("headers", exchange.upstream_response.headers.as_deref());
        if let Some(end) = end {
            for (name, time) in [
                ("start", end.proxy_start),
                ("first_byte", end.proxy_first_byte_received),
                ("end", end.proxy_end),
            ] {
                if time >= 0 {
                    response.time(name, time);
                }
            }
            if end.proxy_start >= 0 && end.proxy_end >= 0 {
                response.duration("duration", end.proxy_end - end.proxy_start);
            }
        }
        response.close();
    }

    let mut response = line.object("client_response");
    response.level(&exchange.client_response);
    response.missing("head_missing", exchange.lost_client_response());
    // The status comes from the end event, which every journal level records
    response.response_line(&exchange.client_response, end.map(|e| e.status));
    response.headers("headers", exchange.client_response.headers.as_deref());
    if let Some(end) = end {
        response.number("header_bytes", end.response_header_bytes);
        response.number("body_bytes", end.response_body_bytes);
    }
    let truncated = end.is_some_and(|e| e.response_body_truncated);
    body(
        &mut response,
        &exchange.response_body,
        response_inline,
        stored_response,
        truncated,
    );
    response.checksums(end.map(|e| e.response_checksum), exchange.response_body.observed);
    response.close();

    if let Some(attributes) = attributes {
        let told = |name: &[u8]| {
            name == ROUTE_ID.as_bytes()
                || name == UPSTREAM_TARGET.as_bytes()
                || IDENTITY_FIELDS.iter().any(|(_, a)| name == a.as_bytes())
        };
        if attributes.iter().any(|(name, _)| told(name)) {
            let others: Headers = attributes.iter().filter(|(name, _)| !told(name)).collect();
            line.attributes(&others);
        } else {
            line.attributes(attributes);
        }
    }
    if let Some(warc) = warc {
        line.location("warc", warc);
    }
    line.close();
    out.push(b'\n');
}

/// A JSON object being written: its members in the order they are added.
struct Object<'a> {
    out: &'a mut Vec<u8>,
    empty: bool,
}

impl Object<'_> {
    fn open(out: &mut Vec<u8>) -> Object<'_> {
        out.push(b'{');
        Object { out, empty: true }
    }

    fn close(self) {
        self.out.push(b'}');
    }

    fn name(&mut self, name: &str) {
        if !std::mem::replace(&mut self.empty, false) {
            self.out.push(b',');
        }
        self.out.push(b'"');
        self.out.extend_from_slice(name.as_bytes());
        self.out.extend_from_slice(b"\":");
    }

    fn object(&mut self, name: &str) -> Object<'_> {
        self.name(name);
        Object::open(self.out)
    }

    fn text(&mut self, name: &str, value: &str) {
        self.name(name);
        quote(self.out, value.as_bytes());
    }

    fn bytes(&mut self, name: &str, value: Option<&[u8]>) {
        if let Some(value) = value {
            self.name(name);
            quote_bytes(self.out, value);
        }
    }

    fn number(&mut self, name: &str, value: i64) {
        self.name(name);
        let _ = write!(self.out, "{value}");
    }

    /// Microseconds, in UTC; the rest of the nanoseconds is dropped.
    fn time(&mut self, name: &str, epoch_nanos: i64) {
        self.name(name);
        let time = utc(epoch_nanos);
        let _ = write!(
            self.out,
            "\"{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z\"",
            time.year(),
            time.month(),
            time.day(),
            time.hour(),
            time.minute(),
            time.second(),
            time.subsec_nanosecond() / 1000
        );
    }

    /// Seconds with six decimals, rounded half away from zero.
    fn duration(&mut self, name: &str, nanos: i64) {
        self.name(name);
        let micros = (nanos.unsigned_abs() + 500) / 1000;
        let sign = if nanos < 0 && micros > 0 { "-" } else { "" };
        let _ = write!(self.out, "{sign}{}.{:06}", micros / 1_000_000, micros % 1_000_000);
    }

    fn level(&mut self, head: &Head) {
        self.text("level", head.level.unwrap_or(Level::None).name());
    }

    /// `GET /path?query HTTP/1.1`, or all of a malformed one as the path.
    fn request_line(&mut self, head: &Head) {
        let Some(line) = &head.start_line else { return };
        let space = |b: &u8| *b == b' ';
        let (first, last) = match (line.iter().position(space), line.iter().rposition(space)) {
            (Some(first), Some(last)) if first < last => (first, last),
            _ => return self.bytes("path", Some(line)),
        };
        self.bytes("method", Some(&line[..first]));
        let target = &line[first + 1..last];
        let query = target.iter().position(|b| *b == b'?');
        self.bytes("path", Some(&target[..query.unwrap_or(target.len())]));
        self.bytes("query", query.map(|at| &target[at + 1..]));
        self.bytes("protocol", Some(&line[last + 1..]));
    }

    /// `HTTP/1.1 503 Service Unavailable`; `status` is said instead of the line's.
    fn response_line(&mut self, head: &Head, status: Option<u16>) {
        let mut parts = head.start_line.as_deref().unwrap_or_default().splitn(3, |b| *b == b' ');
        let (mut protocol, mut code) = (parts.next(), parts.next());
        if code.is_none() {
            (protocol, code) = (None, protocol);
        }
        self.bytes("protocol", protocol);
        let code = code.and_then(|c| std::str::from_utf8(c).ok()?.parse::<i32>().ok());
        if let Some(status) = status.map(i32::from).or(code) {
            self.number("status", i64::from(status));
        }
        self.bytes("reason", parts.next().filter(|reason| !reason.is_empty()));
    }

    /// A header is one header however its name is spelled: an upstream's `vary` and a filter's `Vary`.
    fn headers(&mut self, name: &str, headers: Option<&Headers>) {
        self.grouped(name, headers, |a, b| {
            (a.iter().map(u8::to_ascii_lowercase)).cmp(b.iter().map(u8::to_ascii_lowercase))
        });
    }

    fn attributes(&mut self, attributes: &Headers) {
        self.grouped("attributes", Some(attributes), Ord::cmp);
    }

    /// Each name once, where it first came, with all of its values. Left out when there are none.
    fn grouped(&mut self, name: &str, headers: Option<&Headers>, compare: impl Fn(&[u8], &[u8]) -> Ordering) {
        let Some(headers) = headers.filter(|h| !h.is_empty()) else {
            return;
        };
        // Sorted rather than searched for each name: there may be thousands. The sort keeps the
        // values of a name in order.
        let name_at = |&index: &usize| headers.at(index).0;
        let mut sorted: Vec<usize> = (0..headers.len()).collect();
        sorted.sort_by(|a, b| compare(name_at(a), name_at(b)));
        let mut fields: Vec<&[usize]> = sorted
            .chunk_by(|a, b| compare(name_at(a), name_at(b)).is_eq())
            .collect();
        fields.sort_unstable_by_key(|field| field[0]);

        self.name(name);
        self.out.push(b'{');
        for (n, field) in fields.into_iter().enumerate() {
            if n > 0 {
                self.out.push(b',');
            }
            quote_bytes(self.out, name_at(&field[0]));
            self.out.push(b':');
            self.array(field.iter().map(|&index| headers.at(index).1));
        }
        self.out.push(b'}');
    }

    fn strings<'v>(&mut self, name: &str, values: impl Iterator<Item = &'v [u8]>) {
        let mut values = values.peekable();
        if values.peek().is_some() {
            self.name(name);
            self.array(values);
        }
    }

    fn array<'v>(&mut self, values: impl Iterator<Item = &'v [u8]>) {
        self.out.push(b'[');
        for (index, value) in values.enumerate() {
            if index > 0 {
                self.out.push(b',');
            }
            quote_bytes(self.out, value);
        }
        self.out.push(b']');
    }

    /// Base64, of the pieces as one.
    fn body(&mut self, name: &str, body: &Body) {
        self.name(name);
        self.out.push(b'"');
        let mut encoder = base64::write::EncoderWriter::new(&mut *self.out, &base64::engine::general_purpose::STANDARD);
        for fragment in &body.fragments {
            // Into memory, which takes everything
            let _ = encoder.write_all(fragment);
        }
        drop(encoder);
        self.out.push(b'"');
    }

    fn location(&mut self, name: &str, location: &Location) {
        let mut object = self.object(name);
        object.text("file", &location.file);
        object.number("offset", location.offset as i64);
        object.number("length", location.length as i64);
        object.close();
    }

    /// Said only of what was journaled and is lost.
    fn missing(&mut self, name: &str, missing: bool) {
        if missing {
            self.name(name);
            self.out.extend_from_slice(b"true");
        }
    }

    /// What the gateway recorded, and what the body read here comes to when it is something else.
    fn checksums(&mut self, journaled: Option<Checksum>, observed: Checksum) {
        let Some(Checksum::Recorded(journaled)) = journaled else {
            return;
        };
        self.text("checksum", &format!("crc32c:{journaled:08x}"));
        if let Checksum::Recorded(observed) = observed
            && observed != journaled
        {
            self.text("observed_checksum", &format!("crc32c:{observed:08x}"));
        }
        self.missing("body_missing", observed == Checksum::NotRecorded);
    }
}

/// `epoch_nanos` as a date and time in UTC. Every i64 of nanoseconds lies between 1677 and 2262.
pub fn utc(epoch_nanos: i64) -> jiff::civil::DateTime {
    let timestamp = jiff::Timestamp::from_nanosecond(i128::from(epoch_nanos)).unwrap_or_default();
    jiff::tz::TimeZone::UTC.to_datetime(timestamp)
}

/// What a byte is escaped as in a JSON string: 0 for itself, `u` for `\u00XX`.
const ESCAPES: [u8; 256] = {
    let mut escapes = [0; 256];
    let mut control = 0;
    while control < 0x20 {
        escapes[control] = b'u';
        control += 1;
    }
    escapes[0x08] = b'b';
    escapes[0x09] = b't';
    escapes[0x0A] = b'n';
    escapes[0x0C] = b'f';
    escapes[0x0D] = b'r';
    escapes[b'"' as usize] = b'"';
    escapes[b'\\' as usize] = b'\\';
    escapes
};

/// A JSON string of UTF-8 `text`.
pub(crate) fn quote(out: &mut Vec<u8>, text: &[u8]) {
    out.push(b'"');
    let mut plain = 0;
    for (index, &byte) in text.iter().enumerate() {
        let escape = ESCAPES[byte as usize];
        if escape == 0 {
            continue;
        }
        out.extend_from_slice(&text[plain..index]);
        plain = index + 1;
        out.extend_from_slice(&[b'\\', escape]);
        if escape == b'u' {
            let _ = write!(out, "{byte:04X}");
        }
    }
    out.extend_from_slice(&text[plain..]);
    out.push(b'"');
}

/// A JSON string of `text` as [`r7_config::text::read`] reads it.
fn quote_bytes(out: &mut Vec<u8>, text: &[u8]) {
    quote(out, r7_config::text::read(text).as_bytes());
}

/// Where JSON lines go.
pub trait LineOutput {
    fn write_line(&mut self, line: &[u8]) -> io::Result<()>;

    /// Whether a line that failed is certain not to have got out. Standard output can deliver a
    /// line and fail after it.
    fn is_atomic(&self) -> bool {
        false
    }

    /// For an output of files: finishes one that is full or old.
    fn roll_if_due(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// For an output of files: what was written is on disk once this returns.
    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn close(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<W: Write> LineOutput for W {
    fn write_line(&mut self, line: &[u8]) -> io::Result<()> {
        self.write_all(line)?;
        self.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quoted(text: &[u8]) -> String {
        let mut out = Vec::new();
        quote_bytes(&mut out, text);
        String::from_utf8(out).expect("UTF-8")
    }

    #[test]
    fn strings_are_escaped() {
        assert_eq!(quoted(b"a\"b\\c/\x08\x09\x0a\x0c\x0d"), r#""a\"b\\c/\b\t\n\f\r""#);
        assert_eq!(quoted(b"\x00\x1f\x7f"), "\"\\u0000\\u001F\u{7f}\"");
        assert_eq!(quoted("caf\u{e9} \u{20ac}".as_bytes()), "\"caf\u{e9} \u{20ac}\"");
        assert_eq!(quoted(b"caf\xe9\x80"), "\"caf\u{e9}\u{80}\"");
    }

    #[test]
    fn durations_round_half_away_from_zero() {
        for (nanos, text) in [
            (0, "0.000000"),
            (499, "0.000000"),
            (500, "0.000001"),
            (-499, "0.000000"),
            (-500, "-0.000001"),
            (1_234_567_890, "1.234568"),
            (-61_000_000_000, "-61.000000"),
        ] {
            let mut out = Vec::new();
            Object {
                out: &mut out,
                empty: true,
            }
            .duration("d", nanos);
            assert_eq!(String::from_utf8_lossy(&out), format!("\"d\":{text}"));
        }
    }

    #[test]
    fn a_header_has_one_key_however_it_is_spelled_and_an_attribute_has_not() {
        let mut fields = Headers::default();
        for (name, value) in [("vary", "Accept"), ("etag", "x"), ("Vary", "Origin")] {
            fields.push(name.as_bytes(), value.as_bytes());
        }
        let mut out = Vec::new();
        let mut object = Object::open(&mut out);
        object.headers("headers", Some(&fields));
        object.attributes(&fields);
        object.close();
        assert_eq!(
            String::from_utf8(out).expect("UTF-8"),
            r#"{"headers":{"vary":["Accept","Origin"],"etag":["x"]},"attributes":{"vary":["Accept"],"etag":["x"],"Vary":["Origin"]}}"#
        );
    }

    #[test]
    fn a_response_line_is_split_as_far_as_it_goes() {
        let split = |line: Option<&str>, status| {
            let mut out = Vec::new();
            let head = Head {
                start_line: line.map(|l| l.as_bytes().to_vec()),
                ..Head::default()
            };
            let mut object = Object::open(&mut out);
            object.response_line(&head, status);
            object.close();
            String::from_utf8(out).expect("UTF-8")
        };
        assert_eq!(
            split(Some("HTTP/1.1 503 Service Unavailable"), Some(503)),
            r#"{"protocol":"HTTP/1.1","status":503,"reason":"Service Unavailable"}"#
        );
        assert_eq!(
            split(Some("HTTP/1.1 599 "), None),
            r#"{"protocol":"HTTP/1.1","status":599}"#
        );
        assert_eq!(split(Some("200"), None), r#"{"status":200}"#);
        assert_eq!(
            split(Some("HTTP/1.1 x y"), None),
            r#"{"protocol":"HTTP/1.1","reason":"y"}"#
        );
        assert_eq!(split(None, Some(204)), r#"{"status":204}"#);
        assert_eq!(split(None, None), "{}");
    }
}
