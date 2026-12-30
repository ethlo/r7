//! Both sides of the gateway at once: a client that sends any bytes, an upstream that answers with
//! any bytes, and the journal between them. Whatever they are:
//!
//! - what reaches the upstream reads one way only, by [`wire`]'s strict rules: whole requests, on a
//!   path the guard lets through, with no hop-by-hop field and no forwarding claim of the client's;
//! - what reaches the client does too, one answer to a request and never more;
//! - the journal has every exchange, saying what the client and the upstream saw;
//! - the next client, on a connection of its own, gets its own answer.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use r7_journal::events::Level;
use r7_tailer::exchange::{Exchange, ExchangeListener, Head, Incomplete, Refusal};
use r7_tailer::integrity::Silent;
use r7_tailer::reassembly::ReassemblyOptions;
use r7_tailer::tailer::{Stop, Tailer};

use crate::gateway::{compat_env, compat_http};
use crate::wire::{self, Message, Unread};

/// Longer than any clock of the gateway's under [`SERVER`]
const DEADLINE: Duration = Duration::from_secs(10);

const SERVER: &str = "
server: { host: 127.0.0.1, port: 1 }
limits:
  max_header_size: 4KB
  max_header_count: 40
  max_entity_size: 64KB
  trusted_proxies: [127.0.0.1/32, 10.0.0.0/8]
proxy:
  max_request_time: 2s
storage:
  work_dir: ${COMPAT_WORK_DIR}
  shard_count: 1
  shard_size: 4MB
  compression: none
  journal_security:
    fingerprint_key: compat-fingerprint-key-of-at-least-32-characters
";

/// The path of the request that checks on the gateway after each input
const CANARY: &str = "/echo/canary-";
const CANARY_HOST: &str = "canary.example.com";

/// A route that takes any path, or what is no path: first, so that everything for its host is its own
const ANY: &str = "
  - id: any
    match:
      - Host: { hosts: [any.example.com] }
    upstream:
      targets:
        - url: http://127.0.0.1:${COMPAT_UPSTREAM_PORT}/any";

