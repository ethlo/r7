//! The scripts in `compat/http`, run against the Rust gateway the way Java's `HttpCompatTest`
//! runs them against the Java one: the same client, the same recording upstream, the same
//! normalising. Every script must match its expected files.
//!
//! `R7_COMPAT_SHOW=1` prints what differs; `R7_COMPAT_ONLY=a,b` runs only the scripts named.

use std::collections::{BTreeSet, HashMap};
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use r7_server::runtime::Runtime;

const DEFAULT_UPSTREAM_RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nok";
const CLIENT_IDLE: Duration = Duration::from_millis(1000);
const UPSTREAM_IDLE: Duration = Duration::from_millis(500);
const SETTLE: Duration = Duration::from_millis(200);

fn compat_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../compat/http")
}

// --- Escapes ---------------------------------------------------------------------------------

fn decode(text: &str) -> Vec<u8> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if c == '\n' || c == '\r' {
            continue;
        }
        assert!(
            !(c as u32 > 0x7e || (c < ' ' && c != '\t')),
            "byte {} must be written as an escape",
            c as u32
        );
        if c != '\\' {
            out.push(c as u8);
            continue;
        }
        let next = chars[i];
        i += 1;
        match next {
            'r' => out.push(b'\r'),
            'n' => out.push(b'\n'),
            't' => out.push(b'\t'),
            '\\' => out.push(b'\\'),
            'x' => {
                let hex: String = chars[i..i + 2].iter().collect();
                out.push(u8::from_str_radix(&hex, 16).expect("hex escape"));
                i += 2;
            }
            other => panic!("unknown escape \\{other}"),
        }
    }
    out
}

