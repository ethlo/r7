//! Journal events as the Java gateway writes them: one FlatBuffers `JournalEvent` per entry,
//! from `journal.fbs`, with a body's bytes carried as the entry's raw payload.
//!
//! The bytes need not equal Java's; what a reader decodes from them must. Header sets are
//! written in order with every repeat, names and values as the bytes that arrived (ISO-8859-1
//! on the Java side, which reads them back the same way).

use r7_journal_fbs as fbs;
use r7_journal_fbs::flatbuffers::{self, FlatBufferBuilder, ForwardsUOffset, Vector, WIPOffset};

/// How much of an exchange's direction is journaled, in the order of `JournalLevel`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    None,
    Metadata,
    Headers,
    Full,
}

impl Level {
    fn fbs(self) -> fbs::FbsJournalLevel {
        match self {
            Level::None => fbs::FbsJournalLevel::NONE,
            Level::Metadata => fbs::FbsJournalLevel::METADATA,
            Level::Headers => fbs::FbsJournalLevel::HEADERS,
            Level::Full => fbs::FbsJournalLevel::FULL,
        }
    }

    pub fn read(stored: fbs::FbsJournalLevel) -> Option<Level> {
        Some(match stored {
            fbs::FbsJournalLevel::NONE => Level::None,
            fbs::FbsJournalLevel::METADATA => Level::Metadata,
            fbs::FbsJournalLevel::HEADERS => Level::Headers,
            fbs::FbsJournalLevel::FULL => Level::Full,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Level::None => "NONE",
            Level::Metadata => "METADATA",
            Level::Headers => "HEADERS",
            Level::Full => "FULL",
        }
    }
}

/// Where the client address came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpSource {
    Unknown,
    Socket,
    XForwardedFor,
    XRealIp,
}

impl IpSource {
    fn fbs(self) -> fbs::IpSource {
        match self {
            IpSource::Unknown => fbs::IpSource::UNKNOWN,
            IpSource::Socket => fbs::IpSource::SOCKET,
            IpSource::XForwardedFor => fbs::IpSource::X_FORWARDED_FOR,
            IpSource::XRealIp => fbs::IpSource::X_REAL_IP,
        }
    }

    pub fn read(stored: fbs::IpSource) -> Option<IpSource> {
        Some(match stored {
            fbs::IpSource::UNKNOWN => IpSource::Unknown,
            fbs::IpSource::SOCKET => IpSource::Socket,
            fbs::IpSource::X_FORWARDED_FOR => IpSource::XForwardedFor,
            fbs::IpSource::X_REAL_IP => IpSource::XRealIp,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            IpSource::Unknown => "UNKNOWN",
            IpSource::Socket => "SOCKET",
            IpSource::XForwardedFor => "X_FORWARDED_FOR",
            IpSource::XRealIp => "X_REAL_IP",
        }
    }
}

/// The CRC32C of a journaled body, or none when the writer passed no body bytes. Stored as the
/// unsigned value widened to i64, with -1 for none: every 32-bit value is some input's CRC32C.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Checksum {
    #[default]
    NotRecorded,
    Recorded(u32),
}

impl Checksum {
    fn stored(self) -> i64 {
        match self {
            Checksum::NotRecorded => -1,
            Checksum::Recorded(crc) => i64::from(crc),
        }
    }

    /// `None` for a value no writer stores.
    pub fn read(stored: i64) -> Option<Checksum> {
        match stored {
            -1 => Some(Checksum::NotRecorded),
            crc => u32::try_from(crc).ok().map(Checksum::Recorded),
        }
    }
}

/// As Java prints one: the unsigned value.
impl std::fmt::Display for Checksum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Checksum::NotRecorded => f.write_str("not recorded"),
            Checksum::Recorded(crc) => write!(f, "{crc}"),
        }
    }
}

/// A header set, read by position: what a delta addresses its base by.
pub trait Fields {
    fn count(&self) -> usize;
    fn name(&self, index: usize) -> &[u8];
    fn value(&self, index: usize) -> &[u8];
}

impl<N: AsRef<[u8]>, V: AsRef<[u8]>> Fields for [(N, V)] {
    fn count(&self) -> usize {
        self.len()
    }
    fn name(&self, index: usize) -> &[u8] {
        self[index].0.as_ref()
    }
    fn value(&self, index: usize) -> &[u8] {
        self[index].1.as_ref()
    }
}

impl<N: AsRef<[u8]>, V: AsRef<[u8]>> Fields for Vec<(N, V)> {
    fn count(&self) -> usize {
        self.len()
    }
    fn name(&self, index: usize) -> &[u8] {
        self[index].0.as_ref()
    }
    fn value(&self, index: usize) -> &[u8] {
        self[index].1.as_ref()
    }
}