/// The routes of compat/http, and [`ANY`] before them, with everything journaled whole: a route's own `journal` left out.
fn routes() -> String {
    let text = std::fs::read_to_string(compat_http().join("routes.yaml")).expect("routes.yaml");
    let mut out = String::with_capacity(text.len());
    let mut skipping = false;
    for line in text.lines() {
        let indent = line.len() - line.trim_start().len();
        if skipping && indent > 4 {
            continue;
        }
        skipping = line == "    journal:";
        if !skipping {
            out.push_str(line);
            if line == "routes:" {
                out.push_str(ANY);
            }
            out.push('\n');
        }
    }
    assert!(out.contains(ANY), "no routes in compat/http's routes.yaml");
    out
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the upstream answers, and what it was sent.
#[derive(Default)]
struct Upstream {
    /// Empty for an answer of its own
    script: Vec<u8>,
    seen: Vec<Message>,
    /// The canary that was sent, which is answered with its name
    canary: Option<String>,
    /// The first thing wrong with what it was sent
    wrong: Option<String>,
}

/// Whole exchanges, as a tailer has them.
#[derive(Default)]
struct Journaled(VecDeque<Exchange>);

impl ExchangeListener for Journaled {
    fn complete(&mut self, exchange: &Exchange) -> Result<(), Refusal> {
        self.0.push_back(exchange.clone());
        Ok(())
    }

    fn incomplete(&mut self, exchange: &Exchange, reason: Incomplete) -> Result<(), Refusal> {
        panic!("the journal has part of an exchange, {reason:?}: {exchange:?}")
    }
}

struct Harness {
    address: SocketAddr,
    upstream: Arc<Mutex<Upstream>>,
    tailer: Tailer<Journaled, Silent>,
    work: PathBuf,
}

impl Harness {
    fn start() -> Harness {
        crate::gateway::abort_on_a_gateway_s_panic();
        let bind = || TcpListener::bind("127.0.0.1:0").expect("a free port");
        let (gateway, listener) = (bind(), bind());
        let address = gateway.local_addr().expect("bound");
        let upstream_port = listener.local_addr().expect("bound").port();
        let env = compat_env("r7-fuzz-exchange", address.port(), upstream_port);
        let work = PathBuf::from(&env["COMPAT_WORK_DIR"]);
        let runtime = r7_server::runtime::Runtime::load(
            ("routes.yaml".as_ref(), &routes()),
            ("server.yaml".as_ref(), Some(SERVER)),
            &|name| env.get(name).cloned(),
        )
        .expect("loads");
        let upstream = Arc::new(Mutex::new(Upstream::default()));
        let shared = upstream.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = shared.clone();
                std::thread::spawn(move || serve(stream, &shared));
            }
        });
        gateway.set_nonblocking(true).expect("non-blocking");
        std::thread::Builder::new()
            .name(crate::gateway::GATEWAY_THREADS.to_owned())
            .spawn(move || {
                let tokio = tokio::runtime::Builder::new_current_thread()
                    .thread_name(crate::gateway::GATEWAY_THREADS)
                    .enable_all()
                    .build()
                    .expect("a runtime");
                tokio.block_on(async move {
                    let gateway = tokio::net::TcpListener::from_std(gateway).expect("registered");
                    let _ = r7_server::server::serve(gateway, Arc::new(runtime)).await;
                });
            })
            .expect("a thread");
        let checkpoints = work.join("checkpoints");
        std::fs::create_dir_all(&checkpoints).expect("created");
        let tailer = Tailer::open(
            &work,
            &checkpoints,
            Journaled::default(),
            Silent,
            ReassemblyOptions::default(),
            Stop::default(),
        )
        .expect("opened");
        Harness {
            address,
            upstream,
            tailer,
            work,
        }
    }

    /// `bytes` on a connection of their own, the client's side then shut: all that came back.
    fn send(&self, bytes: &[u8]) -> Vec<u8> {
        let mut stream = TcpStream::connect(self.address).expect("connected");
        let _ = stream.set_write_timeout(Some(DEADLINE));
        let mut sender = stream.try_clone().expect("cloned");
        let mut answer = Vec::new();
        std::thread::scope(|scope| {
            // The gateway may answer and close before reading it all
            scope.spawn(move || {
                let _ = sender.write_all(bytes);
                let _ = sender.shutdown(Shutdown::Write);
            });
            let started = Instant::now();
            let mut buffer = [0; 16 * 1024];
            loop {
                let left = DEADLINE.saturating_sub(started.elapsed());
                assert!(!left.is_zero(), "the gateway kept the connection open");
                let _ = stream.set_read_timeout(Some(left));
                match stream.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => answer.extend_from_slice(&buffer[..n]),
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) if e.kind() == ErrorKind::ConnectionReset => break,
                    Err(e) => panic!("the gateway kept the connection open: {e}"),
                }
            }
        });
        answer
    }

    /// The journal's exchanges up to that of `canary`, which is left out.
    fn journaled(&mut self, canary: &str) -> Vec<Exchange> {
        let started = Instant::now();
        loop {
            self.tailer.tick().expect("the journal is read");
            let all = &mut self.tailer.listener_mut().0;
            if let Some(at) = all.iter().position(|e| target_of(e).ends_with(canary)) {
                let before = all.drain(..at).collect();
                all.pop_front();
                return before;
            }
            assert!(
                started.elapsed() < DEADLINE,
                "{canary} was answered and is not in the journal"
            );
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    /// Sealed segments the tailer is through with, deleted as retention would.
    fn forget(&self) {
        let mut sealed = r7_journal::sealed_segments(&self.work).unwrap_or_default();
        sealed.sort();
        let kept = sealed.len().saturating_sub(4);
        for old in &sealed[..kept] {
            let _ = std::fs::remove_file(old);
        }
    }
}

/// The upstream's side of one connection.
fn serve(mut stream: TcpStream, shared: &Mutex<Upstream>) {
    let mut bytes = Vec::new();
    let mut buffer = [0; 16 * 1024];
    loop {
        let (message, length) = match wire::request(&bytes, false) {
            Ok(read) => read,
            Err(Unread::Malformed(why)) => {
                let text = String::from_utf8_lossy(&bytes[..bytes.len().min(2048)]).into_owned();
                lock(shared)
                    .wrong
                    .get_or_insert(format!("the upstream was sent {why}: {text:?}"));
                return;
            }
            Err(Unread::Partial) => match stream.read(&mut buffer) {
                // A request cut short is one its client cut short
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    bytes.extend_from_slice(&buffer[..n]);
                    continue;
                }
            },
        };
        bytes.drain(..length);
        let honest =
            |body: &str| format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_bytes();
        let method = message.line[0].clone();
        let answer = {
            let mut upstream = lock(shared);
            if let Some(why) = refusable(&message) {
                upstream.wrong.get_or_insert(format!("{why}: {message:?}"));
            }
            // Not by its path alone: a route can turn what the client sent into the same
            let own = message.all("x-forwarded-host").next() == Some(CANARY_HOST.as_bytes());
            match &upstream.canary {
                Some(canary) if own && message.line[1] == *canary => honest(canary),
                _ => {
                    upstream.seen.push(message);
                    match upstream.script.is_empty() {
                        true if method == "HEAD" => honest("ok")[..38].to_vec(),
                        true => honest("ok"),
                        false => upstream.script.clone(),
                    }
                }
            }
        };
        if stream.write_all(&answer).is_err() {
            return;
        }
        // The final answer, after any that are only on the way to it
        let mut at = 0;
        let last = loop {
            match wire::response(&answer[at..], &method, false) {
                Ok((message, length)) if matches!(message.status(), 100 | 102..=199) => at += length,
                last => break last,
            }
        };
        match last {
            // A tunnel: nothing in it is HTTP
            Ok((message, _)) if message.status() == 101 => {
                let _ = stream.shutdown(Shutdown::Write);
                while matches!(stream.read(&mut buffer), Ok(1..)) {}
                return;
            }
            // Kept open, also with more sent than was asked for: that must reach nobody
            Ok(_) => {}
            Err(_) => return,
        }
    }
}