fn encode(bytes: &[u8]) -> String {
    let mut text = String::new();
    for &b in bytes {
        match b {
            b'\r' => text.push_str("\\r"),
            b'\n' => text.push_str("\\n\n"),
            b'\t' => text.push_str("\\t"),
            b'\\' => text.push_str("\\\\"),
            c if !(0x20..=0x7e).contains(&c) => text.push_str(&format!("\\x{c:02X}")),
            c => text.push(c as char),
        }
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

// --- Normalising -----------------------------------------------------------------------------

fn find(text: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if from > text.len() {
        return None;
    }
    text[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| i + from)
}

/// Whether a value is a request id r7 made up: 16 base58 characters.
fn is_request_id(value: &[u8]) -> bool {
    value.len() == 16
        && value
            .iter()
            .all(|b| b.is_ascii_alphanumeric() && !matches!(b, b'0' | b'O' | b'I' | b'l'))
}

/// The head's lines with the `Date` and `X-Request-Id` values replaced, and an
/// `X-Correlation-Id` that is a request id r7 made up.
fn mask_head(head: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(head.len());
    let mut pos = 0;
    while pos < head.len() {
        let end = head[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(head.len(), |i| pos + i + 1);
        let line = &head[pos..end];
        let mut masked = false;
        for (name, token, only_ids) in [
            (&b"date: "[..], &b"<date>"[..], false),
            (&b"x-request-id: "[..], &b"<request-id>"[..], false),
            (&b"x-correlation-id: "[..], &b"<request-id>"[..], true),
        ] {
            if line.len() >= name.len() && line[..name.len()].eq_ignore_ascii_case(name) {
                let rest = &line[name.len()..];
                let keep = rest
                    .iter()
                    .position(|&b| b == b'\r' || b == b'\n')
                    .unwrap_or(rest.len());
                if only_ids && !is_request_id(&rest[..keep]) {
                    continue;
                }
                out.extend_from_slice(&line[..name.len()]);
                out.extend_from_slice(token);
                out.extend_from_slice(&rest[keep..]);
                masked = true;
                break;
            }
        }
        if !masked {
            out.extend_from_slice(line);
        }
        pos = end;
    }
    out
}

fn head_lines(head: &[u8]) -> impl Iterator<Item = &[u8]> {
    head.split(|&b| b == b'\n').map(|l| l.strip_suffix(b"\r").unwrap_or(l))
}

fn is_chunked(head: &[u8]) -> bool {
    head_lines(head).any(|l| {
        l.len() >= 18
            && l[..18].eq_ignore_ascii_case(b"transfer-encoding:")
            && l.to_ascii_lowercase().windows(7).any(|w| w == b"chunked")
    })
}

fn content_length(head: &[u8]) -> Option<&[u8]> {
    head_lines(head).find_map(|l| {
        if l.len() < 15 || !l[..15].eq_ignore_ascii_case(b"content-length:") {
            return None;
        }
        let value = &l[15..];
        let trimmed: &[u8] = {
            let s = value
                .iter()
                .position(|&b| b != b' ' && b != b'\t')
                .unwrap_or(value.len());
            let e = value
                .iter()
                .rposition(|&b| b != b' ' && b != b'\t')
                .map_or(s, |i| i + 1);
            &value[s..e]
        };
        (!trimmed.is_empty() && trimmed.iter().all(u8::is_ascii_digit)).then_some(trimmed)
    })
}

fn significant_hex(hex: &str) -> Option<&str> {
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut start = 0;
    while start < hex.len() - 1 && hex.as_bytes()[start] == b'0' {
        start += 1;
    }
    Some(&hex[start..])
}

fn chunked_end(text: &[u8], from: usize) -> usize {
    let mut pos = from;
    loop {
        let Some(line_end) = find(text, b"\r\n", pos) else {
            return text.len();
        };
        let line = String::from_utf8_lossy(&text[pos..line_end]).into_owned();
        let first = line.split(';').next().unwrap_or_default().trim().to_owned();
        let Some(hex) = significant_hex(&first) else {
            return text.len();
        };
        if hex.len() > 7 {
            return text.len();
        }
        let size = usize::from_str_radix(hex, 16).unwrap_or(0);
        pos = line_end + 2;
        if size == 0 {
            loop {
                let Some(end) = find(text, b"\r\n", pos) else {
                    return text.len();
                };
                let empty = end == pos;
                pos = end + 2;
                if empty {
                    return pos;
                }
            }
        }
        pos += size + 2;
        if pos > text.len() {
            return text.len();
        }
    }
}

fn replace_port(text: &[u8], port: u16, token: &[u8]) -> Vec<u8> {
    let digits = port.to_string().into_bytes();
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if text[i..].starts_with(&digits)
            && (i == 0 || !text[i - 1].is_ascii_digit())
            && text.get(i + digits.len()).is_none_or(|b| !b.is_ascii_digit())
        {
            out.extend_from_slice(token);
            i += digits.len();
        } else {
            out.push(text[i]);
            i += 1;
        }
    }
    out
}

fn normalise(bytes: &[u8], head_request: bool, gateway_port: u16, upstream_port: u16) -> Vec<u8> {
    let len = bytes.len();
    let mut out = Vec::with_capacity(len);
    let mut pos = 0;
    while pos < len {
        let crlf = find(bytes, b"\r\n\r\n", pos);
        let lf = find(bytes, b"\n\n", pos);
        let head_end = match (crlf, lf) {
            (Some(c), l) if l.is_none_or(|l| c < l) => c + 4,
            (_, Some(l)) => l + 2,
            _ => len,
        };
        let head = &bytes[pos..head_end];
        out.extend_from_slice(&mask_head(head));
        pos = head_end;
        let response = head.starts_with(b"HTTP/");
        let status: i32 = if response && head.len() >= 12 {
            std::str::from_utf8(&head[9..12])
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(-1)
        } else {
            -1
        };
        let body_end = if status == 101 {
            len
        } else if response && (status / 100 == 1 || status == 204 || status == 304 || head_request) {
            pos
        } else if is_chunked(head) {
            chunked_end(bytes, pos)
        } else if let Some(digits) = content_length(head) {
            let cap = len - pos;
            let mut value: usize = 0;
            let mut saturated = false;
            for &d in digits {
                value = value.saturating_mul(10).saturating_add(usize::from(d - b'0'));
                if value >= cap {
                    saturated = true;
                    break;
                }
            }
            pos + if saturated { cap } else { value }
        } else if response {
            len
        } else {
            pos
        };
        out.extend_from_slice(&bytes[pos..body_end]);
        pos = body_end;
    }
    let out = replace_port(&out, gateway_port, b"<gateway-port>");
    replace_port(&out, upstream_port, b"<upstream-port>")
}

// --- The recording upstream ------------------------------------------------------------------

#[derive(Default)]
struct UpstreamState {
    received: Vec<Vec<u8>>,
    answer: Vec<u8>,
    script: u64,
    reading: usize,
}

struct RecordingUpstream {
    port: u16,
    state: Arc<(Mutex<UpstreamState>, Condvar)>,
}

fn closes_after(response: &[u8]) -> bool {
    let text = String::from_utf8_lossy(response).to_ascii_lowercase();
    let mut pos = 0;
    loop {
        let head_end = text[pos..].find("\r\n\r\n").map(|i| i + pos);
        let head = &text[pos..head_end.unwrap_or(text.len())];
        if head.starts_with("http/1.1 101") {
            return true;
        }
        if let Some(end) = head_end
            && head.starts_with("http/1.1 1")
        {
            pos = end + 4;
            continue;
        }
        return head.split("\r\n").any(|line| {
            line.strip_prefix("connection:")
                .is_some_and(|tokens| tokens.split(',').any(|t| t.trim() == "close"))
        });
    }
}

/// Bytes read one at a time, each kept.
struct Recorder<'a, R> {
    stream: &'a mut R,
    bytes: &'a mut Vec<u8>,
}

impl<R: Read> Recorder<'_, R> {
    fn byte(&mut self) -> Option<u8> {
        let mut b = [0u8; 1];
        match self.stream.read(&mut b) {
            Ok(1) => {
                self.bytes.push(b[0]);
                Some(b[0])
            }
            _ => None,
        }
    }

    fn line(&mut self) -> Option<String> {
        let mut text = Vec::new();
        let mut previous = None;
        loop {
            let b = self.byte()?;
            if previous == Some(b'\r') && b == b'\n' {
                text.pop();
                return Some(String::from_utf8_lossy(&text).into_owned());
            }
            text.push(b);
            previous = Some(b);
        }
    }
}

