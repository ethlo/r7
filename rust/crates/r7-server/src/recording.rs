//! Wires an exchange to the journal: opens it at startup, tees bodies as they pass, and writes
//! the exchange's records and its end when the response is over, as Java's
//! `GatewayPipeline.completeJournal` does.

use std::cell::Cell;
use std::net::IpAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use r7_config::server::{Environment, ServerConfig};
use r7_core::predicates::UnroutedReason;
use r7_core::redaction::{Fingerprint, QueryNames};
use r7_journal::events::{Checksum, End, IpSource};
use r7_journal::{Journal, JournalConfig, Waiting, recovery};

use crate::headers::Headers;
use crate::journaling::{Attributes, ExchangeJournal, JournalSecurity, Policy, journal_text};
use crate::matching::RequestView;
use crate::remote;
use crate::retention::Retention;
use crate::rules::{ResponseView, RuleInput};

pub const UNROUTED_REASON_KEY: &str = "gateway.unrouted.reason";
pub const FALLBACK_KEY: &str = "gateway.fallback.id";
const ROUTE_ID_KEY: &str = "gateway.route.id";
const ROUTE_GROUP_KEY: &str = "gateway.route.group";
const UPSTREAM_TARGET_KEY: &str = "gateway.target";
const SHORT_CIRCUIT_FILTER_KEY: &str = "gateway.shortcircuit.name";
const IDENTITY_SCHEME_KEY: &str = "gateway.identity.scheme";
const IDENTITY_ISSUER_KEY: &str = "gateway.identity.issuer";
const IDENTITY_SUBJECT_KEY: &str = "gateway.identity.subject";
const IDENTITY_USERNAME_KEY: &str = "gateway.identity.username";

/// The gateway's journal and what it hides: opened once, from `storage` in server.yaml, and
/// shared by every generation of routes.
pub struct Journaling {
    pub journal: Arc<Journal>,
    pub security: Arc<JournalSecurity>,
    /// What keeps the journal from filling the disk.
    pub retention: Arc<Retention>,
    /// Holds the directory for as long as this lives, or the process.
    _lock: Lock,
}

/// The file in the journal's directory that the Java and the Rust gateway both lock.
const LOCK_FILE: &str = "gateway.lock";

/// The journal's directory, held for this process alone. The file's lock is let go first, while the
/// directory's still keeps another journal of this process out: that one's lock on the file would
/// go with it.
struct Lock {
    _file: std::fs::File,
    _directory: std::fs::File,
}

/// Takes the journal's directory for this process alone: recovery would seal or delete the
/// segments another gateway is writing.
///
/// Two locks, as each misses something. The one on the directory tells two journals of one
/// process apart, but Java can only lock a file. The one on the file, of the kind Java takes, is
/// the process's: a second one here would be granted, and closing it would release the first. So
/// the directory comes first.
fn lock(dir: &std::path::Path) -> Result<Lock, String> {
    use rustix::fs::{FlockOperation, fcntl_lock, flock};
    let failed = |e: std::io::Error| format!("cannot open the journal in {}: {e}", dir.display());
    let directory = std::fs::File::open(dir).map_err(failed)?;
    held(dir, flock(&directory, FlockOperation::NonBlockingLockExclusive))?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o640)
        .open(dir.join(LOCK_FILE))
        .map_err(failed)?;
    held(dir, fcntl_lock(&file, FlockOperation::NonBlockingLockExclusive))?;
    Ok(Lock {
        _file: file,
        _directory: directory,
    })
}

fn held(dir: &std::path::Path, locked: rustix::io::Result<()>) -> Result<(), String> {
    use rustix::io::Errno;
    match locked {
        Ok(()) => Ok(()),
        Err(Errno::WOULDBLOCK | Errno::ACCESS) => Err(format!(
            "another gateway is using the journal in {}: give each its own storage.work_dir",
            dir.display()
        )),
        // A file system without locks, as some network ones are
        Err(e) => {
            tracing::error!(
                "the journal in {} cannot be locked ({e}): make sure no other gateway uses it",
                dir.display()
            );
            Ok(())
        }
    }
}