/// Fields that only say who the client is where its proxy does, `_` read as `-`.
const CLAIMS: [&str; 8] = [
    "forwarded",
    "x-real-ip",
    "x-client-ip",
    "x-rewrite-url",
    "true-client-ip",
    "x-original-url",
    "x-cluster-client-ip",
    "proxy-authorization",
];
const HOP_BY_HOP: [&str; 4] = ["keep-alive", "proxy-connection", "te", "expect"];
/// Written by r7, each once
const FORWARDING: [&str; 4] = [
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-server",
    "x-forwarded-port",
];

/// Why the upstream should not have been sent this.
fn refusable(message: &Message) -> Option<String> {
    let [_, target, _] = &message.line;
    let path = target.split('?').next().unwrap_or_default();
    if !path.starts_with('/') {
        return Some("a target that is not in origin form".to_owned());
    }
    let host = message.all("x-forwarded-host").next().unwrap_or_default();
    if host == b"any.example.com" && path != "/any" && !path.starts_with("/any/") {
        return Some("a path outside the target URL's".to_owned());
    }
    if host
        .iter()
        .any(|b| b.is_ascii_whitespace() || b"/@?#\\\"<>".contains(b))
    {
        return Some("an X-Forwarded-Host that is no host".to_owned());
    }
    if let Some(why) = r7_server::paths::check(&r7_server::paths::decode(path)) {
        return Some(format!("a path the guard refuses ({why:?})"));
    }
    for (name, _) in message.headers.iter().chain(&message.trailers) {
        let spelled = name.replace('_', "-");
        let ours = FORWARDING.contains(&&**name) || name == "x-forwarded-proto";
        if CLAIMS.contains(&&*spelled)
            || HOP_BY_HOP.contains(&&**name)
            || (spelled
                .strip_prefix("x-forwarded-")
                .is_some_and(|rest| !rest.is_empty())
                && !ours)
        {
            return Some(format!("the client's own {name}"));
        }
    }
    for name in FORWARDING {
        if message.all(name).count() != 1 || message.trailers.iter().any(|(n, _)| n == name) {
            return Some(format!("not one {name}"));
        }
    }
    let chain = message.all("x-forwarded-for").next().unwrap_or_default();
    if !chain.ends_with(b"127.0.0.1") {
        return Some("an X-Forwarded-For that does not end with the client".to_owned());
    }
    let web_socket = message.all("upgrade").any(|u| u.eq_ignore_ascii_case(b"websocket"));
    if (message.has("connection") || message.has("upgrade")) && !web_socket {
        return Some("a Connection or Upgrade".to_owned());
    }
    None
}

