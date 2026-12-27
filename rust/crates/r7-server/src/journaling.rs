//! One exchange's journal, as Java's `StatefulJournal` keeps it: the route's levels resolved by
//! its rules, records held until a level says they are written, headers and query values
//! redacted, bodies capped and checksummed over exactly what the journal kept.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::task::{Context, Poll};

use r7_config::safe_headers::HeaderNameSet;
use r7_core::build::JournalPolicy;
use r7_core::redaction::{self, Fingerprint, QueryNames};
use r7_journal::events::{Checksum, End, IpSource, Level};
use r7_journal::shard::STAGE_SIZE;
use r7_journal::{Journal, Waiting};

use crate::headers::Headers;
use crate::rules::{Outcome, Rule, RuleInput};

/// Each rule that fired: it decided at least one key. Its id, else its path.
pub const RULE_KEY: &str = "gateway.journal.rule";
/// Each rule whose condition could not be decided, and so did not fire.
pub const RULE_ERROR_KEY: &str = "gateway.journal.rule_error";

/// An exchange's attributes, as Java's `FastGatewayAttributes` keeps them: pairs in the order
/// written, a name repeated by `add`, replaced by `set` where it first stood.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attributes(Vec<(String, String)>);

impl Attributes {
    pub fn add(&mut self, name: &str, value: impl Into<String>) {
        self.0.push((name.to_owned(), value.into()));
    }

    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        let value = value.into();
        match self.0.iter().position(|(n, _)| n == name) {
            Some(first) => {
                self.0[first].1 = value;
                let mut i = 0;
                self.0.retain(|(n, _)| {
                    i += 1;
                    i <= first + 1 || n != name
                });
            }
            None => self.add(name, value),
        }
    }

    /// Every value for the name replaced by these, at the end.
    pub fn set_all<I: IntoIterator<Item = String>>(&mut self, name: &str, values: I) {
        self.0.retain(|(n, _)| n != name);
        self.0.extend(values.into_iter().map(|v| (name.to_owned(), v)));
    }

    pub fn first(&self, name: &str) -> Option<&str> {
        self.0.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    pub fn pairs(&self) -> Vec<(&str, &str)> {
        self.pairs_with_room(0)
    }

    /// The pairs, with room for `more` before the list grows.
    pub fn pairs_with_room(&self, more: usize) -> Vec<(&str, &str)> {
        let mut pairs = Vec::with_capacity(self.0.len() + more);
        pairs.extend(self.0.iter().map(|(n, v)| (n.as_str(), v.as_str())));
        pairs
    }
}

/// Text as the journal stores it, one byte per character (ISO-8859-1): an identity value is
/// first turned into its UTF-8 bytes, one character each, as Java's `asJournalText` does.
pub fn journal_text(value: &str) -> String {
    value.bytes().map(char::from).collect()
}

/// What the journal keeps and how it hides the rest: `security` in server.yaml.
pub struct JournalSecurity {
    pub safe_request_headers: HeaderNameSet,
    pub safe_response_headers: HeaderNameSet,
    pub safe_query_parameters: QueryNames,
    pub fingerprint: Fingerprint,
}

/// A route's journal levels and rules, compiled.
pub struct Policy {
    pub request: Level,
    pub response: Level,
    pub request_truncate_at: Option<u64>,
    pub response_truncate_at: Option<u64>,
    pub on_request: Vec<Arc<Rule>>,
    pub on_response: Vec<Arc<Rule>>,
}

/// The rules compiled for one configuration, by declaration: every route that inherits a rule
/// has the same one, with one count of its failures and one warning.
#[derive(Default)]
pub struct Rules(HashMap<*const r7_core::build::JournalRule, Arc<Rule>>);

impl Rules {
    fn compiled(&mut self, declared: &[Arc<r7_core::build::JournalRule>]) -> Result<Vec<Arc<Rule>>, String> {
        declared
            .iter()
            .map(|rule| match self.0.entry(Arc::as_ptr(rule)) {
                Entry::Occupied(known) => Ok(known.get().clone()),
                Entry::Vacant(new) => Ok(new.insert(Arc::new(Rule::build(rule)?)).clone()),
            })
            .collect()
    }
}

