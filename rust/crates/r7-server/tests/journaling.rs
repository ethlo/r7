//! One exchange's journal, as Java's StatefulJournal keeps it: what is written, when, at which
//! level, and what is redacted, capped and checksummed.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Arc;

use r7_config::safe_headers::HeaderNameSet;
use r7_core::build::JournalRule as BuiltRule;
use r7_core::predicates::{Condition, Leg, Predicate, UnroutedReason};
use r7_core::redaction::{Fingerprint, QueryNames};
use r7_core::routes::JournalLevel;
use r7_journal::events::{End, IpSource, Level};
use r7_journal::{Journal, JournalConfig};
use r7_journal_fbs as fbs;
use r7_server::headers::Headers;
use r7_server::journaling::{Attributes, ExchangeJournal, JournalSecurity, Policy, RULE_KEY};
use r7_server::matching::RequestView;
use r7_server::params::Query;
use r7_server::rules::{ResponseView, RuleInput};

const ID: &str = "0190f3a1Bc9XkLmN";
const KEY: &str = "compat-fingerprint-key-of-at-least-32-characters";

struct Setup {
    dir: PathBuf,
    journal: Arc<Journal>,
    security: Arc<JournalSecurity>,
}

fn setup(name: &str) -> Setup {
    let dir = std::env::temp_dir().join(format!("r7-journaling-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("created");
    let journal = Journal::open(&JournalConfig {
        dir: dir.clone(),
        shard_count: 1,
        segment_size: 1 << 20,
        pre_fault: false,
        compression_level: 0,
    })
    .expect("opened");
    let security = JournalSecurity {
        safe_request_headers: HeaderNameSet::resolve(&["Accept", "Host"], [], []),
        safe_response_headers: HeaderNameSet::resolve(&["Content-Type"], [], []),
        safe_query_parameters: QueryNames::new(["page".to_owned()], true),
        fingerprint: Fingerprint::new(KEY),
    };
    Setup {
        dir,
        journal: Arc::new(journal),
        security: Arc::new(security),
    }
}

impl Setup {
    fn exchange(&self, policy: Policy) -> ExchangeJournal {
        ExchangeJournal::new(self.journal.clone(), Arc::new(policy), self.security.clone(), ID)
    }

    /// Every event written, in order, with its raw payload.
    fn events(self) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.journal.close().expect("closed");
        let mut out = Vec::new();
        for segment in r7_journal::sealed_segments(&self.dir).expect("listed") {
            let read = r7_journal::read_segment(&segment).expect("readable");
            out.extend(
                read.records
                    .into_iter()
                    .flat_map(|r| r.entries)
                    .map(|e| (e.fb.to_vec(), e.raw.to_vec())),
            );
        }
        out
    }
}

fn policy(request: Level, response: Level) -> Policy {
    Policy {
        request,
        response,
        request_truncate_at: None,
        response_truncate_at: None,
        on_request: Vec::new(),
        on_response: Vec::new(),
    }
}

fn headers(fields: &[(&str, &str)]) -> Headers {
    let mut h = Headers::new();
    for (n, v) in fields {
        h.add(*n, *v);
    }
    h
}

fn kinds(events: &[(Vec<u8>, Vec<u8>)]) -> Vec<fbs::EventPayload> {
    events
        .iter()
        .map(|(fb, _)| fbs::root_as_journal_event(fb).unwrap().event_type())
        .collect()
}

fn text(v: Option<r7_journal_fbs::flatbuffers::Vector<'_, u8>>) -> String {
    v.map(|v| v.bytes().iter().map(|&b| char::from(b)).collect())
        .unwrap_or_default()
}

const LINE: &[u8] = b"GET /a?page=2&token=s3cret HTTP/1.1";
const REDACTED_LINE: &str = "GET /a?page=2&token=fp:JKmOxm4FP5k HTTP/1.1";

#[test]
fn a_response_body_is_never_journaled_ahead_of_its_client_request() {
    let setup = setup("body-order");
    let mut ex = setup.exchange(policy(Level::Headers, Level::Full));
    ex.client_request(
        LINE,
        &headers(&[("Host", "api.example.com")]),
        &[192, 0, 2, 1],
        IpSource::Socket,
    );
    ex.upstream_request(LINE, &headers(&[("Host", "backend")]));
    // The response streams before the exchange completes
    ex.upstream_response(200, b"HTTP/1.1 200 OK", &headers(&[]), true);
    ex.response_body(b"hello");
    ex.client_response(200, b"HTTP/1.1 200 OK", &headers(&[]));
    ex.end_exchange(End::default());
    let events = setup.events();
    use fbs::EventPayload as E;
    assert_eq!(
        kinds(&events),
        vec![
            E::ClientRequest,
            E::UpstreamRequest,
            E::UpstreamResponse,
            E::ResponseBody,
            E::ClientResponse,
            E::EndExchange
        ]
    );
    let end = fbs::root_as_journal_event(&events[5].0)
        .unwrap()
        .event_as_end_exchange()
        .unwrap();
    assert_eq!(end.response_crc32c(), i64::from(crc32c::crc32c(b"hello")));
    assert_eq!(end.request_crc32c(), -1, "no request body was journaled");
}

#[test]
fn query_values_are_redacted_in_both_request_lines_at_every_level() {
    for level in [Level::Metadata, Level::Headers, Level::Full] {
        let setup = setup(&format!("query-{level:?}"));
        let mut ex = setup.exchange(policy(level, Level::None));
        ex.client_request(LINE, &headers(&[]), &[192, 0, 2, 1], IpSource::Socket);
        ex.upstream_request(LINE, &headers(&[]));
        ex.end_exchange(End::default());
        let events = setup.events();
        let client = fbs::root_as_journal_event(&events[0].0)
            .unwrap()
            .event_as_client_request()
            .unwrap();
        let upstream = fbs::root_as_journal_event(&events[1].0)
            .unwrap()
            .event_as_upstream_request()
            .unwrap();
        assert_eq!(text(client.start_line()), REDACTED_LINE);
        assert_eq!(text(upstream.start_line()), REDACTED_LINE);
    }
}

#[test]
fn a_body_is_capped_and_flagged_only_when_it_exceeds_the_cap() {
    for (sent, cap, truncated) in [(&b"12345"[..], 5, false), (b"123456", 5, true), (b"1234", 5, false)] {
        let setup = setup(&format!("cap-{}-{cap}", sent.len()));
        let mut ex = setup.exchange(Policy {
            request_truncate_at: Some(cap),
            ..policy(Level::Full, Level::None)
        });
        ex.client_request(LINE, &headers(&[]), &[192, 0, 2, 1], IpSource::Socket);
        for piece in sent.chunks(3) {
            ex.request_body(piece);
        }
        ex.end_exchange(End::default());
        let events = setup.events();
        let kept: Vec<u8> = events
            .iter()
            .filter(|(_, raw)| !raw.is_empty())
            .flat_map(|(_, raw)| raw.clone())
            .collect();
        assert_eq!(kept, sent[..sent.len().min(5)]);
        let end = fbs::root_as_journal_event(&events.last().unwrap().0)
            .unwrap()
            .event_as_end_exchange()
            .unwrap();
        assert_eq!(end.request_body_truncated(), truncated, "{sent:?}");
        assert_eq!(end.request_crc32c(), i64::from(crc32c::crc32c(&kept)));
    }
}

#[test]
fn a_journaled_response_anchors_its_request_as_metadata() {
    let setup = setup("anchor");
    let mut ex = setup.exchange(policy(Level::None, Level::Headers));
    ex.client_request(
        LINE,
        &headers(&[("Host", "api.example.com")]),
        &[192, 0, 2, 1],
        IpSource::Socket,
    );
    ex.client_response(
        200,
        b"HTTP/1.1 200 OK",
        &headers(&[("Content-Type", "text/plain"), ("Server", "x")]),
    );
    ex.end_exchange(End::default());
    let events = setup.events();
    let of = |kind| &events[kinds(&events).iter().position(|k| *k == kind).expect("written")].0;
    let client = fbs::root_as_journal_event(of(fbs::EventPayload::ClientRequest))
        .unwrap()
        .event_as_client_request()
        .unwrap();
    assert_eq!(client.journal_level(), fbs::FbsJournalLevel::METADATA);
    assert!(client.headers().is_none());
    let response = fbs::root_as_journal_event(of(fbs::EventPayload::ClientResponse))
        .unwrap()
        .event_as_client_response()
        .unwrap();
    let fields: Vec<(String, String)> = response
        .headers()
        .unwrap()
        .iter()
        .map(|h| (text(h.name()), text(h.value())))
        .collect();
    // Written whole, as no upstream response was journaled to differ from; Server is not safe
    assert_eq!(fields[0], ("Content-Type".to_owned(), "text/plain".to_owned()));
    assert!(fields[1].1.starts_with("fp:"), "{fields:?}");
}

#[test]
fn the_forwarded_request_is_a_difference_from_the_redacted_one() {
    let setup = setup("delta");
    let mut ex = setup.exchange(policy(Level::Headers, Level::None));
    ex.client_request(
        LINE,
        &headers(&[
            ("Accept", "*/*"),
            ("Authorization", "Bearer x"),
            ("Host", "api.example.com"),
        ]),
        &[192, 0, 2, 1],
        IpSource::Socket,
    );
    ex.upstream_request(
        LINE,
        &headers(&[("Accept", "*/*"), ("Authorization", "Bearer x"), ("Host", "backend")]),
    );
    ex.end_exchange(End::default());
    let events = setup.events();
    let client = fbs::root_as_journal_event(&events[0].0)
        .unwrap()
        .event_as_client_request()
        .unwrap();
    let auth = client.headers().unwrap().get(1);
    assert!(text(auth.value()).starts_with("fp:"));
    let upstream = fbs::root_as_journal_event(&events[1].0)
        .unwrap()
        .event_as_upstream_request()
        .unwrap();
    let ops: Vec<_> = upstream
        .header_delta()
        .expect("a delta")
        .ops()
        .unwrap()
        .iter()
        .map(|op| (op.kind(), op.base_index(), op.count()))
        .collect();
    // The unchanged Authorization copies although it is fingerprinted: the base is what was written
    assert_eq!(
        ops,
        vec![(fbs::DeltaOpKind::COPY, 0, 2), (fbs::DeltaOpKind::EMIT, 0, 0)]
    );
}

fn rule(
    id: &str,
    condition: Condition,
    request: Option<JournalLevel>,
    response: Option<JournalLevel>,
) -> Arc<r7_server::rules::Rule> {
    Arc::new(
        r7_server::rules::Rule::build(&BuiltRule {
            label: id.to_owned(),
            path: id.to_owned(),
            stage: "on_request",
            condition,
            request,
            response,
            request_truncate_at: None,
            response_truncate_at: None,
        })
        .expect("compiles"),
    )
}

fn path(p: &str) -> Condition {
    Condition::Request(Predicate::Path { path: p.to_owned() })
}

#[test]
fn per_key_the_first_matching_rule_decides_and_later_rules_the_rest() {
    let setup = setup("rules");
    let mut p = policy(Level::Metadata, Level::Metadata);
    p.on_request = vec![
        rule(
            "other-path",
            path("/b"),
            Some(JournalLevel::None),
            Some(JournalLevel::None),
        ),
        rule("inner", path("/a"), Some(JournalLevel::Full), None),
        rule(
            "outer",
            path("/a"),
            Some(JournalLevel::Headers),
            Some(JournalLevel::Headers),
        ),
        rule(
            "never-reached",
            path("/a"),
            Some(JournalLevel::None),
            Some(JournalLevel::None),
        ),
    ];
    p.on_response = vec![rule(
        "not-found",
        Condition::Response(
            Predicate::Status {
                include: vec![],
                ranges: vec![(404, 404)],
            },
            Leg::Client,
        ),
        None,
        Some(JournalLevel::Full),
    )];
    let mut ex = setup.exchange(p);
    let (h, q, draw) = (headers(&[]), Query::parse("page=2"), Cell::new(f64::NAN));
    let request = || RequestView {
        method: "GET",
        path: "/a",
        headers: &h,
        query: &q,
        remote: None,
    };
    let mut attributes = Attributes::default();
    ex.on_request(
        &RuleInput {
            request: request(),
            upstream: None,
            client: None,
            unrouted: None,
            draw: &draw,
        },
        &mut attributes,
    );
    assert_eq!((ex.request_level(), ex.response_level()), (Level::Full, Level::Headers));
    let response = headers(&[]);
    ex.on_response(
        &RuleInput {
            request: request(),
            upstream: None,
            client: Some(ResponseView {
                status: 404,
                headers: &response,
            }),
            unrouted: None,
            draw: &draw,
        },
        &mut attributes,
    );
    assert_eq!(ex.response_level(), Level::Full);
    let fired: Vec<&str> = attributes
        .pairs()
        .into_iter()
        .filter(|(n, _)| *n == RULE_KEY)
        .map(|(_, v)| v)
        .collect();
    assert_eq!(fired, ["inner", "outer", "not-found"]);
}

#[test]
fn a_rule_on_the_upstream_response_does_not_fire_without_one() {
    let setup = setup("upstream-leg");
    let mut p = policy(Level::None, Level::None);
    let failed = |leg| {
        Condition::Response(
            Predicate::Status {
                include: vec![],
                ranges: vec![(500, 599)],
            },
            leg,
        )
    };
    p.on_response = vec![rule(
        "upstream-5xx",
        failed(Leg::Upstream),
        None,
        Some(JournalLevel::Headers),
    )];
    let mut ex = setup.exchange(p);
    let (h, q, draw) = (headers(&[]), Query::parse(""), Cell::new(f64::NAN));
    let response = headers(&[]);
    let input = RuleInput {
        request: RequestView {
            method: "GET",
            path: "/",
            headers: &h,
            query: &q,
            remote: None,
        },
        upstream: None,
        client: Some(ResponseView {
            status: 502,
            headers: &response,
        }),
        unrouted: None,
        draw: &draw,
    };
    ex.on_response(&input, &mut Attributes::default());
    assert_eq!(ex.response_level(), Level::None);
    // r7's own 502 is the client's, not the upstream's
    let mut ex = setup.exchange(Policy {
        on_response: vec![rule(
            "client-5xx",
            failed(Leg::Client),
            None,
            Some(JournalLevel::Headers),
        )],
        ..policy(Level::None, Level::None)
    });
    ex.on_response(&input, &mut Attributes::default());
    assert_eq!(ex.response_level(), Level::Headers);
}

#[test]
fn a_sample_is_drawn_once_and_an_unrouted_reason_read() {
    let setup = setup("sample");
    let mut p = policy(Level::None, Level::None);
    p.on_request = vec![
        rule("never", Condition::Sample(0.0), Some(JournalLevel::Full), None),
        rule(
            "scanners",
            Condition::And(vec![
                Condition::Sample(1.0),
                Condition::UnroutedReason(vec![UnroutedReason::Trace]),
            ]),
            Some(JournalLevel::Headers),
            None,
        ),
    ];
    let mut ex = setup.exchange(p);
    let (h, q, draw) = (headers(&[]), Query::parse(""), Cell::new(f64::NAN));
    ex.on_request(
        &RuleInput {
            request: RequestView {
                method: "TRACE",
                path: "/",
                headers: &h,
                query: &q,
                remote: None,
            },
            upstream: None,
            client: None,
            unrouted: Some(UnroutedReason::Trace),
            draw: &draw,
        },
        &mut Attributes::default(),
    );
    assert_eq!(ex.request_level(), Level::Headers);
    let drawn = draw.get();
    assert!((0.0..1.0).contains(&drawn));
}

#[test]
fn an_exchange_no_level_journals_writes_nothing() {
    let setup = setup("silent");
    let mut ex = setup.exchange(policy(Level::None, Level::None));
    ex.client_request(LINE, &headers(&[]), &[192, 0, 2, 1], IpSource::Socket);
    ex.response_body(b"x");
    ex.client_response(200, b"HTTP/1.1 200 OK", &headers(&[]));
    assert!(!ex.is_at_least_metadata());
    assert_eq!(ex.bytes_written(), 0);
    assert!(setup.events().is_empty());
}