fn text(bytes: Option<&[u8]>) -> String {
    bytes.unwrap_or_default().iter().map(|&b| char::from(b)).collect()
}

fn line_of(head: &Head) -> [String; 3] {
    let line = text(head.start_line.as_deref());
    let mut parts = line.splitn(3, ' ').map(str::to_owned);
    [(); 3].map(|()| parts.next().unwrap_or_default())
}

fn target_of(exchange: &Exchange) -> String {
    let [_, target, _] = line_of(&exchange.client_request);
    target
}

/// The path of a target in origin or absolute form; a query may follow the authority directly.
fn path(target: &str) -> &str {
    let after_authority = match target.split_once("://") {
        Some((scheme, rest)) if !scheme.contains(['/', '?']) => &rest[rest.find(['/', '?']).unwrap_or(rest.len())..],
        _ => target,
    };
    match after_authority.split('?').next() {
        None | Some("") => "/",
        Some(path) => path,
    }
}

/// The path of a request as it is journaled: a user and a password in CONNECT's authority are not.
fn kept_path(request: &Message) -> String {
    let [method, target, _] = &request.line;
    match target.rfind('@') {
        Some(at) if method == "CONNECT" && !target.contains('/') => format!("******{}", &target[at..]),
        _ => path(target).to_owned(),
    }
}

/// The names of a head, sorted, but for `without`: values may be fingerprints.
fn names<'a>(all: impl Iterator<Item = &'a [u8]>, without: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = all
        .map(|n| text(Some(n)).to_ascii_lowercase())
        .filter(|n| !without.contains(&&**n))
        .collect();
    names.sort();
    names
}

fn head_names(head: &Head, without: &[&str]) -> Vec<String> {
    names(head.headers.iter().flat_map(|h| h.iter().map(|(n, _)| n)), without)
}

fn message_names(message: &Message, without: &[&str]) -> Vec<String> {
    names(message.headers.iter().map(|(n, _)| n.as_bytes()), without)
}

/// Every request in `bytes` up to the first that is not right, and whether that is all of them.
pub fn requests(mut bytes: &[u8]) -> (Vec<Message>, bool) {
    let mut all = Vec::new();
    while let Ok((message, length)) = wire::request(bytes, true) {
        // What follows a switch of protocols is no HTTP. HTTP/1.0 has none
        let switches = message.has("upgrade") && message.line[2] != wire::OLD;
        all.push(message);
        bytes = &bytes[length..];
        if switches {
            return (all, false);
        }
    }
    (all, bytes.is_empty())
}