/// Which journaled header set a delta is expressed against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeltaBase {
    ClientRequest,
    UpstreamResponse,
}

/// One step of rebuilding a header set from its base.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// `count` consecutive base entries from `base_index`.
    Copy { base_index: u32, count: u32 },
    /// The target's entry at this index, which the base does not carry here.
    Emit(usize),
}

/// The target as its difference from the base: sequential match with one step of lookahead,
/// as the Java gateway's `HeaderDeltaCodec.diff`. A copy is only made of an equal entry, so
/// applying the ops rebuilds the target whatever the match finds; a poor match costs bytes.
pub fn diff<B: Fields + ?Sized, T: Fields + ?Sized>(base: &B, target: &T, ops: &mut Vec<Op>) {
    ops.clear();
    let base_count = base.count();
    let matches =
        |at: usize, name: &[u8], value: &[u8]| at < base_count && base.name(at) == name && base.value(at) == value;
    let mut cursor = 0;
    for index in 0..target.count() {
        let (name, value) = (target.name(index), target.value(index));
        let copied = if matches(cursor, name, value) {
            Some(cursor)
        } else if matches(cursor + 1, name, value) {
            // The base entry here is gone, the next one survives: skip it
            Some(cursor + 1)
        } else {
            None
        };
        match copied {
            Some(at) => {
                cursor = at + 1;
                let at = at as u32;
                match ops.last_mut() {
                    Some(Op::Copy { base_index, count }) if *base_index + *count == at => *count += 1,
                    _ => ops.push(Op::Copy {
                        base_index: at,
                        count: 1,
                    }),
                }
            }
            None => {
                ops.push(Op::Emit(index));
                // Same name, another value: a replacement, which consumes the base entry
                if cursor < base_count && base.name(cursor) == name {
                    cursor += 1;
                }
            }
        }
    }
}

/// Text as Java's `String.getBytes(int, int, byte[], int)` copies it into the journal: the low
/// byte of each UTF-16 unit.
fn latin1_into(text: &str, out: &mut Vec<u8>) {
    out.clear();
    if text.is_ascii() {
        out.extend_from_slice(text.as_bytes());
    } else {
        out.extend(text.encode_utf16().map(|unit| unit as u8));
    }
}

/// The shard an exchange's entries go to: Java's `String.hashCode` of the request id, spread
/// as `h ^ (h >>> 16)` and masked, so a Rust and a Java gateway place an exchange alike.
pub fn shard_of(request_id: &str, shard_count: usize) -> usize {
    debug_assert!(shard_count.is_power_of_two());
    let h = request_id
        .encode_utf16()
        .fold(0i32, |h, unit| h.wrapping_mul(31).wrapping_add(i32::from(unit)));
    let spread = h ^ ((h as u32) >> 16) as i32;
    (spread as u32 as usize) & (shard_count - 1)
}

/// The end of an exchange: its times, sizes, status, attributes and body checksums.
#[derive(Clone, Debug, Default)]
pub struct End<'a> {
    pub client_start: i64,
    pub client_end: i64,
    pub status: u16,
    pub request_header_bytes: i64,
    pub request_body_bytes: i64,
    pub response_header_bytes: i64,
    pub response_body_bytes: i64,
    pub proxy_start: i64,
    pub proxy_first_byte_received: i64,
    pub proxy_end: i64,
    pub request_checksum: Checksum,
    pub response_checksum: Checksum,
    pub request_body_truncated: bool,
    pub response_body_truncated: bool,
    pub attributes: &'a [(&'a str, &'a str)],
}

type HeaderVector<'b> = WIPOffset<Vector<'b, ForwardsUOffset<fbs::Header<'b>>>>;

/// One thread's encoding workspace. Each method returns the finished event's bytes, valid until
/// the next call.
pub struct Encoder {
    fbb: FlatBufferBuilder<'static>,
    headers: Vec<WIPOffset<fbs::Header<'static>>>,
    ops: Vec<Op>,
    op_offsets: Vec<WIPOffset<fbs::DeltaOp<'static>>>,
}

impl Default for Encoder {
    fn default() -> Self {
        Encoder {
            fbb: FlatBufferBuilder::with_capacity(8192),
            headers: Vec::new(),
            ops: Vec::new(),
            op_offsets: Vec::new(),
        }
    }
}

