//! The upstream side: targets and their connection pools, and HTTP/1.1 heads as r7 writes and
//! reads them (Java's `HttpUpstream`, `TargetAddress` and `Http1`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

use crate::headers::Headers;
use crate::io::Input;
use crate::request::is_token_char;

/// Largest upstream response head, and most header lines in one (Java's `UpstreamOptions`).
pub const MAX_HEAD_BYTES: usize = 64 * 1024;
pub const MAX_HEADER_COUNT: usize = 200;
const MAX_INTERIM_RESPONSES: usize = 16;
pub const MAX_CHUNK_LINE: usize = 4096;
const MAX_IDLE_PER_TARGET: usize = 64;

/// How a route talks to its targets.
#[derive(Debug, Clone)]
pub struct Options {
    pub read_timeout: Duration,
    pub connect_timeout: Duration,
    pub idle_ttl: Duration,
    pub max_connections_per_target: usize,
    pub max_queue_per_target: usize,
    pub max_request_time: Duration,
    pub preserve_host: bool,
}

/// Where a target URL points (`TargetAddress.of`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetAddress {
    pub host: String,
    pub port: u16,
    pub secure: bool,
    pub base_path: String,
    pub host_header: String,
}

impl TargetAddress {
    pub fn of(url: &str) -> Result<Self, String> {
        let uri = r7_core::uri::parse(url)?;
        let host = uri.host.ok_or_else(|| format!("{url} names no host"))?;
        let secure = uri.scheme.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("https"));
        let port = match uri.port {
            Some(p) => u16::try_from(p).map_err(|_| format!("{url} names a port out of range"))?,
            None if secure => 443,
            None => 80,
        };
        let base_path = if uri.path == "/" {
            String::new()
        } else {
            uri.path.clone()
        };
        let host_header = if uri.port.is_some() {
            format!("{host}:{port}")
        } else {
            host.clone()
        };
        Ok(Self {
            host,
            port,
            secure,
            base_path,
            host_header,
        })
    }
}

/// One connection to a target.
pub struct Conn {
    pub input: Input<OwnedReadHalf>,
    pub out: BufWriter<OwnedWriteHalf>,
    pub reused: bool,
}

impl Conn {
    fn new(stream: TcpStream) -> Self {
        let (read, write) = stream.into_split();
        Self {
            input: Input::new(read),
            out: BufWriter::with_capacity(8192, write),
            reused: false,
        }
    }
}

pub struct Target {
    pub uri: String,
    pub address: TargetAddress,
    idle: Mutex<VecDeque<(Conn, Instant)>>,
    slots: Arc<Semaphore>,
    waiting: AtomicUsize,
    max_queue: usize,
}

/// Why a connection could not be had.
#[derive(Debug)]
pub enum ConnectError {
    /// Refused, or not made within the connect timeout: the next target may be tried.
    Failed,
    /// Any other failure, such as a name that does not resolve.
    Other(String),
}

impl Target {
    fn new(uri: &str, max_connections: usize, max_queue: usize) -> Result<Self, String> {
        Ok(Self {
            uri: uri.to_owned(),
            address: TargetAddress::of(uri)?,
            idle: Mutex::new(VecDeque::new()),
            slots: Arc::new(Semaphore::new(max_connections.min(Semaphore::MAX_PERMITS))),
            waiting: AtomicUsize::new(0),
            max_queue,
        })
    }

    /// A slot for one more request in flight, waiting until `deadline` behind at most
    /// `max_queue` others; `Err` with the reason when there is none.
    pub async fn acquire_slot(&self, deadline: Instant) -> Result<OwnedSemaphorePermit, String> {
        if let Ok(permit) = self.slots.clone().try_acquire_owned() {
            return Ok(permit);
        }
        if self.waiting.fetch_add(1, Ordering::SeqCst) + 1 > self.max_queue {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            return Err(format!("Connection pool full for: {}", self.uri));
        }
        let result = tokio::time::timeout_at(deadline.into(), self.slots.clone().acquire_owned()).await;
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        match result {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err(format!(
                "No connection to {} came free within max_request_time",
                self.uri
            )),
        }
    }