impl Policy {
    /// `rules`: those compiled so far for this configuration, which outlives the build.
    pub fn build(policy: &JournalPolicy, rules: &mut Rules) -> Result<Policy, String> {
        Ok(Policy {
            request: crate::rules::level(policy.request),
            response: crate::rules::level(policy.response),
            request_truncate_at: policy.request_truncate_at,
            response_truncate_at: policy.response_truncate_at,
            on_request: rules.compiled(&policy.on_request)?,
            on_response: rules.compiled(&policy.on_response)?,
        })
    }

    /// Whether anything could be journaled: a level above NONE, the policy's own or a rule's.
    pub fn may_journal(&self) -> bool {
        let raises = |level: Option<Level>| level.is_some_and(|l| l != Level::None);
        raises(Some(self.request))
            || raises(Some(self.response))
            || self
                .on_request
                .iter()
                .chain(&self.on_response)
                .any(|rule| raises(rule.request) || raises(rule.response))
    }
}

/// Headers as written: bytes, values redacted.
type Written = Vec<(Vec<u8>, Vec<u8>)>;

/// Text as R7fJournal copies it: the low byte of each UTF-16 unit.
fn bytes(text: &str) -> Vec<u8> {
    if text.is_ascii() {
        return text.as_bytes().to_vec();
    }
    text.encode_utf16().map(|unit| unit as u8).collect()
}

const REQUEST_LEVEL: u8 = 1;
const RESPONSE_LEVEL: u8 = 2;
const REQUEST_CAP: u8 = 4;
const RESPONSE_CAP: u8 = 8;
const ALL_KEYS: u8 = 15;

pub struct ExchangeJournal {
    journal: Arc<Journal>,
    policy: Arc<Policy>,
    security: Arc<JournalSecurity>,
    request_id: String,
    request_level: Level,
    response_level: Level,
    request_truncate_at: Option<u64>,
    response_truncate_at: Option<u64>,
    request_body_journaled: u64,
    response_body_journaled: u64,
    request_body_truncated: bool,
    response_body_truncated: bool,
    /// Created on the first body bytes journaled: none means nothing was, which a checksum of
    /// nothing could not say.
    request_crc: Option<u32>,
    response_crc: Option<u32>,
    client_request: Option<(Vec<u8>, Headers, Vec<u8>, IpSource)>,
    upstream_request: Option<(Vec<u8>, Headers)>,
    upstream_response: Option<(u16, Vec<u8>, Headers, bool)>,
    client_response: Option<(u16, Vec<u8>, Headers)>,
    client_request_flushed: bool,
    upstream_request_flushed: bool,
    upstream_response_flushed: bool,
    client_response_flushed: bool,
    /// The sets written for the client request and the upstream response: what the forwarded
    /// request and the returned response are written as differences from.
    client_request_base: Option<Written>,
    upstream_response_base: Option<Written>,
    /// One exchange's fingerprints by value: a header that passed the filters unchanged is
    /// fingerprinted once, not once per record.
    fingerprints: Vec<(String, String)>,
    bytes_written: usize,
    write_failed: bool,
}

impl ExchangeJournal {
    pub fn new(journal: Arc<Journal>, policy: Arc<Policy>, security: Arc<JournalSecurity>, request_id: &str) -> Self {
        ExchangeJournal {
            journal,
            security,
            request_id: request_id.to_owned(),
            request_level: policy.request,
            response_level: policy.response,
            request_truncate_at: policy.request_truncate_at,
            response_truncate_at: policy.response_truncate_at,
            policy,
            request_body_journaled: 0,
            response_body_journaled: 0,
            request_body_truncated: false,
            response_body_truncated: false,
            request_crc: None,
            response_crc: None,
            client_request: None,
            upstream_request: None,
            upstream_response: None,
            client_response: None,
            client_request_flushed: false,
            upstream_request_flushed: false,
            upstream_response_flushed: false,
            client_response_flushed: false,
            client_request_base: None,
            upstream_response_base: None,
            fingerprints: Vec::new(),
            bytes_written: 0,
            write_failed: false,
        }
    }

