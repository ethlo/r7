//! Exchanges as WARC 1.1 records in rotating `.warc.zst` files (docs/warc.md): each record a
//! Zstandard frame of its own, so a file decompresses to a plain WARC file, and one record can be
//! read without the rest.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read};
use std::net::IpAddr;
use std::num::NonZeroUsize;
use std::path::Path;

use data_encoding::BASE32_NOPAD;
use lru::LruCache;

use crate::cdxj;
use crate::event::latin1;
use crate::exchange::{Body, BodyKind, Exchange, Head, Headers};
use crate::frames::{Compressor, Frames, record};
use crate::json::{Location, utc};
use crate::rolling::{Format, OPEN_SUFFIX, RollingFiles, Rollover, named};

const EXTENSION: &str = ".warc.zst";
const INDEX_EXTENSION: &str = ".cdxj";

/// On the last record of what is written as one: an exchange's records, or the first record of a
/// file. A file left open by a crash is cut back to the last record with it.
const GROUP_END: &str = "WARC-R7-Group-End";
/// Its name in files of tailers older than the prefix r7's fields share.
const OLD_GROUP_END: &str = "WARC-X-R7-Group-End";

/// The version of docs/warc.md that a file is written to, named in its first record.
const PROFILE_VERSION: u32 = 1;