    /// An idle connection young enough to reuse, else a new one.
    pub async fn acquire(&self, options: &Options, deadline: Instant) -> Result<Conn, ConnectError> {
        let now = Instant::now();
        loop {
            let next = self.idle.lock().map(|mut idle| idle.pop_front()).ok().flatten();
            let Some((mut conn, since)) = next else {
                break;
            };
            if now.duration_since(since) < options.idle_ttl && !peer_closed(&mut conn) {
                conn.reused = true;
                return Ok(conn);
            }
        }
        self.connect(options, deadline).await
    }

    pub async fn connect(&self, options: &Options, deadline: Instant) -> Result<Conn, ConnectError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_millis(1) {
            return Err(ConnectError::Failed);
        }
        let limit = options.connect_timeout.min(remaining);
        let address = (self.address.host.as_str(), self.address.port);
        match timeout(limit, TcpStream::connect(address)).await {
            Err(_) => Err(ConnectError::Failed),
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => Err(ConnectError::Failed),
            Ok(Err(e)) => Err(ConnectError::Other(e.to_string())),
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                Ok(Conn::new(stream))
            }
        }
    }

    /// Back to the pool, or closed when the pool is full.
    pub fn release(&self, conn: Conn) {
        if let Ok(mut idle) = self.idle.lock()
            && idle.len() < MAX_IDLE_PER_TARGET
        {
            idle.push_front((conn, Instant::now()));
        }
    }

    fn close_idle(&self) {
        if let Ok(mut idle) = self.idle.lock() {
            idle.clear();
        }
    }
}

/// Whether a pooled connection's peer has closed it or sent bytes nobody asked for.
fn peer_closed(conn: &mut Conn) -> bool {
    if !conn.input.data().is_empty() {
        return true;
    }
    let mut probe = [0u8; 1];
    match conn.input.reader_mut().try_read(&mut probe) {
        Ok(_) => true,
        Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
    }
}

/// A route's targets, those up taking requests in turn.
pub struct Upstream {
    pub options: Options,
    all: Vec<Arc<Target>>,
    up: RwLock<Vec<Arc<Target>>>,
    next: AtomicUsize,
}

impl Upstream {
    pub fn new(options: Options, urls: &[String], start_up: bool) -> Result<Self, String> {
        let all = urls
            .iter()
            .map(|u| Target::new(u, options.max_connections_per_target, options.max_queue_per_target).map(Arc::new))
            .collect::<Result<Vec<_>, _>>()?;
        let up = if start_up { all.clone() } else { Vec::new() };
        Ok(Self {
            options,
            all,
            up: RwLock::new(up),
            next: AtomicUsize::new(0),
        })
    }

    pub fn targets(&self) -> &[Arc<Target>] {
        &self.all
    }

    pub fn has_available_targets(&self) -> bool {
        self.up.read().map(|up| !up.is_empty()).unwrap_or(false)
    }

    pub fn target_count(&self) -> usize {
        self.up.read().map(|up| up.len()).unwrap_or(0)
    }

    /// The next target up, round robin.
    pub fn pick(&self) -> Option<Arc<Target>> {
        let up = self.up.read().ok()?;
        if up.is_empty() {
            return None;
        }
        let i = self.next.fetch_add(1, Ordering::Relaxed) % up.len();
        Some(up[i].clone())
    }

    pub fn on_target_up(&self, uri: &str) {
        if let Ok(mut up) = self.up.write()
            && !up.iter().any(|t| t.uri == uri)
            && let Some(t) = self.all.iter().find(|t| t.uri == uri)
        {
            up.push(t.clone());
        }
    }

    pub fn on_target_down(&self, uri: &str) {
        if let Ok(mut up) = self.up.write() {
            up.retain(|t| {
                let keep = t.uri != uri;
                if !keep {
                    t.close_idle();
                }
                keep
            });
        }
    }
}

/// Whether a method may be sent again after the first try reached the upstream.
pub fn is_idempotent(method: &str) -> bool {
    matches!(method, "GET" | "HEAD" | "OPTIONS" | "TRACE" | "PUT" | "DELETE")
}

fn is_field_value(value: &str) -> bool {
    value
        .chars()
        .all(|c| !((c < ' ' && c != '\t') || c == '\u{7f}' || (c as u32) > 0xff))
}