    pub fn request_level(&self) -> Level {
        self.request_level
    }

    pub fn response_level(&self) -> Level {
        self.response_level
    }

    /// Whether the exchange gets an end record: on the levels its records are written at, so
    /// an end record never stands alone.
    pub fn is_at_least_metadata(&self) -> bool {
        self.request_level != Level::None || self.response_level != Level::None
    }

    /// Whether what is to be journaled of this exchange can be: false once its shard has
    /// stopped. Below FULL nothing is written until the response has gone out, too late to
    /// refuse anything, so the pipeline asks first.
    pub fn can_record(&self) -> bool {
        !self.is_at_least_metadata() || self.journal.shard(&self.request_id).failure().is_none()
    }

    /// Ready when this exchange may go on: when nothing of it is journaled, or when the journal
    /// keeps up with what it is given.
    pub fn poll_ready(&self, cx: &mut Context<'_>, waiting: &mut Waiting) -> Poll<()> {
        if self.is_at_least_metadata() {
            self.journal.shard(&self.request_id).poll_ready(cx, waiting)
        } else {
            Poll::Ready(())
        }
    }

    /// How much of a body to journal before asking [`Self::poll_ready`] again: a stage of the
    /// journal's, or any amount when bodies are not journaled.
    pub fn body_piece(&self, level: Level) -> usize {
        if level == Level::Full { STAGE_SIZE } else { usize::MAX }
    }

    /// Whether an entry of this exchange was refused.
    pub fn write_failed(&self) -> bool {
        self.write_failed
    }

    pub fn bytes_written(&self) -> usize {
        self.bytes_written
    }

    /// Applies `on_request` over the base levels, once the route is chosen.
    pub fn on_request(&mut self, input: &RuleInput<'_>, attributes: &mut Attributes) {
        let policy = Arc::clone(&self.policy);
        self.apply(&policy.on_request, input, attributes);
    }

    /// Applies `on_response` over what `on_request` resolved, once the response head is final.
    pub fn on_response(&mut self, input: &RuleInput<'_>, attributes: &mut Attributes) {
        let policy = Arc::clone(&self.policy);
        self.apply(&policy.on_response, input, attributes);
    }

    /// Per key, the first matching rule naming it wins; evaluation stops once every key is
    /// decided.
    fn apply(&mut self, rules: &[Arc<Rule>], input: &RuleInput<'_>, attributes: &mut Attributes) {
        let mut decided = 0u8;
        for rule in rules {
            let decides = keys_of(rule) & !decided;
            if decides == 0 {
                continue;
            }
            match rule.evaluate(input) {
                Outcome::Matched => {}
                Outcome::Failed => {
                    attributes.add(RULE_ERROR_KEY, rule.label.clone());
                    continue;
                }
                Outcome::NotMatched => continue,
            }
            if decides & REQUEST_LEVEL != 0 {
                self.request_level = rule.request.expect("a key it decides");
            }
            if decides & RESPONSE_LEVEL != 0 {
                self.response_level = rule.response.expect("a key it decides");
            }
            if decides & REQUEST_CAP != 0 {
                self.request_truncate_at = rule.request_truncate_at;
            }
            if decides & RESPONSE_CAP != 0 {
                self.response_truncate_at = rule.response_truncate_at;
            }
            decided |= decides;
            attributes.add(RULE_KEY, rule.label.clone());
            if decided == ALL_KEYS {
                return;
            }
        }
    }

    pub fn client_request(
        &mut self,
        line: impl Into<Vec<u8>>,
        headers: &Headers,
        client_ip: impl Into<Vec<u8>>,
        source: IpSource,
    ) {
        let line = self.redact_line(line.into());
        self.client_request = Some((line, headers.clone(), client_ip.into(), source));
        if self.request_level == Level::Full {
            self.flush_request();
        }
    }