/// Reads one request as Java's `RequestReader` does: whether it arrived whole.
fn read_request(stream: &mut impl Read, bytes: &mut Vec<u8>) -> bool {
    let mut r = Recorder { stream, bytes };
    let end = b"\r\n\r\n";
    let mut matched = 0;
    while matched < 4 {
        let Some(b) = r.byte() else {
            return false;
        };
        matched = if b == end[matched] {
            matched + 1
        } else if b == b'\r' {
            1
        } else {
            0
        };
    }
    let lower = String::from_utf8_lossy(r.bytes).to_ascii_lowercase();
    let chunked = lower
        .split("\r\n")
        .skip(1)
        .any(|l| l.starts_with("transfer-encoding:") && l.contains("chunked"));
    if chunked {
        loop {
            let Some(size_line) = r.line() else {
                return false;
            };
            let first = size_line.split(';').next().unwrap_or_default().trim().to_owned();
            let Some(hex) = significant_hex(&first) else {
                return false;
            };
            if hex.len() > 15 {
                return false;
            }
            let size = u64::from_str_radix(hex, 16).unwrap_or(0);
            if size == 0 {
                loop {
                    match r.line() {
                        None => return false,
                        Some(t) if t.is_empty() => return true,
                        Some(_) => {}
                    }
                }
            }
            for _ in 0..size {
                if r.byte().is_none() {
                    return false;
                }
            }
            for expected in *b"\r\n" {
                match r.byte() {
                    Some(b) if b == expected => {}
                    _ => return false,
                }
            }
        }
    }
    let length = lower.split("\r\n").find_map(|l| {
        l.strip_prefix("content-length:")
            .map(|v| v.trim_matches(|c| c == ' ' || c == '\t').to_owned())
    });
    if let Some(value) = length {
        let significant = value.trim_start_matches('0');
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) || significant.len() > 18 {
            return false;
        }
        let n: u64 = value.parse().unwrap_or(0);
        for _ in 0..n {
            if r.byte().is_none() {
                return false;
            }
        }
    }
    true
}