/// The port a client addressed: the `Host` port, else the scheme's (`Http1.portOf`).
pub fn port_of(host: Option<&str>, scheme: &str) -> u16 {
    let fallback = if scheme.eq_ignore_ascii_case("https") { 443 } else { 80 };
    let Some(host) = host else {
        return fallback;
    };
    let bracket = host.rfind(']').map_or(-1, |i| i as isize);
    let colon = host.rfind(':').map_or(-1, |i| i as isize);
    if colon <= bracket || colon as usize == host.len() - 1 {
        return fallback;
    }
    let mut port: u32 = 0;
    for c in host[colon as usize + 1..].chars() {
        if !c.is_ascii_digit() || port > 65_535 {
            return fallback;
        }
        port = port * 10 + (c as u32 - '0' as u32);
    }
    if (1..=65_535).contains(&port) {
        port as u16
    } else {
        fallback
    }
}

/// The host name a client addressed, without a port (`Http1.hostNameOf`).
pub fn host_name_of(host: Option<&str>) -> &str {
    match host {
        None | Some("") => "localhost",
        Some(host) => {
            let bracket = host.rfind(']').map_or(-1, |i| i as isize);
            match host.rfind(':') {
                Some(colon) if colon as isize > bracket => &host[..colon],
                _ => host,
            }
        }
    }
}

/// What the upstream request needs from the exchange.
pub struct Forward<'a> {
    pub method: &'a str,
    pub target: &'a str,
    pub headers: &'a Headers,
    pub forwarded_for: &'a str,
    pub forwarded_proto: &'a str,
}

/// The request head r7 sends (`Http1.requestHead`); `None` when the request cannot be written
/// as HTTP/1.1, which the client hears as 400.
pub fn request_head(target: &Target, preserve_host: bool, f: &Forward<'_>) -> Option<Vec<u8>> {
    if !is_field_value(f.target) || f.target.contains(' ') {
        return None;
    }
    let mut s = String::with_capacity(512);
    s.push_str(f.method);
    s.push(' ');
    s.push_str(&target.address.base_path);
    s.push_str(f.target);
    s.push_str(" HTTP/1.1\r\n");
    let original_host = f.headers.first("Host");
    let preserve = preserve_host && original_host.is_some();
    if preserve && original_host.is_some_and(|h| !is_field_value(h) || h.is_empty()) {
        return None;
    }
    s.push_str("Host: ");
    s.push_str(if preserve {
        original_host.unwrap_or_default()
    } else {
        &target.address.host_header
    });
    s.push_str("\r\n");
    for (name, value) in f.headers.iter() {
        if [
            "Host",
            "Expect",
            "X-Forwarded-For",
            "Content-Length",
            "Transfer-Encoding",
        ]
        .iter()
        .any(|n| name.eq_ignore_ascii_case(n))
        {
            continue;
        }
        s.push_str(name);
        s.push_str(": ");
        s.push_str(value);
        s.push_str("\r\n");
    }
    let mut chain: Vec<&str> = f.headers.all("X-Forwarded-For").collect();
    chain.push(f.forwarded_for);
    s.push_str("X-Forwarded-For: ");
    s.push_str(&chain.join(", "));
    s.push_str("\r\n");
    if !f.headers.contains("X-Forwarded-Host")
        && let Some(host) = original_host
    {
        s.push_str("X-Forwarded-Host: ");
        s.push_str(host);
        s.push_str("\r\n");
    }
    let proto = f.headers.first("X-Forwarded-Proto");
    if proto.is_none() {
        s.push_str("X-Forwarded-Proto: ");
        s.push_str(f.forwarded_proto);
        s.push_str("\r\n");
    }
    if !f.headers.contains("X-Forwarded-Server") {
        s.push_str("X-Forwarded-Server: ");
        s.push_str(host_name_of(original_host));
        s.push_str("\r\n");
    }
    if !f.headers.contains("X-Forwarded-Port") {
        s.push_str("X-Forwarded-Port: ");
        s.push_str(&port_of(original_host, proto.unwrap_or(f.forwarded_proto)).to_string());
        s.push_str("\r\n");
    }
    if f.headers.contains("Transfer-Encoding") {
        s.push_str("Transfer-Encoding: chunked\r\n");
    } else if f.headers.contains("Content-Length") {
        let length = request_content_length(f.headers).ok()?;
        s.push_str("Content-Length: ");
        s.push_str(&length.to_string());
        s.push_str("\r\n");
    }
    s.push_str("\r\n");
    Some(s.chars().map(|c| c as u8).collect())
}

/// The request's length across its `Content-Length` values (`Http1.requestContentLength`).
pub fn request_content_length(headers: &Headers) -> Result<i64, String> {
    let mut length = -1;
    for value in headers.all("Content-Length") {
        length = merge_content_length(length, value)?;
    }
    Ok(length)
}