impl Journaling {
    /// Recovers what an earlier run left unsealed in the work directory, deletes what is due, then
    /// opens the shards.
    pub fn open(config: &ServerConfig, env: Environment<'_>) -> Result<Arc<Journaling>, String> {
        let storage = config.storage();
        let dir = PathBuf::from(storage.work_dir(env));
        let failed = |what: &str, e: std::io::Error| format!("cannot {what} the journal in {}: {e}", dir.display());
        r7_journal::segment::create_directories(&dir).map_err(|e| failed("create", e))?;
        let lock = lock(&dir)?;
        for event in recovery::recover(&dir).map_err(|e| failed("recover", e))? {
            match event {
                recovery::Event::Recovered {
                    segment,
                    records,
                    discarded_bytes,
                    ..
                } => tracing::info!(
                    "recovered journal segment {segment}: {records} entries, {discarded_bytes} bytes discarded"
                ),
                recovery::Event::Integrity { segment, event } => {
                    tracing::error!("journal segment {segment} is damaged: {event:?}");
                }
                recovery::Event::CameBackEmpty { segment } => tracing::error!(
                    "journal segment {segment} came back empty, as after a power loss: what was journaled in it is lost"
                ),
                // Reported where it happened
                recovery::Event::Quarantined { .. } => {}
            }
        }
        let retention = Retention::new(&storage, env);
        retention.before_open();
        let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let journal = Journal::open(&JournalConfig {
            dir: dir.clone(),
            shard_count: u32::try_from(storage.shard_count(cpus)).unwrap_or(1),
            segment_size: storage.shard_size(),
            pre_fault: storage.pre_fault(),
            compression_level: storage.journal_compression_level(),
        })
        .map_err(|e| failed("open", e))?;
        let security = storage.journal_security();
        let key = security
            .fingerprint_key(env)
            .ok_or("storage.journal_security.fingerprint_key is required")?;
        Ok(Arc::new(Journaling {
            _lock: lock,
            journal: Arc::new(journal),
            retention: Arc::new(retention),
            security: Arc::new(JournalSecurity {
                safe_request_headers: security.safe_request_headers(),
                safe_response_headers: security.safe_response_headers(),
                safe_query_parameters: QueryNames::new(
                    security.safe_query_parameters.iter().flatten().flatten().cloned(),
                    !security.safe_query_parameters_case_sensitive(),
                ),
                fingerprint: Fingerprint::new(&key),
            }),
        }))
    }
}

/// Who an authentication filter accepted.
#[derive(Debug, Clone)]
pub struct Identity {
    pub scheme: &'static str,
    pub issuer: Option<String>,
    pub subject: String,
    pub username: Option<String>,
}

struct State {
    journal: ExchangeJournal,
    request_body_bytes: u64,
    response_body_bytes: u64,
    recorded: bool,
    ended: bool,
}

/// An exchange's journal, shared by whatever sees a part of the exchange: the pipeline, the
/// request body on its way upstream, and the response body on its way to the client.
#[derive(Clone)]
pub struct Recorder(Arc<Mutex<State>>);

impl Recorder {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Ready when the journal can take more of this exchange: waited for before its request is
    /// recorded and before each piece of a body is read, so that a slow disk holds back the
    /// exchanges it is to record and not the thread they are served on.
    pub fn poll_ready(&self, cx: &mut Context<'_>, waiting: &mut Waiting) -> Poll<()> {
        self.state().journal.poll_ready(cx, waiting)
    }

    /// Takes from `body` as much of the request body as may be journaled at once.
    pub fn next_of_request(&self, body: &mut Bytes) -> Bytes {
        let state = self.state();
        let piece = state.journal.body_piece(state.journal.request_level());
        body.split_to(piece.min(body.len()))
    }

    /// As [`Self::next_of_request`], for the response body.
    pub fn next_of_response(&self, body: &mut Bytes) -> Bytes {
        let state = self.state();
        let piece = state.journal.body_piece(state.journal.response_level());
        body.split_to(piece.min(body.len()))
    }

    /// How much the exchange has added to the journal.
    pub fn bytes_written(&self) -> u64 {
        self.state().journal.bytes_written() as u64
    }

    /// Counts a piece of the request body.
    pub fn count_request_body(&self, length: usize) {
        self.state().request_body_bytes += length as u64;
    }