/// The answers in `bytes`, each to its request, and whether the last was cut short or one is missing.
pub fn answers(mut bytes: &[u8], asked: &[Message]) -> Result<(Vec<Message>, bool), String> {
    let mut all: Vec<Message> = Vec::new();
    while !bytes.is_empty() {
        let shown = || String::from_utf8_lossy(&bytes[..bytes.len().min(300)]).into_owned();
        let Some(request) = asked.get(all.len()) else {
            return Err(format!("more answers than requests: {:?}", shown()));
        };
        match wire::response(bytes, &request.line[0], true) {
            Ok((message, length)) => {
                let old = request.line[2] == wire::OLD;
                if (message.line[0] == wire::OLD) != old && !is_unjournaled(&message) {
                    return Err(format!("answered in another version: {:?}", shown()));
                }
                // An HTTP/1.0 client is not sent chunks, and reads until the end
                if message.until_close && !old {
                    return Err(format!("an answer without a length: {:?}", shown()));
                }
                bytes = &bytes[length..];
                match message.status() {
                    101 => {
                        all.push(message);
                        return Ok((all, true));
                    }
                    100..=199 => {}
                    _ => all.push(message),
                }
            }
            Err(Unread::Partial) => return Ok((all, true)),
            Err(Unread::Malformed(why)) => return Err(format!("the client was sent {why}: {:?}", shown())),
        }
    }
    // After the last one the gateway may close, if either side said so or the client is of HTTP/1.0
    let closes = |message: &Message| message.all("connection").any(|c| c.eq_ignore_ascii_case(b"close"));
    let closed = all.last().is_some_and(closes)
        || all
            .len()
            .checked_sub(1)
            .is_some_and(|last| closes(&asked[last]) || asked[last].line[2] == wire::OLD);
    let cut = all.len() < asked.len() && !closed;
    Ok((all, cut))
}

/// Refused by hyper, without a word, before r7 has a request to journal.
fn is_unjournaled(answer: &Message) -> bool {
    let closes = answer.all("connection").any(|c| c == b"close");
    let own = answer.has("content-type");
    matches!(answer.status(), 400 | 414 | 431) && closes && answer.body.is_empty() && !own
}

/// hyper's own, or the framing r7 leaves to it
const FRAMING: [&str; 4] = ["date", "connection", "transfer-encoding", "content-length"];

/// What the journal says against what the two sides saw.
fn compare(
    asked: &[Message],
    answered: &[Message],
    cut: bool,
    honest: bool,
    seen: &[Message],
    journaled: &[Exchange],
) -> Result<(), String> {
    let mut entries: VecDeque<&Exchange> = journaled.iter().collect();
    let mut seen = seen.iter();
    for (request, answer) in asked.iter().zip(answered) {
        // Written as they end, and one whose client is not sent the upstream's body ends after its
        // answer: so not always in the order they were asked in
        let own = entries.iter().position(|e| {
            let [method, target, _] = line_of(&e.client_request);
            let status = e.end.as_ref().map(|end| end.status);
            method == request.line[0] && path(&target) == kept_path(request) && status == Some(answer.status())
        });
        if own.is_none() && is_unjournaled(answer) {
            continue;
        }
        let Some(entry) = entries.remove(own.unwrap_or(0)) else {
            return Err(format!(
                "not in the journal: {:?}, answered {:?}",
                request.line, answer.line
            ));
        };
        let end = entry.end.as_ref().ok_or("no end")?;
        let [method, target, version] = line_of(&entry.client_request);
        let [asked_method, _, asked_version] = &request.line;
        if (&*method, path(&target), &*version)
            != (
                asked_method.as_str(),
                kept_path(request).as_str(),
                asked_version.as_str(),
            )
        {
            return Err(format!("journaled as {method} {target} {version}: {:?}", request.line));
        }
        let [in_version, status, _] = line_of(&entry.client_response);
        if end.status != answer.status() || status != answer.line[1] || in_version != answer.line[0] {
            return Err(format!("journaled as {} and {status}: {:?}", end.status, answer.line));
        }
        if message_names(request, &[]) != head_names(&entry.client_request, &[]) {
            return Err(format!(
                "request fields {:?} journaled as {:?}",
                request.headers, entry.client_request
            ));
        }
        let (sent, kept) = (
            message_names(answer, &FRAMING),
            head_names(&entry.client_response, &FRAMING),
        );
        if sent != kept {
            return Err(format!("answer fields {sent:?} journaled as {kept:?}"));
        }
        let whole = |head: &Head| head.level == Some(Level::Full);
        // An answer that carries none, whose upstream's is on record all the same
        let bodiless = request.line[0] == "HEAD" || matches!(answer.status(), 101 | 204 | 205 | 304);
        if whole(&entry.client_response) && !bodiless && entry.response_body.fragments.concat() != answer.body {
            return Err(format!(
                "the body {:?} of {:?} to {:?} journaled as {:?}",
                answer.body, answer.line, request.line, entry.response_body
            ));
        }
        let body = entry.request_body.fragments.concat();
        if !request.body.starts_with(&body) {
            return Err(format!("a request's body {:?} journaled as {body:?}", request.body));
        }
        if honest && entry.upstream_response.start_line.is_some() {
            let Some(seen) = seen.next() else {
                return Err(format!("the upstream was not asked {:?}", entry.upstream_request));
            };
            let [method, target, _] = line_of(&entry.upstream_request);
            if method != seen.line[0] || path(&target) != path(&seen.line[1]) {
                return Err(format!(
                    "the upstream was asked {:?}, journaled as {method} {target}",
                    seen.line
                ));
            }
            if message_names(seen, &[]) != head_names(&entry.upstream_request, &[]) {
                return Err(format!(
                    "upstream fields {:?} journaled as {:?}",
                    seen.headers, entry.upstream_request
                ));
            }
            if seen.body != request.body || body != request.body {
                return Err(format!(
                    "a body {:?} reached the upstream as {:?}",
                    request.body, seen.body
                ));
            }
        }
    }
    let unanswered = entries.len();
    if unanswered > usize::from(cut) {
        return Err(format!(
            "{unanswered} exchanges in the journal that nobody was answered"
        ));
    }
    Ok(())
}