/// A `Content-Length` value merged with what came before: comma lists allowed, every member
/// the same, at most 18 digits (`Http1.mergeContentLength`).
pub fn merge_content_length(previous: i64, value: &str) -> Result<i64, String> {
    let mut merged = previous;
    for member in value.split(',') {
        let digits = member.trim();
        if digits.is_empty() || digits.len() > 18 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err("Upstream sent an invalid Content-Length".to_owned());
        }
        let length: i64 = digits
            .parse()
            .map_err(|_| "Upstream sent an invalid Content-Length".to_owned())?;
        if merged != -1 && merged != length {
            return Err("Upstream sent conflicting Content-Length values".to_owned());
        }
        merged = length;
    }
    Ok(merged)
}

/// Why talking to the upstream failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The upstream broke HTTP; never retried.
    Protocol(String),
    /// The connection failed or closed.
    Io(String),
    /// A read waited longer than the read timeout.
    Timeout,
    /// `max_request_time` ran out before the response head.
    Expired,
}

/// A response head as r7 reads it.
#[derive(Debug, Clone, Default)]
pub struct ResponseHead {
    pub status: u16,
    pub http10: bool,
    /// The headers relayed to the client, in order.
    pub relayed: Vec<(String, String)>,
    pub content_length: i64,
    pub chunked: bool,
    pub close: bool,
}

/// Reads with the read timeout and, when given, the request deadline.
pub async fn fill(
    input: &mut Input<OwnedReadHalf>,
    read_timeout: Duration,
    deadline: Option<Instant>,
) -> Result<bool, Failure> {
    let read = input.fill();
    let by_read = Instant::now() + read_timeout;
    let (until, expired) = match deadline {
        Some(d) if d < by_read => (d, true),
        _ => (by_read, false),
    };
    match tokio::time::timeout_at(until.into(), read).await {
        Ok(Ok(more)) => Ok(more),
        Ok(Err(e)) => Err(Failure::Io(e.to_string())),
        Err(_) if expired => Err(Failure::Expired),
        Err(_) => Err(Failure::Timeout),
    }
}

/// A line as `LineReader.readLine` reads it: ISO-8859-1, without its LF and an optional CR;
/// `None` at the end of the stream before any byte of it.
pub async fn read_line(
    input: &mut Input<OwnedReadHalf>,
    max: usize,
    read_timeout: Duration,
    deadline: Option<Instant>,
) -> Result<Option<String>, Failure> {
    loop {
        let data = input.data();
        if let Some(lf) = data.iter().position(|&b| b == b'\n') {
            let end = if lf > 0 && data[lf - 1] == b'\r' { lf - 1 } else { lf };
            if end > max {
                return Err(Failure::Protocol(format!(
                    "Upstream sent a line longer than {max} bytes"
                )));
            }
            let line: String = data[..end].iter().map(|&b| b as char).collect();
            input.consume(lf + 1);
            return Ok(Some(line));
        }
        if data.len() > max + 1 {
            return Err(Failure::Protocol(format!(
                "Upstream sent a line longer than {max} bytes"
            )));
        }
        let had = !data.is_empty();
        if !fill(input, read_timeout, deadline).await? {
            return if had {
                Err(Failure::Protocol(
                    "Upstream closed the connection inside a line".to_owned(),
                ))
            } else {
                Ok(None)
            };
        }
    }
}

fn parse_status_line(line: &str, head: &mut ResponseHead) -> Result<(), Failure> {
    let b = line.as_bytes();
    if b.len() < 12 || !line.starts_with("HTTP/1.") || b[8] != b' ' || (b.len() > 12 && b[12] != b' ') {
        return Err(Failure::Protocol("Malformed upstream status line".to_owned()));
    }
    match b[7] {
        b'0' => head.http10 = true,
        b'1' => head.http10 = false,
        _ => return Err(Failure::Protocol("Unsupported upstream HTTP version".to_owned())),
    }
    let mut status: u16 = 0;
    for &c in &b[9..12] {
        if !c.is_ascii_digit() {
            return Err(Failure::Protocol("Malformed upstream status code".to_owned()));
        }
        status = status * 10 + u16::from(c - b'0');
    }
    if status < 100 {
        return Err(Failure::Protocol("Malformed upstream status code".to_owned()));
    }
    head.status = status;
    Ok(())
}