    /// Journals a piece of the request body; false when it could not be.
    pub fn request_body(&self, data: &[u8]) -> bool {
        let mut state = self.state();
        // The upstream may answer, and the exchange end, before the client's body does
        state.ended || state.journal.request_body(data)
    }

    /// Counts and journals a piece of the response body; false when it could not be journaled.
    pub fn response_body(&self, data: &[u8]) -> bool {
        let mut state = self.state();
        state.response_body_bytes += data.len() as u64;
        state.journal.response_body(data)
    }
}

/// What the pipeline gathers about a journaled exchange while it runs.
pub struct Recording {
    pub recorder: Recorder,
    /// The client's request line, until the request is on record
    asked: Option<Vec<u8>>,
    pub attributes: Attributes,
    /// The exchange's journal draw: `NaN` until a `Sample` asks
    draw: f64,
    pub unrouted: Option<UnroutedReason>,
    route_id: String,
    route_group: Option<String>,
    /// The filter that answered in the upstream's place
    pub short_circuit: Option<&'static str>,
    /// Every target the relay tried, in order
    pub targets: Vec<String>,
    /// The request head as last written to a target
    pub sent: Option<(Vec<u8>, Headers)>,
    /// The upstream's response head, and whether it is what the client was sent
    pub upstream: Option<(u16, Headers, bool)>,
}

impl Recording {
    pub fn new(
        journaling: &Journaling,
        policy: &Arc<Policy>,
        request_id: &str,
        route: (&str, Option<&str>),
        unrouted: Option<UnroutedReason>,
        request_line: Vec<u8>,
    ) -> Recording {
        let journal = ExchangeJournal::new(
            journaling.journal.clone(),
            policy.clone(),
            journaling.security.clone(),
            request_id,
        );
        Recording {
            recorder: Recorder(Arc::new(Mutex::new(State {
                journal,
                request_body_bytes: 0,
                response_body_bytes: 0,
                recorded: false,
                ended: false,
            }))),
            asked: Some(request_line),
            attributes: Attributes::default(),
            draw: f64::NAN,
            unrouted,
            route_id: route.0.to_owned(),
            route_group: route.1.map(str::to_owned),
            short_circuit: None,
            targets: Vec::new(),
            sent: None,
            upstream: None,
        }
    }

    /// Applies a stage's rules to the request as the client sent it and the responses there
    /// are; false when the exchange is to be journaled and its shard has stopped.
    pub fn apply_rules(&mut self, stage: Stage, request: RequestView<'_>, client: Option<ResponseView<'_>>) -> bool {
        let draw = Cell::new(self.draw);
        let input = RuleInput {
            request,
            upstream: self.upstream.as_ref().map(|(status, headers, _)| ResponseView {
                status: *status,
                headers,
            }),
            client,
            unrouted: self.unrouted,
            draw: &draw,
        };
        let mut state = self.recorder.state();
        match stage {
            Stage::Request => state.journal.on_request(&input, &mut self.attributes),
            Stage::Response => state.journal.on_response(&input, &mut self.attributes),
        }
        self.draw = draw.get();
        state.journal.can_record()
    }

    /// Records the request as the client sent it, the first time it is called; false when it had
    /// to be written and was not.
    pub fn client_request(&mut self, headers: &Headers, remote: Option<&remote::RemoteInfo>) -> bool {
        let Some(line) = self.asked.take() else {
            return true;
        };
        let address = match remote.and_then(|r| r.address) {
            Some(IpAddr::V4(ip)) => ip.octets().to_vec(),
            Some(IpAddr::V6(ip)) => ip.octets().to_vec(),
            None => Vec::new(),
        };
        let source = match remote.map(|r| r.source) {
            Some(remote::IpSource::Socket) => IpSource::Socket,
            Some(remote::IpSource::XForwardedFor) => IpSource::XForwardedFor,
            Some(remote::IpSource::XRealIp) => IpSource::XRealIp,
            Some(remote::IpSource::Unknown) | None => IpSource::Unknown,
        };
        let mut state = self.recorder.state();
        state.journal.client_request(line, headers, address, source);
        !state.journal.write_failed() && state.journal.can_record()
    }
}

/// Which rules to apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Request,
    Response,
}