    pub fn upstream_request(&mut self, line: impl Into<Vec<u8>>, headers: &Headers) {
        let line = self.redact_line(line.into());
        self.upstream_request = Some((line, headers.clone()));
        if self.request_level == Level::Full {
            self.flush_request();
        }
    }

    pub fn upstream_response(&mut self, status: u16, line: impl Into<Vec<u8>>, headers: &Headers, relayed: bool) {
        self.upstream_response = Some((status, line.into(), headers.clone(), relayed));
        self.flush_request();
        self.flush_response();
    }

    pub fn client_response(&mut self, status: u16, line: impl Into<Vec<u8>>, headers: &Headers) {
        self.client_response = Some((status, line.into(), headers.clone()));
        self.flush_response();
    }

    /// Journals the part of this request body piece the cap keeps, after anchoring the request:
    /// a body entry a reader cannot attach to a request is discarded as an orphan. False when
    /// the journal refused it.
    pub fn request_body(&mut self, data: &[u8]) -> bool {
        if self.request_level != Level::Full {
            return true;
        }
        self.flush_request();
        let (kept, truncated) = capped(data, self.request_truncate_at, self.request_body_journaled);
        self.request_body_truncated |= truncated;
        if kept.is_empty() {
            return !self.write_failed;
        }
        self.request_crc = Some(crc32c::crc32c_append(self.request_crc.unwrap_or(0), kept));
        self.request_body_journaled += kept.len() as u64;
        let written = self.journal.request_body(&self.request_id, kept);
        self.count(written);
        !self.write_failed
    }

    /// As [`Self::request_body`], for the response body.
    pub fn response_body(&mut self, data: &[u8]) -> bool {
        if self.response_level != Level::Full {
            return true;
        }
        self.flush_request();
        let (kept, truncated) = capped(data, self.response_truncate_at, self.response_body_journaled);
        self.response_body_truncated |= truncated;
        if kept.is_empty() {
            return !self.write_failed;
        }
        self.response_crc = Some(crc32c::crc32c_append(self.response_crc.unwrap_or(0), kept));
        self.response_body_journaled += kept.len() as u64;
        let written = self.journal.response_body(&self.request_id, kept);
        self.count(written);
        !self.write_failed
    }

    /// Writes whatever is still held, then the end record, with the checksums and truncation
    /// flags of what this journal kept: only it knows which body bytes those were.
    pub fn end_exchange(&mut self, mut end: End<'_>) {
        self.flush_request();
        self.flush_response();
        end.request_checksum = self.request_crc.map_or(Checksum::NotRecorded, Checksum::Recorded);
        end.response_checksum = self.response_crc.map_or(Checksum::NotRecorded, Checksum::Recorded);
        end.request_body_truncated = self.request_body_truncated;
        end.response_body_truncated = self.response_body_truncated;
        let written = self.journal.end_exchange(&self.request_id, &end);
        self.count(written);
    }

    fn count(&mut self, written: Result<usize, r7_journal::JournalError>) {
        match written {
            Ok(n) => self.bytes_written += n,
            // The journal's failure is the gateway's to report (it stops the shard and shows on
            // health); the exchange goes on, and says so once
            Err(e) if !self.write_failed => {
                self.write_failed = true;
                eprintln!("ERROR journal entry for {} not written: {e}", self.request_id);
            }
            Err(_) => {}
        }
    }

    fn flush_request(&mut self) {
        if self.client_request_flushed && self.upstream_request_flushed {
            return;
        }
        let level = match (self.request_level, self.response_level) {
            (Level::None, Level::None) => return,
            // The response is journaled: its request is anchored, at least as metadata
            (Level::None, _) => Level::Metadata,
            (level, _) => level,
        };
        if !self.client_request_flushed
            && let Some((line, headers, ip, source)) = self.client_request.take()
        {
            let written = self.redacted(level, &headers, Direction::Request);
            let result = self
                .journal
                .client_request(level, &self.request_id, &line, &written, &ip, source);
            self.client_request_base = Some(written);
            self.client_request_flushed = true;
            self.count(result);
        }
        if !self.upstream_request_flushed
            && let Some((line, headers)) = self.upstream_request.take()
        {
            let written = self.redacted(level, &headers, Direction::Request);
            let result = self.journal.upstream_request(
                level,
                &self.request_id,
                &line,
                &written,
                self.client_request_base.as_ref(),
            );
            self.upstream_request_flushed = true;
            self.count(result);
        }
    }