fn is_hop_by_hop(name: &str) -> bool {
    ["Keep-Alive", "Proxy-Connection", "TE", "Trailer", "Upgrade"]
        .iter()
        .any(|n| name.eq_ignore_ascii_case(n))
}

fn trim_ows(s: &str) -> &str {
    s.trim_matches(|c| c == ' ' || c == '\t')
}

struct Fields {
    connection_tokens: Vec<String>,
    transfer_encoding: String,
    has_transfer_encoding: bool,
    close_token: bool,
    keep_alive_token: bool,
}

fn parse_header_line(line: &str, head: &mut ResponseHead, fields: &mut Fields) -> Result<(), Failure> {
    let first = line.as_bytes()[0];
    if first == b' ' || first == b'\t' {
        return Err(Failure::Protocol("Upstream sent a folded header line".to_owned()));
    }
    let colon = match line.find(':') {
        Some(c) if c > 0 => c,
        _ => {
            return Err(Failure::Protocol(
                "Upstream sent a header line without a name".to_owned(),
            ));
        }
    };
    if !line[..colon].bytes().all(is_token_char) || !line[..colon].is_ascii() {
        return Err(Failure::Protocol("Upstream sent an invalid header name".to_owned()));
    }
    let name = &line[..colon];
    let value = trim_ows(&line[colon + 1..]);
    if value.chars().any(|c| (c < ' ' && c != '\t') || c == '\u{7f}') {
        return Err(Failure::Protocol(format!(
            "Upstream sent a control character in header {name}"
        )));
    }
    if name.eq_ignore_ascii_case("Content-Length") {
        head.content_length = merge_content_length(head.content_length, value).map_err(Failure::Protocol)?;
    } else if name.eq_ignore_ascii_case("Transfer-Encoding") {
        fields.has_transfer_encoding = true;
        if !fields.transfer_encoding.is_empty() {
            fields.transfer_encoding.push(',');
        }
        fields.transfer_encoding.push_str(value);
    } else if name.eq_ignore_ascii_case("Connection") {
        for token in value.split(',') {
            let token = trim_ows(token);
            if token.eq_ignore_ascii_case("close") {
                fields.close_token = true;
            } else if token.eq_ignore_ascii_case("keep-alive") {
                fields.keep_alive_token = true;
            } else if !token.is_empty() {
                fields.connection_tokens.push(token.to_owned());
            }
        }
    } else if !is_hop_by_hop(name) {
        head.relayed.push((name.to_owned(), value.to_owned()));
    }
    Ok(())
}

/// The response head, interim responses other than 101 skipped (`Http1.readResponseHead`);
/// `None` when the upstream closed before sending anything.
pub async fn read_response_head(
    input: &mut Input<OwnedReadHalf>,
    read_timeout: Duration,
    deadline: Option<Instant>,
) -> Result<Option<ResponseHead>, Failure> {
    for _ in 0..=MAX_INTERIM_RESPONSES {
        let Some(status_line) = read_line(input, MAX_HEAD_BYTES, read_timeout, deadline).await? else {
            return Ok(None);
        };
        let mut head = ResponseHead {
            content_length: -1,
            ..ResponseHead::default()
        };
        parse_status_line(&status_line, &mut head)?;
        let mut budget = MAX_HEAD_BYTES as isize - status_line.len() as isize - 2;
        let mut count = 0;
        let mut fields = Fields {
            connection_tokens: Vec::new(),
            transfer_encoding: String::new(),
            has_transfer_encoding: false,
            close_token: false,
            keep_alive_token: false,
        };
        loop {
            let line = read_line(input, budget.max(0) as usize, read_timeout, deadline)
                .await?
                .ok_or_else(|| Failure::Protocol("Upstream closed the connection inside a response head".to_owned()))?;
            if line.is_empty() {
                break;
            }
            budget -= line.len() as isize + 2;
            count += 1;
            if count > MAX_HEADER_COUNT {
                return Err(Failure::Protocol(format!(
                    "Upstream sent more than {MAX_HEADER_COUNT} response headers"
                )));
            }
            parse_header_line(&line, &mut head, &mut fields)?;
        }
        if (100..200).contains(&head.status) && head.status != 101 {
            continue;
        }
        if fields.has_transfer_encoding {
            if !fields.transfer_encoding.trim().eq_ignore_ascii_case("chunked") {
                return Err(Failure::Protocol(
                    "Upstream sent a Transfer-Encoding other than chunked".to_owned(),
                ));
            }
            if head.content_length != -1 {
                head.close = true;
            }
            head.chunked = true;
            head.content_length = -1;
        }
        for token in &fields.connection_tokens {
            head.relayed.retain(|(n, _)| !n.eq_ignore_ascii_case(token));
        }
        if fields.close_token
            || (head.http10 && !fields.keep_alive_token)
            || (head.http10 && fields.has_transfer_encoding)
        {
            head.close = true;
        }
        return Ok(Some(head));
    }
    Err(Failure::Protocol(format!(
        "Upstream sent more than {MAX_INTERIM_RESPONSES} interim responses"
    )))
}