/// The rest of what an exchange's records say, known once its response head is final.
pub struct Facts {
    pub identity: Option<Identity>,
    /// The request as the pipeline had it, for one that never got as far as a target; `None`
    /// for an exchange that was not proxied
    pub unsent: Option<(Vec<u8>, Headers)>,
    /// The version of the request, which its answer is in as well
    pub protocol: &'static str,
    pub status: u16,
    pub response: Headers,
    pub started: Instant,
    pub proxy_started: Option<Instant>,
    pub upstream_head: Option<Instant>,
    pub request_header_bytes: u64,
}

/// An exchange whose response head is final: what is left is its body, and then the records.
pub struct Finished {
    recording: Recording,
    facts: Facts,
    upgraded: bool,
}

/// `{PROTOCOL} {CODE} {REASON}`.
fn response_line(protocol: &str, status: u16) -> Vec<u8> {
    let reason = crate::status::reason(status);
    // The code's digits, written from the last
    let (mut digits, mut at, mut rest) = ([0u8; 5], 5, status);
    loop {
        at -= 1;
        digits[at] = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    let mut line = Vec::with_capacity(protocol.len() + 1 + (5 - at) + 1 + reason.len());
    line.extend_from_slice(protocol.as_bytes());
    line.push(b' ');
    line.extend_from_slice(&digits[at..]);
    line.push(b' ');
    line.extend_from_slice(reason.as_bytes());
    line
}

/// A response head's size on the wire, as Java counts it.
pub fn head_bytes(headers: &Headers) -> u64 {
    "HTTP/1.1".len() as u64 + 1 + 3 + 2 + headers.field_units() as u64 + 2
}

impl Finished {
    pub fn new(recording: Recording, facts: Facts, upgraded: bool) -> Finished {
        Finished {
            recording,
            facts,
            upgraded,
        }
    }

    pub fn recorder(&self) -> &Recorder {
        &self.recording.recorder
    }

    /// The exchange is over, unless it became a tunnel: `upstream_ended` says the upstream's
    /// response was read to its end.
    pub fn complete(&self, upstream_ended: bool) {
        let mut state = self.recording.recorder.state();
        self.record(&mut state);
        if !self.upgraded {
            self.end(&mut state, upstream_ended);
        }
    }

    /// A tunnel closed, having carried this much each way.
    pub fn tunnel_closed(&self, from_client: u64, to_client: u64) {
        let mut state = self.recording.recorder.state();
        self.record(&mut state);
        state.request_body_bytes += from_client;
        state.response_body_bytes += to_client;
        self.end(&mut state, false);
    }

    fn record(&self, state: &mut State) {
        if std::mem::replace(&mut state.recorded, true) {
            return;
        }
        let (recording, facts) = (&self.recording, &self.facts);
        if let Some((line, headers)) = recording.sent.as_ref().or(facts.unsent.as_ref()) {
            state.journal.upstream_request(line.as_slice(), headers);
            if let Some((status, headers, relayed)) = &recording.upstream {
                state
                    .journal
                    .upstream_response(*status, response_line("HTTP/1.1", *status), headers, *relayed);
            }
        }
        state.journal.client_response(
            facts.status,
            response_line(facts.protocol, facts.status),
            &facts.response,
        );
    }

    fn end(&self, state: &mut State, upstream_ended: bool) {
        if std::mem::replace(&mut state.ended, true) || !state.journal.is_at_least_metadata() {
            return;
        }
        let facts = &self.facts;
        // Every time but the end is a monotonic reading, converted against this one moment: a
        // wall-clock step during the exchange cannot reorder them or bend a duration
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
        let now = Instant::now();
        let at = |moment: Option<Instant>| {
            moment.map_or(-1, |m| {
                wall - i64::try_from(now.saturating_duration_since(m).as_nanos()).unwrap_or(0)
            })
        };
        let identity = self.facts.identity.as_ref().map(IdentityText::of);
        let attributes = self.attributes(identity.as_ref());
        state.journal.end_exchange(End {
            client_start: at(Some(facts.started)),
            client_end: wall,
            status: facts.status,
            request_header_bytes: facts.request_header_bytes as i64,
            request_body_bytes: state.request_body_bytes as i64,
            response_header_bytes: head_bytes(&facts.response) as i64,
            response_body_bytes: state.response_body_bytes as i64,
            proxy_start: at(facts.proxy_started),
            proxy_first_byte_received: at(facts.upstream_head),
            proxy_end: if upstream_ended { wall } else { -1 },
            request_checksum: Checksum::NotRecorded,
            response_checksum: Checksum::NotRecorded,
            request_body_truncated: false,
            response_body_truncated: false,
            attributes: &attributes,
        });
    }

    /// `GatewayPipeline.tagExchangeAttributes`: the exchange's attributes and the gateway's
    /// own, borrowed where they are kept rather than copied.
    fn attributes<'a>(&'a self, identity: Option<&'a IdentityText>) -> Vec<(&'a str, &'a str)> {
        let recording = &self.recording;
        let mut attributes = recording.attributes.pairs_with_room(4);
        attributes.push((ROUTE_ID_KEY, recording.route_id.as_str()));
        if let Some(group) = &recording.route_group {
            attributes.push((ROUTE_GROUP_KEY, group.as_str()));
        }
        if let Some(name) = recording.short_circuit {
            attributes.push((SHORT_CIRCUIT_FILTER_KEY, name));
        }
        // In plain text: who made the request is what an audit record exists to answer
        if let Some(identity) = identity {
            set_pair(&mut attributes, IDENTITY_SCHEME_KEY, identity.scheme);
            if let Some(issuer) = &identity.issuer {
                set_pair(&mut attributes, IDENTITY_ISSUER_KEY, issuer);
            }
            set_pair(&mut attributes, IDENTITY_SUBJECT_KEY, &identity.subject);
            if let Some(username) = &identity.username {
                set_pair(&mut attributes, IDENTITY_USERNAME_KEY, username);
            }
        }
        match recording.targets.as_slice() {
            [] => {}
            [one] => set_pair(&mut attributes, UPSTREAM_TARGET_KEY, one),
            many => {
                attributes.retain(|(name, _)| *name != UPSTREAM_TARGET_KEY);
                attributes.extend(many.iter().map(|target| (UPSTREAM_TARGET_KEY, target.as_str())));
            }
        }
        attributes
    }
}