type Fields = Vec<(&'static str, String)>;

/// The record that holds a payload in full.
#[derive(Clone, Debug)]
struct Kept {
    record_id: String,
    target: String,
    date: String,
}

/// What [`WarcWriter::write`] wrote: to be passed to [`WarcWriter::commit`] once the exchange is
/// out everywhere, or to [`WarcWriter::take_back`].
pub struct Written {
    pub at: Location,
    /// The file's next record number before it.
    first_sequence: u64,
    payloads: Vec<(String, Kept)>,
}

#[derive(Clone, Debug)]
pub struct WarcOptions {
    pub level: i32,
    /// Whether the records hold the bodies, and not only say which there were.
    pub bodies: bool,
    /// Whether each sealed file has an index next to it.
    pub index: bool,
    /// How many payloads are known again when they come in another exchange.
    pub remembered: NonZeroUsize,
}

pub struct WarcWriter {
    files: RollingFiles<Warc>,
    bodies: bool,
    payloads: LruCache<String, Kept>,
}

impl WarcWriter {
    pub fn new(rollover: Rollover, options: &WarcOptions) -> io::Result<WarcWriter> {
        let warc = Warc {
            compressor: Compressor::new(options.level)?,
            index: options.index,
            sequence: 0,
            warcinfo_id: String::new(),
        };
        if rollover.directory.is_dir() {
            // Made again from the file it is of
            let torn = format!("{INDEX_EXTENSION}{OPEN_SUFFIX}");
            for index in named(&rollover.directory, &rollover.prefix, &torn)? {
                fs::remove_file(index)?;
            }
        }
        Ok(WarcWriter {
            files: RollingFiles::new(rollover, warc)?,
            bodies: options.bodies,
            payloads: LruCache::new(options.remembered),
        })
    }

    pub fn stores_bodies(&self) -> bool {
        self.bodies
    }

    /// Writes the records of an exchange, all or none: its heads in the order they occurred, each
    /// naming the others. Nothing when no head was journaled.
    pub fn write(&mut self, exchange: &Exchange) -> io::Result<Option<Written>> {
        let legs = legs(exchange);
        if legs.is_empty() {
            return Ok(None);
        }
        // Before the group, which stays in one file: a large one makes that file larger
        self.files.roll_if_due()?;
        self.files.file_name()?;
        let first_sequence = self.files.format.sequence;

        let ids: Vec<String> = legs.iter().map(|_| record_id()).collect();
        let mut payloads = Vec::new();
        let mut frames = Vec::new();
        let mut result = Ok(());
        for (index, (leg, id)) in legs.iter().zip(&ids).enumerate() {
            let others = ids.iter().filter(|other| *other != id);
            let (kind, fields, body) = self.described(leg, id, others, &exchange.request_id, &mut payloads);
            let block = message(leg, body);
            let last = index + 1 == legs.len();
            match self.files.format.frame(kind, id, fields, &block, last) {
                Ok(frame) => frames.extend(frame),
                Err(e) => result = Err(e),
            }
        }
        match result.and_then(|()| self.files.append(&frames)) {
            Ok((file, offset)) => Ok(Some(Written {
                at: Location {
                    file,
                    offset,
                    length: frames.len() as u64,
                },
                first_sequence,
                payloads,
            })),
            Err(e) => {
                self.files.format.sequence = first_sequence;
                Err(e)
            }
        }
    }

    /// Later exchanges may point at what this one holds. Not before: a `revisit` record must never
    /// name one that was taken back.
    pub fn commit(&mut self, written: Written) {
        for (digest, kept) in written.payloads {
            if !self.payloads.contains(&digest) {
                self.payloads.put(digest, kept);
            }
        }
    }

    /// Takes the last exchange back: it is offered again, and would be in the archive twice.
    pub fn take_back(&mut self, written: &Written) -> io::Result<()> {
        self.files.format.sequence = written.first_sequence;
        self.files.take_back(&written.at.file, written.at.offset)
    }

    pub fn roll_if_due(&mut self) -> io::Result<()> {
        self.files.roll_if_due()
    }

    /// What was written is on disk once this returns.
    pub fn sync(&mut self) -> io::Result<()> {
        self.files.sync()
    }

    pub fn close(&mut self) -> io::Result<()> {
        self.files.seal()
    }

    /// The kind of record a leg becomes, its fields, and the body it holds, if it does.
    fn described<'a>(
        &mut self,
        leg: &Leg<'a>,
        id: &str,
        others: impl Iterator<Item = &'a String>,
        request_id: &str,
        payloads: &mut Vec<(String, Kept)>,
    ) -> (&'static str, Fields, Option<&'a Body>) {
        let date = instant(leg.began);
        let mut fields: Fields = vec![
            ("WARC-Date", date.clone()),
            ("WARC-Target-URI", leg.target.clone()),
            ("Content-Type", format!("application/http; msgtype={}", leg.kind)),
        ];
        fields.extend(others.map(|other| ("WARC-Concurrent-To", format!("<{other}>"))));
        fields.push(("WARC-R7-Request-Id", request_id.to_owned()));

        let mut kind = leg.kind;
        let mut stored = None;
        match (&leg.payload, leg.body) {
            (Payload::Damaged, _) => {
                fields.push(("WARC-Truncated", "unspecified".to_owned()));
                fields.push(("WARC-R7-Checksum-Mismatch", "true".to_owned()));
            }
            // A body went over the wire and the journal has none of it. Without this the record
            // would be that of a message without a body.
            (Payload::NotJournaled, _) => fields.push(("WARC-Truncated", "unspecified".to_owned())),
            (Payload::None, Some(_)) => {}
            // The upstream's side has the bytes of the client's, which that record holds, as the
            // journal keeps one copy; a side whose body is left out by configuration is written
            // the same way. Not a `revisit`, which says content is unchanged since an earlier
            // capture, and would hide the forwarded request from who looks for requests.
            (payload, None) => {
                fields.push(("WARC-Truncated", cut(leg.truncated).to_owned()));
                if let Payload::Digest(digest) = payload {
                    fields.push(("WARC-Payload-Digest", digest.clone()));
                }
            }
            (Payload::Digest(digest), Some(_)) if !self.bodies => {
                fields.push(("WARC-Truncated", cut(leg.truncated).to_owned()));
                fields.push(("WARC-Payload-Digest", digest.clone()));
            }
            // The first `truncate_body_at` bytes. They neither stand in for a whole payload nor
            // are replaced by one.
            (Payload::Digest(digest), Some(body)) if leg.truncated => {
                fields.push(("WARC-Truncated", "length".to_owned()));
                fields.push(("WARC-Payload-Digest", digest.clone()));
                stored = Some(body);
            }
            (Payload::Digest(digest), Some(body)) => {
                fields.push(("WARC-Payload-Digest", digest.clone()));
                if let Some(kept) = self.payloads.get(digest) {
                    kind = "revisit";
                    fields.extend([
                        (
                            "WARC-Profile",
                            "http://netpreserve.org/warc/1.1/revisit/identical-payload-digest".to_owned(),
                        ),
                        ("WARC-Truncated", "length".to_owned()),
                        ("WARC-Refers-To", format!("<{}>", kept.record_id)),
                        ("WARC-Refers-To-Target-URI", kept.target.clone()),
                        ("WARC-Refers-To-Date", kept.date.clone()),
                    ]);
                } else {
                    stored = Some(body);
                    let kept = Kept {
                        record_id: id.to_owned(),
                        target: leg.target.clone(),
                        date,
                    };
                    payloads.push((digest.clone(), kept));
                }
            }
        }
        if let Some(address) = leg.client {
            // Not WARC-IP-Address, which is the server the payload was fetched from
            fields.push(("WARC-R7-Client-IP", address.to_string()));
        }
        (kind, fields, stored)
    }
}