impl Encoder {
    fn request_id(&mut self, id: &str) -> WIPOffset<Vector<'static, u8>> {
        if id.is_ascii() {
            return self.fbb.create_vector(id.as_bytes());
        }
        let mut bytes = Vec::with_capacity(id.len());
        latin1_into(id, &mut bytes);
        self.fbb.create_vector(&bytes)
    }

    pub fn client_request<H: Fields + ?Sized>(
        &mut self,
        level: Level,
        request_id: &str,
        start_line: &[u8],
        headers: &H,
        client_ip: &[u8],
        source: IpSource,
    ) -> &[u8] {
        self.fbb.reset();
        let req_id = Some(self.request_id(request_id));
        let start_line = Some(self.fbb.create_vector(start_line));
        let headers = self.header_vector(headers);
        let client_ip = Some(self.fbb.create_vector(client_ip));
        let event = fbs::ClientRequest::create(
            &mut self.fbb,
            &fbs::ClientRequestArgs {
                journal_level: level.fbs(),
                req_id,
                start_line,
                headers,
                client_ip,
                client_ip_source: source.fbs(),
            },
        );
        self.finish(fbs::EventPayload::ClientRequest, event.as_union_value())
    }

    /// `base` is the client request's header set as journaled, which this one is written as
    /// a difference from; None or empty writes the whole set.
    pub fn upstream_request<H: Fields + ?Sized, B: Fields + ?Sized>(
        &mut self,
        level: Level,
        request_id: &str,
        start_line: &[u8],
        headers: &H,
        base: Option<&B>,
    ) -> &[u8] {
        self.fbb.reset();
        let req_id = Some(self.request_id(request_id));
        let start_line = Some(self.fbb.create_vector(start_line));
        let header_delta = self.delta(DeltaBase::ClientRequest, base, headers);
        let headers = if header_delta.is_none() {
            self.header_vector(headers)
        } else {
            None
        };
        let event = fbs::UpstreamRequest::create(
            &mut self.fbb,
            &fbs::UpstreamRequestArgs {
                journal_level: level.fbs(),
                req_id,
                start_line,
                headers,
                header_delta,
            },
        );
        self.finish(fbs::EventPayload::UpstreamRequest, event.as_union_value())
    }

    /// `relayed` is false for a head r7 refused and answered the client for itself.
    pub fn upstream_response<H: Fields + ?Sized>(
        &mut self,
        level: Level,
        request_id: &str,
        status: u16,
        start_line: &[u8],
        headers: &H,
        relayed: bool,
    ) -> &[u8] {
        self.fbb.reset();
        let req_id = Some(self.request_id(request_id));
        let start_line = Some(self.fbb.create_vector(start_line));
        let headers = self.header_vector(headers);
        let event = fbs::UpstreamResponse::create(
            &mut self.fbb,
            &fbs::UpstreamResponseArgs {
                journal_level: level.fbs(),
                req_id,
                start_line,
                headers,
                status,
                relayed,
            },
        );
        self.finish(fbs::EventPayload::UpstreamResponse, event.as_union_value())
    }

    /// `base` is the upstream response's header set as journaled.
    pub fn client_response<H: Fields + ?Sized, B: Fields + ?Sized>(
        &mut self,
        level: Level,
        request_id: &str,
        status: u16,
        start_line: &[u8],
        headers: &H,
        base: Option<&B>,
    ) -> &[u8] {
        self.fbb.reset();
        let req_id = Some(self.request_id(request_id));
        let start_line = Some(self.fbb.create_vector(start_line));
        let header_delta = self.delta(DeltaBase::UpstreamResponse, base, headers);
        let headers = if header_delta.is_none() {
            self.header_vector(headers)
        } else {
            None
        };
        let event = fbs::ClientResponse::create(
            &mut self.fbb,
            &fbs::ClientResponseArgs {
                journal_level: level.fbs(),
                req_id,
                start_line,
                headers,
                header_delta,
                status,
            },
        );
        self.finish(fbs::EventPayload::ClientResponse, event.as_union_value())
    }

    /// The event for one piece of a body; the piece itself is the entry's raw payload.
    pub fn request_body(&mut self, request_id: &str, length: u32) -> &[u8] {
        self.fbb.reset();
        let req_id = Some(self.request_id(request_id));
        let event = fbs::RequestBody::create(&mut self.fbb, &fbs::RequestBodyArgs { req_id, length });
        self.finish(fbs::EventPayload::RequestBody, event.as_union_value())
    }

    pub fn response_body(&mut self, request_id: &str, length: u32) -> &[u8] {
        self.fbb.reset();
        let req_id = Some(self.request_id(request_id));
        let event = fbs::ResponseBody::create(&mut self.fbb, &fbs::ResponseBodyArgs { req_id, length });
        self.finish(fbs::EventPayload::ResponseBody, event.as_union_value())
    }

    pub fn end_exchange(&mut self, request_id: &str, end: &End) -> &[u8] {
        self.fbb.reset();
        let req_id = Some(self.request_id(request_id));
        let attributes = self.attribute_vector(end.attributes);
        let event = fbs::EndExchange::create(
            &mut self.fbb,
            &fbs::EndExchangeArgs {
                req_id,
                client_start: end.client_start,
                client_end: end.client_end,
                status: end.status,
                request_crc32c: end.request_checksum.stored(),
                response_crc32c: end.response_checksum.stored(),
                proxy_start: end.proxy_start,
                proxy_first_byte_received: end.proxy_first_byte_received,
                proxy_end: end.proxy_end,
                request_header_bytes: end.request_header_bytes,
                request_body_bytes: end.request_body_bytes,
                response_header_bytes: end.response_header_bytes,
                response_body_bytes: end.response_body_bytes,
                attributes,
                request_body_truncated: end.request_body_truncated,
                response_body_truncated: end.response_body_truncated,
            },
        );
        self.finish(fbs::EventPayload::EndExchange, event.as_union_value())
    }

    fn finish(&mut self, kind: fbs::EventPayload, event: WIPOffset<flatbuffers::UnionWIPOffset>) -> &[u8] {
        let root = fbs::JournalEvent::create(
            &mut self.fbb,
            &fbs::JournalEventArgs {
                event_type: kind,
                event: Some(event),
            },
        );
        self.fbb.finish(root, None);
        self.fbb.finished_data()
    }

    fn header(&mut self, name: &[u8], value: &[u8]) -> WIPOffset<fbs::Header<'static>> {
        let name = Some(self.fbb.create_vector(name));
        let value = Some(self.fbb.create_vector(value));
        fbs::Header::create(&mut self.fbb, &fbs::HeaderArgs { name, value })
    }

    /// Attributes are text, written as Java writes them: one byte per UTF-16 unit, its low
    /// byte (ISO-8859-1 for every character that has one), so the Java tailer reads back the
    /// same characters.
    fn attribute_vector(&mut self, attributes: &[(&str, &str)]) -> Option<HeaderVector<'static>> {
        if attributes.is_empty() {
            return None;
        }
        let mut offsets = std::mem::take(&mut self.headers);
        offsets.clear();
        let mut text = Vec::with_capacity(64);
        for (name, value) in attributes {
            latin1_into(name, &mut text);
            let name = Some(self.fbb.create_vector(&text));
            latin1_into(value, &mut text);
            let value = Some(self.fbb.create_vector(&text));
            offsets.push(fbs::Header::create(&mut self.fbb, &fbs::HeaderArgs { name, value }));
        }
        let vector = self.fbb.create_vector(&offsets);
        self.headers = offsets;
        Some(vector)
    }

    /// None for an empty set, as Java leaves the field out.
    fn header_vector<H: Fields + ?Sized>(&mut self, headers: &H) -> Option<HeaderVector<'static>> {
        let count = headers.count();
        if count == 0 {
            return None;
        }
        let mut offsets = std::mem::take(&mut self.headers);
        offsets.clear();
        for i in 0..count {
            offsets.push(self.header(headers.name(i), headers.value(i)));
        }
        let vector = self.fbb.create_vector(&offsets);
        self.headers = offsets;
        Some(vector)
    }

    /// None when there is no base, or an empty one, to express a difference against.
    fn delta<H: Fields + ?Sized, B: Fields + ?Sized>(
        &mut self,
        kind: DeltaBase,
        base: Option<&B>,
        target: &H,
    ) -> Option<WIPOffset<fbs::HeaderDelta<'static>>> {
        let base = base.filter(|b| b.count() > 0)?;
        let mut ops = std::mem::take(&mut self.ops);
        diff(base, target, &mut ops);
        let mut offsets = std::mem::take(&mut self.op_offsets);
        offsets.clear();
        for op in &ops {
            let offset = match *op {
                Op::Copy { base_index, count } => fbs::DeltaOp::create(
                    &mut self.fbb,
                    &fbs::DeltaOpArgs {
                        kind: fbs::DeltaOpKind::COPY,
                        base_index,
                        count,
                        name: None,
                        value: None,
                    },
                ),
                Op::Emit(index) => {
                    let name = Some(self.fbb.create_vector(target.name(index)));
                    let value = Some(self.fbb.create_vector(target.value(index)));
                    fbs::DeltaOp::create(
                        &mut self.fbb,
                        &fbs::DeltaOpArgs {
                            kind: fbs::DeltaOpKind::EMIT,
                            base_index: 0,
                            count: 0,
                            name,
                            value,
                        },
                    )
                }
            };
            offsets.push(offset);
        }
        let ops_vector = Some(self.fbb.create_vector(&offsets));
        self.ops = ops;
        self.op_offsets = offsets;
        let base = match kind {
            DeltaBase::ClientRequest => fbs::DeltaBase::CLIENT_REQUEST,
            DeltaBase::UpstreamResponse => fbs::DeltaBase::UPSTREAM_RESPONSE,
        };
        Some(fbs::HeaderDelta::create(
            &mut self.fbb,
            &fbs::HeaderDeltaArgs { base, ops: ops_vector },
        ))
    }
}