/// `Attributes::set` on borrowed pairs: the first pair of `name` takes `value` where it
/// stands and later ones go; a new name goes last.
fn set_pair<'a>(pairs: &mut Vec<(&'a str, &'a str)>, name: &'a str, value: &'a str) {
    match pairs.iter().position(|(n, _)| *n == name) {
        Some(first) => {
            pairs[first].1 = value;
            let mut i = 0;
            pairs.retain(|(n, _)| {
                i += 1;
                i <= first + 1 || *n != name
            });
        }
        None => pairs.push((name, value)),
    }
}

/// An identity's values as the journal writes them (`journal_text`).
struct IdentityText {
    scheme: &'static str,
    issuer: Option<String>,
    subject: String,
    username: Option<String>,
}

impl IdentityText {
    fn of(identity: &Identity) -> IdentityText {
        IdentityText {
            scheme: identity.scheme,
            issuer: identity.issuer.as_deref().map(journal_text),
            subject: journal_text(&identity.subject),
            username: identity.username.as_deref().map(journal_text),
        }
    }
}

/// Ends the record of a tunnelled exchange when the tunnel is over, however it ended.
pub struct Tunnelled {
    pub finished: Arc<Finished>,
    pub from_client: std::sync::atomic::AtomicU64,
    pub to_client: std::sync::atomic::AtomicU64,
}

impl Tunnelled {
    pub fn new(finished: Arc<Finished>) -> Tunnelled {
        Tunnelled {
            finished,
            from_client: Default::default(),
            to_client: Default::default(),
        }
    }
}

impl Drop for Tunnelled {
    fn drop(&mut self) {
        self.finished
            .tunnel_closed(*self.from_client.get_mut(), *self.to_client.get_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_response_line_is_protocol_code_and_reason() {
        for status in [200, 404, 101, 599, 999, 7, 65535] {
            let expected = format!("HTTP/1.1 {status} {}", crate::status::reason(status));
            assert_eq!(response_line("HTTP/1.1", status), expected.into_bytes());
        }
    }
}