fn cut(by_limit: bool) -> &'static str {
    if by_limit { "length" } else { "unspecified" }
}

/// What is known of the body of a leg.
#[derive(Clone)]
enum Payload {
    /// There was none.
    None,
    /// What was journaled is not what the gateway saw: neither it nor a digest of it is archived.
    Damaged,
    NotJournaled,
    /// `sha256:` and the digest in base 32, as WARC tools write one.
    Digest(String),
}

impl Payload {
    fn of(exchange: &Exchange, kind: BodyKind) -> Payload {
        let body = match kind {
            BodyKind::Request => &exchange.request_body,
            BodyKind::Response => &exchange.response_body,
        };
        if exchange.mismatch(kind).is_some() {
            Payload::Damaged
        } else if body.fragments.is_empty() {
            Payload::None
        } else {
            Payload::Digest(format!("sha256:{}", BASE32_NOPAD.encode(&body.sha256())))
        }
    }
}

/// One head of the exchange, which becomes a record.
struct Leg<'a> {
    kind: &'static str,
    head: &'a [u8],
    headers: Option<&'a Headers>,
    target: String,
    /// When its message began, in epoch nanoseconds.
    began: i64,
    /// Only the client's side has one of its own.
    body: Option<&'a Body>,
    payload: Payload,
    truncated: bool,
    client: Option<IpAddr>,
}