    fn flush_response(&mut self) {
        let level = self.response_level;
        if level == Level::None {
            return;
        }
        if !self.upstream_response_flushed
            && let Some((status, line, headers, relayed)) = self.upstream_response.take()
        {
            let written = self.redacted(level, &headers, Direction::Response);
            let result = self
                .journal
                .upstream_response(level, &self.request_id, status, &line, &written, relayed);
            self.upstream_response_base = Some(written);
            self.upstream_response_flushed = true;
            self.count(result);
        }
        if !self.client_response_flushed
            && let Some((status, line, headers)) = self.client_response.take()
        {
            let written = self.redacted(level, &headers, Direction::Response);
            let result = self.journal.client_response(
                level,
                &self.request_id,
                status,
                &line,
                &written,
                self.upstream_response_base.as_ref(),
            );
            self.client_response_flushed = true;
            self.count(result);
        }
    }

    /// The set as written at this level: none at METADATA, every value not on the safe list
    /// fingerprinted otherwise.
    fn redacted(&mut self, level: Level, headers: &Headers, direction: Direction) -> Written {
        if level == Level::Metadata {
            return Vec::new();
        }
        let security = Arc::clone(&self.security);
        let safe = match direction {
            Direction::Request => &security.safe_request_headers,
            Direction::Response => &security.safe_response_headers,
        };
        headers
            .iter()
            .map(|(name, value)| {
                let kept = if safe.contains(name) {
                    bytes(value)
                } else {
                    bytes(&self.fingerprint(value))
                };
                (bytes(name), kept)
            })
            .collect()
    }

    fn fingerprint(&mut self, value: &str) -> String {
        if let Some((_, fp)) = self.fingerprints.iter().find(|(v, _)| v == value) {
            return fp.clone();
        }
        let fp = self.security.fingerprint.of_text(value);
        if self.fingerprints.len() < 32 {
            self.fingerprints.push((value.to_owned(), fp.clone()));
        }
        fp
    }

    /// The request line with its query redacted, at every level: the start line is in every
    /// record.
    /// The line as journaled: itself, unless a query value in it is to be fingerprinted.
    fn redact_line(&self, line: Vec<u8>) -> Vec<u8> {
        let redacted = match redaction::redact_request_line(
            &line,
            &self.security.safe_query_parameters,
            &self.security.fingerprint,
        ) {
            std::borrow::Cow::Owned(redacted) => Some(redacted),
            std::borrow::Cow::Borrowed(_) => None,
        };
        redacted.unwrap_or(line)
    }
}

enum Direction {
    Request,
    Response,
}

fn keys_of(rule: &Rule) -> u8 {
    let mut keys = 0;
    if rule.request.is_some() {
        keys |= REQUEST_LEVEL;
    }
    if rule.response.is_some() {
        keys |= RESPONSE_LEVEL;
    }
    if rule.request_truncate_at.is_some() {
        keys |= REQUEST_CAP;
    }
    if rule.response_truncate_at.is_some() {
        keys |= RESPONSE_CAP;
    }
    keys
}

/// The part of a body piece the journal keeps under a cap, and whether a byte was dropped.
/// A body exactly at the cap was journaled whole.
fn capped(data: &[u8], truncate_at: Option<u64>, journaled: u64) -> (&[u8], bool) {
    let Some(cap) = truncate_at else { return (data, false) };
    if journaled + data.len() as u64 <= cap {
        return (data, false);
    }
    let room = cap.saturating_sub(journaled) as usize;
    (&data[..room], !data.is_empty())
}