impl RecordingUpstream {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("upstream listener");
        let port = listener.local_addr().expect("address").port();
        let state = Arc::new((Mutex::new(UpstreamState::default()), Condvar::new()));
        let shared = state.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    return;
                };
                let shared = shared.clone();
                thread::spawn(move || serve_upstream(stream, &shared));
            }
        });
        Self { port, state }
    }

    fn expect(&self, answer: Vec<u8>) {
        let mut s = self.state.0.lock().expect("lock");
        s.answer = answer;
        s.received.clear();
        s.script += 1;
    }

    fn received(&self, max_wait: Duration) -> Vec<Vec<u8>> {
        let deadline = Instant::now() + max_wait;
        let (lock, cond) = &*self.state;
        let mut s = lock.lock().expect("lock");
        while s.reading > 0 && Instant::now() < deadline {
            s = cond.wait_timeout(s, deadline - Instant::now()).expect("wait").0;
        }
        s.received.clone()
    }
}

fn serve_upstream(mut stream: TcpStream, state: &(Mutex<UpstreamState>, Condvar)) {
    let _ = stream.set_read_timeout(Some(UPSTREAM_IDLE));
    let mut pending: Option<u8> = None;
    loop {
        if pending.is_none() {
            let mut first = [0u8; 1];
            match stream.read(&mut first) {
                Ok(0) => return,
                Ok(_) => pending = Some(first[0]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
                Err(_) => return,
            }
        }
        let script = {
            let mut s = state.0.lock().expect("lock");
            s.reading += 1;
            s.script
        };
        let mut bytes = vec![pending.take().unwrap_or_default()];
        let complete = {
            let mut reader = (&stream).chain(std::io::empty());
            read_request_after_first(&mut reader, &mut bytes)
        };
        let answer = {
            let mut s = state.0.lock().expect("lock");
            if s.script == script && !bytes.is_empty() {
                s.received.push(bytes);
            }
            s.reading -= 1;
            state.1.notify_all();
            (s.script == script).then(|| s.answer.clone())
        };
        if !complete {
            return;
        }
        let Some(response) = answer else {
            return;
        };
        if response.is_empty() {
            return;
        }
        if stream.write_all(&response).and_then(|()| stream.flush()).is_err() {
            return;
        }
        if closes_after(&response) {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
    }
}

/// `read_request` for a request whose first byte is already in `bytes`.
fn read_request_after_first(stream: &mut impl Read, bytes: &mut Vec<u8>) -> bool {
    let first = bytes.pop().unwrap_or_default();
    let mut replay = std::io::Cursor::new(vec![first]).chain(stream);
    read_request(&mut replay, bytes)
}

// --- The client ------------------------------------------------------------------------------

fn send(port: u16, request: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to the gateway");
    stream.set_read_timeout(Some(CLIENT_IDLE)).expect("timeout");
    stream.write_all(request).expect("write the request");
    stream.flush().expect("flush");
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&buffer[..n]),
            Err(_) => break,
        }
    }
    bytes
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("address")
        .port()
}

// --- The run ---------------------------------------------------------------------------------

struct Gateway {
    port: u16,
}

fn start_gateway(env: HashMap<String, String>, listener: std::net::TcpListener) -> Gateway {
    let dir = compat_dir();
    let routes_path = dir.join("routes.yaml");
    let server_path = dir.join("server.yaml");
    let routes = std::fs::read_to_string(&routes_path).expect("routes.yaml");
    let server = std::fs::read_to_string(&server_path).expect("server.yaml");
    let lookup = |name: &str| env.get(name).cloned();
    let runtime = Runtime::load((&routes_path, &routes), (&server_path, Some(&server)), &lookup)
        .expect("the compat configuration loads");
    let port = listener.local_addr().expect("address").port();
    listener.set_nonblocking(true).expect("nonblocking");
    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("listener");
            let _ = r7_server::server::serve(listener, Arc::new(runtime)).await;
        });
    });
    Gateway { port }
}