impl<'a> Leg<'a> {
    /// The client's side of a direction, of whose body `bytes` were counted on the wire.
    fn with_body(mut self, client: Option<IpAddr>, body: &'a Body, bytes: Option<i64>) -> Leg<'a> {
        if matches!(self.payload, Payload::None) && bytes.is_some_and(|bytes| bytes > 0) {
            self.payload = Payload::NotJournaled;
        }
        self.body = Some(body);
        self.client = client;
        self
    }
}

/// The heads that were journaled, in the order they occurred.
fn legs<'a>(exchange: &'a Exchange) -> Vec<Leg<'a>> {
    let end = exchange.end.as_ref();
    // The first of these times the journal has
    let began = |times: &[Option<i64>]| times.iter().flatten().copied().find(|t| *t > 0).unwrap_or(0);
    let asked = end.map(|e| e.client_start);
    let forwarded = began(&[end.map(|e| e.proxy_start), asked]);
    // The client's response is sent from the upstream's first byte on, or straight away
    let answered = began(&[
        end.map(|e| e.proxy_first_byte_received),
        end.map(|e| e.proxy_end),
        asked,
    ]);

    // The two sides can have different addresses: a rewritten path, another host
    let target = |request: &Head, response: &Head| {
        let head = if request.start_line.is_some() {
            request
        } else {
            response
        };
        let line = request.start_line.as_deref();
        target_uri(line, head.headers.as_deref(), &exchange.request_id)
    };
    let outside = target(&exchange.client_request, &exchange.client_response);
    let inside = target(&exchange.upstream_request, &exchange.upstream_response);

    let request = Payload::of(exchange, BodyKind::Request);
    let response = Payload::of(exchange, BodyKind::Response);
    let request_cut = end.is_some_and(|e| e.request_body_truncated);
    let response_cut = end.is_some_and(|e| e.response_body_truncated);
    // Of a head r7 refused to relay, the body was never read: the one journaled is r7's own
    let relayed = exchange.upstream_response_relayed;

    let leg = |kind, head: &'a Head, target: &str, began, payload: Payload, truncated| {
        Some(Leg {
            kind,
            head: head.start_line.as_deref()?,
            headers: head.headers.as_deref(),
            target: target.to_owned(),
            began,
            body: None,
            payload,
            truncated,
            client: None,
        })
    };
    [
        leg(
            "request",
            &exchange.client_request,
            &outside,
            began(&[asked]),
            request.clone(),
            request_cut,
        )
        .map(|leg| {
            leg.with_body(
                exchange.remote_address,
                &exchange.request_body,
                end.map(|e| e.request_body_bytes),
            )
        }),
        leg(
            "request",
            &exchange.upstream_request,
            &inside,
            forwarded,
            request,
            request_cut,
        )
        .filter(|_| exchange.was_proxied()),
        leg(
            "response",
            &exchange.upstream_response,
            &inside,
            answered,
            if relayed { response.clone() } else { Payload::None },
            relayed && response_cut,
        )
        .filter(|_| exchange.was_proxied()),
        leg(
            "response",
            &exchange.client_response,
            &outside,
            answered,
            response,
            response_cut,
        )
        .map(|leg| {
            leg.with_body(
                exchange.remote_address,
                &exchange.response_body,
                end.map(|e| e.response_body_bytes),
            )
        }),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// `http://` and the host and target of a request: the journal does not say if TLS was used. A
/// request without a `Host` gets a URN, as every record must have a URI.
fn target_uri(start_line: Option<&[u8]>, headers: Option<&Headers>, request_id: &str) -> String {
    let host = headers.and_then(|headers| {
        let host = headers.iter().find(|(name, _)| name.eq_ignore_ascii_case(b"host"))?.1;
        (!host.trim_ascii().is_empty()).then(|| latin1(host))
    });
    let Some(host) = host else {
        return format!("urn:r7:request:{request_id}");
    };
    let path = start_line.and_then(|line| line.split(|&b| b == b' ').nth(1));
    format!("http://{host}{}", path.map_or("/".to_owned(), latin1))
}

/// The HTTP message a record holds, with the body or without.
fn message(leg: &Leg<'_>, body: Option<&Body>) -> Vec<u8> {
    let mut out = Vec::with_capacity(512 + body.map_or(0, Body::len));
    out.extend(leg.head);
    out.extend(b"\r\n");
    for (name, value) in leg.headers.iter().flat_map(|headers| headers.iter()) {
        out.extend(name);
        out.extend(b": ");
        out.extend(value);
        out.extend(b"\r\n");
    }
    out.extend(b"\r\n");
    for fragment in body.iter().flat_map(|body| &body.fragments) {
        out.extend(fragment);
    }
    out
}

fn record_id() -> String {
    format!("urn:uuid:{}", uuid::Uuid::new_v4())
}

/// `epoch_nanos` as WARC 1.1 writes a date, or now for a message the journal has no time of. The
/// fraction has as many digits as it needs, in threes.
fn instant(epoch_nanos: i64) -> String {
    let nanos = if epoch_nanos > 0 {
        epoch_nanos
    } else {
        i64::try_from(jiff::Timestamp::now().as_nanosecond()).unwrap_or(0) / 1000 * 1000
    };
    let at = utc(nanos);
    let mut out = at.strftime("%Y-%m-%dT%H:%M:%S").to_string();
    let _ = match at.subsec_nanosecond() {
        0 => Ok(()),
        n if n % 1_000_000 == 0 => write!(out, ".{:03}", n / 1_000_000),
        n if n % 1000 == 0 => write!(out, ".{:06}", n / 1000),
        n => write!(out, ".{n:09}"),
    };
    out.push('Z');
    out
}

/// What a WARC file holds.
struct Warc {
    compressor: Compressor,
    index: bool,
    /// The number of the next record in the file. A page lost inside a file leaves one that is
    /// whole by itself, and only a gap in these tells of it.
    sequence: u64,
    /// Of the file's first record, which the others name.
    warcinfo_id: String,
}

impl Warc {
    fn frame(&mut self, kind: &str, id: &str, fields: Fields, block: &[u8], last: bool) -> io::Result<Vec<u8>> {
        let mut head = format!("WARC/1.1\r\nWARC-Type: {kind}\r\nWARC-Record-ID: <{id}>\r\n");
        for (name, value) in fields {
            let _ = write!(head, "{name}: {value}\r\n");
        }
        if kind != "warcinfo" {
            let _ = write!(head, "WARC-Warcinfo-ID: <{}>\r\n", self.warcinfo_id);
        }
        let _ = write!(head, "WARC-R7-Sequence: {}\r\n", self.sequence);
        if last {
            let _ = write!(head, "{GROUP_END}: true\r\n");
        }
        let _ = write!(head, "Content-Length: {}\r\n\r\n", block.len());
        self.sequence += 1;
        self.compressor.frame(&[head.as_bytes(), block, b"\r\n\r\n"].concat())
    }
}

impl Format for Warc {
    const EXTENSION: &'static str = EXTENSION;

    /// Up to the last whole exchange. Its records are appended together, but not by one write of
    /// the system's, so some of the last one's can be there without the others: they are cut off,
    /// as the exchange is written again. A file of an older tailer that marks no ends is kept up
    /// to its last whole record.
    fn whole(&self, file: &File) -> io::Result<u64> {
        let mut frames = Frames::of(file)?;
        let mut first = None;
        let mut marked = false;
        let mut end = 0;
        while let Some((offset, frame)) = frames.next_frame()? {
            let after = offset + frame.len() as u64;
            let Ok(ends_group) = ends_group(frame) else {
                // Nothing from here on can be trusted
                tracing::error!("The record at offset {offset} cannot be read; keeping those before it");
                break;
            };
            if first.is_none() {
                first = Some(after);
                marked = ends_group;
            }
            if ends_group || !marked {
                end = after;
            }
        }
        // The first record alone is no exchange
        Ok(if first == Some(end) { 0 } else { end })
    }

    fn header(&mut self, file_name: &str) -> io::Result<Vec<u8>> {
        self.sequence = 0;
        self.warcinfo_id = record_id();
        let block = format!(
            "software: ethlo-r7-tailer-warc\r\n\
             format: WARC File Format 1.1\r\n\
             conformsTo: https://iipc.github.io/warc-specifications/specifications/warc-format/warc-1.1/\r\n\
             r7-profile: {PROFILE_VERSION}\r\n"
        );
        let fields = vec![
            ("WARC-Date", instant(0)),
            ("WARC-Filename", file_name.to_owned()),
            ("Content-Type", "application/warc-fields".to_owned()),
        ];
        let id = self.warcinfo_id.clone();
        self.frame("warcinfo", &id, fields, block.as_bytes(), true)
    }

    fn sealing(&self, file: &Path, sealed: &Path) -> io::Result<()> {
        if !self.index {
            return Ok(());
        }
        let name = sealed.file_name().unwrap_or_default().to_string_lossy();
        let base = name.strip_suffix(EXTENSION).unwrap_or(&name);
        let index = sealed.with_file_name(format!("{base}{INDEX_EXTENSION}"));
        let open = sealed.with_file_name(format!("{base}{INDEX_EXTENSION}{OPEN_SUFFIX}"));
        cdxj::write(file, &name, &open)?;
        fs::rename(open, index)
    }
}

/// Whether the record in `frame` is the last of what was written with it. All of it is
/// decompressed, as only its checksum tells of damage past the head.
fn ends_group(frame: &[u8]) -> io::Result<bool> {
    let mut record = record(frame)?;
    let fields = cdxj::fields(&mut record)?;
    io::copy(&mut record.by_ref(), &mut io::sink())?;
    Ok(fields.iter().any(|(name, value)| {
        [GROUP_END, OLD_GROUP_END]
            .iter()
            .any(|end| name.eq_ignore_ascii_case(end))
            && value.eq_ignore_ascii_case("true")
    }))
}