/// Two bytes of length, the upstream's answer of that length (none: a plain 200), and what the
/// client sends.
pub fn exchange(data: &[u8]) {
    static HARNESS: OnceLock<Mutex<Harness>> = OnceLock::new();
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let Some((length, rest)) = data.split_first_chunk::<2>() else {
        return;
    };
    let (script, sent) = rest.split_at(rest.len().min(u16::from_be_bytes(*length).into()));
    if sent.windows(CANARY.len()).any(|w| w == CANARY.as_bytes()) {
        return;
    }
    let mut harness = lock(HARNESS.get_or_init(|| Mutex::new(Harness::start())));
    *lock(&harness.upstream) = Upstream {
        script: script.to_vec(),
        ..Upstream::default()
    };
    let answer = harness.send(sent);
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    let canary = format!("{CANARY}{count}");
    lock(&harness.upstream).canary = Some(canary.clone());
    let own =
        harness.send(format!("GET {canary} HTTP/1.1\r\nHost: {CANARY_HOST}\r\nConnection: close\r\n\r\n").as_bytes());
    match wire::response(&own, "GET", true) {
        Ok((message, length))
            if message.status() == 200 && message.body == canary.as_bytes() && length == own.len() => {}
        _ => panic!("the next client was answered {:?}", String::from_utf8_lossy(&own)),
    }
    let mut journaled = harness.journaled(&canary);
    let (seen, wrong) = {
        let mut upstream = lock(&harness.upstream);
        (std::mem::take(&mut upstream.seen), upstream.wrong.take())
    };
    assert!(wrong.is_none(), "{}", wrong.unwrap_or_default());
    if count.is_multiple_of(256) {
        harness.forget();
    }
    let (asked, whole) = requests(sent);
    // hyper takes some requests the strict reader does not (RFC 9112 lets it): what they came to is
    // then only checked above
    if !whole {
        return;
    }
    let (answered, cut) = answers(&answer, &asked).unwrap_or_else(|why| panic!("{why}"));
    let honest = script.is_empty();
    // An upstream that fails before its body can cost the client the head too
    let cut = cut || (!honest && answered.len() < asked.len());
    assert!(
        !cut || !honest,
        "an answer cut short: {:?}",
        String::from_utf8_lossy(&answer)
    );
    // An exchange cut off is over a little after its connection
    let started = Instant::now();
    while let Err(why) = compare(&asked, &answered, cut, honest, &seen, &journaled) {
        assert!(started.elapsed() < Duration::from_secs(2), "{why}");
        std::thread::sleep(Duration::from_millis(5));
        harness.tailer.tick().expect("the journal is read");
        journaled.extend(harness.tailer.listener_mut().0.drain(..));
    }
}