fn check(expected_file: &Path, actual: &str, problems: &mut Vec<String>) {
    match std::fs::read_to_string(expected_file) {
        Err(_) => problems.push(format!("{} is missing", expected_file.display())),
        Ok(expected) if expected != actual => problems.push(format!(
            "{} differs\n--- expected\n{expected}--- actual\n{actual}",
            expected_file.display()
        )),
        Ok(_) => {}
    }
}

#[test]
fn compat_http_scripts() {
    let upstream = RecordingUpstream::start();
    let listener = std::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("gateway listener");
    let gateway_port = listener.local_addr().expect("address").port();
    let work_dir = std::env::temp_dir().join(format!("r7-compat-{}", std::process::id()));
    std::fs::create_dir_all(&work_dir).expect("work dir");
    let env: HashMap<String, String> = [
        ("COMPAT_GATEWAY_PORT", gateway_port.to_string()),
        ("COMPAT_MANAGEMENT_PORT", free_port().to_string()),
        ("COMPAT_UPSTREAM_PORT", upstream.port.to_string()),
        ("COMPAT_DEAD_PORT", free_port().to_string()),
        ("COMPAT_WORK_DIR", work_dir.display().to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    let gateway = start_gateway(env, listener);

    let only = std::env::var("R7_COMPAT_ONLY").ok();
    let show = std::env::var("R7_COMPAT_SHOW").is_ok();
    let mut scripts: Vec<PathBuf> = std::fs::read_dir(compat_dir().join("scripts"))
        .expect("scripts")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    scripts.sort();
    assert!(!scripts.is_empty(), "there are scripts");

    let mut passing = BTreeSet::new();
    let mut failing = Vec::new();
    for dir in &scripts {
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned();
        if only.as_deref().is_some_and(|o| !o.split(',').any(|n| n == name)) {
            continue;
        }
        let request = decode(&std::fs::read_to_string(dir.join("request.txt")).expect("request.txt"));
        let answer = match std::fs::read_to_string(dir.join("upstream.txt")) {
            Ok(text) => decode(&text),
            Err(_) => DEFAULT_UPSTREAM_RESPONSE.to_vec(),
        };
        upstream.expect(answer);
        let response = send(gateway.port, &request);
        thread::sleep(SETTLE);
        let received = upstream.received(UPSTREAM_IDLE + Duration::from_millis(1000));
        let upstream_text: String = received
            .iter()
            .map(|one| encode(&normalise(one, false, gateway.port, upstream.port)))
            .collect();
        let head_request = request.len() >= 5 && request[..5].eq_ignore_ascii_case(b"HEAD ");
        let response_text = encode(&normalise(&response, head_request, gateway.port, upstream.port));
        let mut problems = Vec::new();
        check(&dir.join("expected-upstream.txt"), &upstream_text, &mut problems);
        check(&dir.join("expected-response.txt"), &response_text, &mut problems);
        if problems.is_empty() {
            passing.insert(name);
        } else {
            if show {
                eprintln!("=== {name}\n{}", problems.join("\n"));
            }
            failing.push(name);
        }
    }

    let _ = std::fs::remove_dir_all(&work_dir);
    assert!(
        failing.is_empty(),
        "scripts that do not match: {failing:?} (R7_COMPAT_SHOW=1 shows why)"
    );
    eprintln!("{} compat/http scripts match", passing.len());
}

#[test]
fn escapes_round_trip() {
    let bytes = b"GET / HTTP/1.1\r\nX: \x81\t\\\r\n\r\n";
    assert_eq!(decode(&encode(bytes)), bytes.to_vec());
}