/// A chunk size line: at most 15 hex digits, optional spaces or tabs, then nothing or `;`
/// (`Http1.parseChunkSize`).
pub fn parse_chunk_size(line: &str) -> Result<u64, Failure> {
    let b = line.as_bytes();
    let mut i = 0;
    let mut size: u64 = 0;
    while i < b.len() {
        let Some(digit) = (b[i] as char).to_digit(16) else {
            break;
        };
        if i >= 15 {
            return Err(Failure::Protocol("Upstream sent an oversized chunk size".to_owned()));
        }
        size = size << 4 | u64::from(digit);
        i += 1;
    }
    if i == 0 {
        return Err(Failure::Protocol("Upstream sent a malformed chunk size".to_owned()));
    }
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    if i < b.len() && b[i] != b';' {
        return Err(Failure::Protocol("Upstream sent a malformed chunk size".to_owned()));
    }
    Ok(size)
}

/// Writes all of `data`, failing with `Expired` once `deadline` passes.
pub async fn write_all(
    out: &mut BufWriter<OwnedWriteHalf>,
    data: &[u8],
    deadline: Option<Instant>,
) -> Result<(), Failure> {
    let write = out.write_all(data);
    match deadline {
        Some(d) => match tokio::time::timeout_at(d.into(), write).await {
            Ok(r) => r.map_err(|e| Failure::Io(e.to_string())),
            Err(_) => Err(Failure::Expired),
        },
        None => write.await.map_err(|e| Failure::Io(e.to_string())),
    }
}

pub async fn flush(out: &mut BufWriter<OwnedWriteHalf>, deadline: Option<Instant>) -> Result<(), Failure> {
    let flush = out.flush();
    match deadline {
        Some(d) => match tokio::time::timeout_at(d.into(), flush).await {
            Ok(r) => r.map_err(|e| Failure::Io(e.to_string())),
            Err(_) => Err(Failure::Expired),
        },
        None => flush.await.map_err(|e| Failure::Io(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_addresses() {
        let a = TargetAddress::of("http://127.0.0.1:8080/base").unwrap();
        assert_eq!(
            (a.port, a.base_path.as_str(), a.host_header.as_str()),
            (8080, "/base", "127.0.0.1:8080")
        );
        let b = TargetAddress::of("https://api.example.com/").unwrap();
        assert_eq!(
            (b.port, b.secure, b.base_path.as_str(), b.host_header.as_str()),
            (443, true, "", "api.example.com")
        );
    }

    #[test]
    fn ports_and_host_names_as_java_reads_them() {
        assert_eq!(port_of(Some("api.example.com"), "http"), 80);
        assert_eq!(port_of(Some("api.example.com:8443"), "http"), 8443);
        assert_eq!(port_of(Some("[::1]"), "https"), 443);
        assert_eq!(port_of(Some("a:99999"), "http"), 80);
        assert_eq!(host_name_of(Some("[::1]:80")), "[::1]");
        assert_eq!(host_name_of(None), "localhost");
    }

    #[test]
    fn content_lengths_merge() {
        assert_eq!(merge_content_length(-1, "5, 5"), Ok(5));
        assert!(merge_content_length(2, "3").is_err());
        assert!(merge_content_length(-1, "+5").is_err());
        assert!(merge_content_length(-1, "1234567890123456789").is_err());
    }

    #[test]
    fn chunk_sizes() {
        assert_eq!(parse_chunk_size("1a ; ext"), Ok(26));
        assert!(parse_chunk_size("x").is_err());
        assert!(parse_chunk_size("1 2").is_err());
        assert!(parse_chunk_size("1234567890abcdef").is_err());
    }
}
