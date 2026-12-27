//! Journal events: what a reader decodes from them, header deltas, and shard placement.

use std::fs;
use std::path::PathBuf;

use r7_journal::events::{self, Checksum, End, IpSource, Level, Op};
use r7_journal::{Journal, JournalConfig};
use r7_journal_fbs as fbs;

type Set = Vec<(Vec<u8>, Vec<u8>)>;

fn set(fields: &[(&str, &str)]) -> Set {
    fields
        .iter()
        .map(|(n, v)| (n.as_bytes().to_vec(), v.as_bytes().to_vec()))
        .collect()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("r7-events-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn rebuilt(base: &Set, target: &Set, ops: &[Op]) -> Set {
    let mut out = Vec::new();
    for op in ops {
        match *op {
            Op::Copy { base_index, count } => {
                out.extend_from_slice(&base[base_index as usize..(base_index + count) as usize]);
            }
            Op::Emit(index) => out.push(target[index].clone()),
        }
    }
    out
}

#[test]
fn shards_are_picked_as_the_java_gateway_picks_them() {
    // String.hashCode, spread as h ^ (h >>> 16), masked: values from the JDK
    for (id, of8, of64) in [
        ("abc", 3, 35),
        ("0190f3a1Bc9XkLmN", 2, 2),
        ("AAAAAAAAzzzzzzzz", 5, 45),
        ("\u{f8}-\u{e9}-\u{2713}", 4, 36),
        ("\u{1F600}x", 3, 51),
    ] {
        assert_eq!(events::shard_of(id, 8), of8, "{id}");
        assert_eq!(events::shard_of(id, 64), of64, "{id}");
        assert_eq!(events::shard_of(id, 1), 0);
    }
}

#[test]
fn a_delta_records_what_the_gateway_did_to_the_set() {
    let base = set(&[
        ("Host", "api.example.com"),
        ("Accept", "*/*"),
        ("Cookie", "a=1"),
        ("User-Agent", "curl"),
    ]);
    let mut ops = Vec::new();

    // Host rewritten in place, forwarding appended
    let forwarded = set(&[
        ("Host", "backend:8080"),
        ("Accept", "*/*"),
        ("Cookie", "a=1"),
        ("User-Agent", "curl"),
        ("X-Forwarded-For", "192.0.2.1"),
    ]);
    events::diff(&base, &forwarded, &mut ops);
    assert_eq!(
        ops,
        vec![
            Op::Emit(0),
            Op::Copy {
                base_index: 1,
                count: 3
            },
            Op::Emit(4)
        ]
    );

    // One entry removed: the one after it is still copied
    let removed = set(&[("Host", "api.example.com"), ("Accept", "*/*"), ("User-Agent", "curl")]);
    events::diff(&base, &removed, &mut ops);
    assert_eq!(
        ops,
        vec![
            Op::Copy {
                base_index: 0,
                count: 2
            },
            Op::Copy {
                base_index: 3,
                count: 1
            }
        ]
    );

    // Unchanged: one copy
    events::diff(&base, &base, &mut ops);
    assert_eq!(
        ops,
        vec![Op::Copy {
            base_index: 0,
            count: 4
        }]
    );
}

#[test]
fn applying_a_delta_rebuilds_the_target_whatever_it_is() {
    // Small alphabet, so repeats, reorders and near misses all occur
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let names = ["a", "B", "c", "a"];
    let values = ["1", "2", ""];
    let mut ops = Vec::new();
    for _ in 0..2000 {
        let (base_len, target_len) = (next(7), next(7));
        let mut random = |len: u64| -> Set {
            (0..len)
                .map(|_| {
                    (
                        names[next(4) as usize].as_bytes().to_vec(),
                        values[next(3) as usize].as_bytes().to_vec(),
                    )
                })
                .collect()
        };
        let (base, target) = (random(base_len), random(target_len));
        events::diff(&base, &target, &mut ops);
        assert_eq!(rebuilt(&base, &target, &ops), target, "base {base:?}");
    }
}

fn decoded_events(dir: &std::path::Path) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    for segment in r7_journal::sealed_segments(dir).expect("listed") {
        let read = r7_journal::read_segment(&segment).expect("readable");
        assert!(read.scan.integrity.is_empty(), "{:?}", read.scan.integrity);
        out.extend(
            read.records
                .into_iter()
                .flat_map(|r| r.entries)
                .map(|e| (e.fb.to_vec(), e.raw.to_vec())),
        );
    }
    out
}

fn headers(vector: Option<flatbuffers_vec::Headers<'_>>) -> Set {
    vector
        .map(|v| {
            v.iter()
                .map(|h| (h.name().unwrap().bytes().to_vec(), h.value().unwrap().bytes().to_vec()))
                .collect()
        })
        .unwrap_or_default()
}

mod flatbuffers_vec {
    pub type Headers<'a> = r7_journal_fbs::flatbuffers::Vector<
        'a,
        r7_journal_fbs::flatbuffers::ForwardsUOffset<r7_journal_fbs::Header<'a>>,
    >;
}

fn exchange(journal: &Journal, id: &str, body: &[u8]) {
    let request = set(&[("Host", "api.example.com"), ("Accept", "*/*"), ("Accept", "text/html")]);
    let forwarded = set(&[
        ("Host", "backend"),
        ("Accept", "*/*"),
        ("Accept", "text/html"),
        ("X-Forwarded-For", "192.0.2.1"),
    ]);
    let response = set(&[("Content-Type", "text/plain"), ("Server", "upstream")]);
    let answered = set(&[("Content-Type", "text/plain")]);
    journal
        .client_request(
            Level::Full,
            id,
            b"POST /a?b=c HTTP/1.1",
            &request,
            &[192, 0, 2, 1],
            IpSource::Socket,
        )
        .expect("journaled");
    journal.request_body(id, body).expect("journaled");
    journal
        .upstream_request(Level::Full, id, b"POST /a?b=c HTTP/1.1", &forwarded, Some(&request))
        .expect("journaled");
    journal
        .upstream_response(Level::Full, id, 200, b"HTTP/1.1 200 OK", &response, true)
        .expect("journaled");
    journal
        .client_response(Level::Full, id, 200, b"HTTP/1.1 200 OK", &answered, Some(&response))
        .expect("journaled");
    journal.response_body(id, b"done").expect("journaled");
    journal
        .end_exchange(
            id,
            &End {
                client_start: 1_700_000_000_000,
                client_end: 1_700_000_000_005,
                status: 200,
                request_body_bytes: body.len() as i64,
                response_body_bytes: 4,
                request_checksum: Checksum::Recorded(crc32c::crc32c(body)),
                response_checksum: Checksum::Recorded(u32::MAX),
                attributes: &[("gateway.route", "api"), ("caf\u{e9}", "\u{263a}")],
                ..End::default()
            },
        )
        .expect("journaled");
}

#[test]
fn an_exchange_reads_back_as_it_was_journaled() {
    for level in [0, 3] {
        let dir = temp_dir(&format!("exchange-{level}"));
        let journal = Journal::open(&JournalConfig {
            dir: dir.clone(),
            shard_count: 1,
            segment_size: 1 << 20,
            pre_fault: false,
            compression_level: level,
        })
        .expect("opened");
        let body: Vec<u8> = (0..40_000u32).map(|i| (i * 7 % 251) as u8).collect();
        exchange(&journal, "0190f3a1Bc9XkLmN", &body);
        journal.close().expect("closed");

        let entries = decoded_events(&dir);
        let mut kinds = Vec::new();
        let mut request_body = Vec::new();
        for (fb, raw) in &entries {
            let event = fbs::root_as_journal_event(fb).expect("a JournalEvent");
            kinds.push(event.event_type());
            match event.event_type() {
                fbs::EventPayload::ClientRequest => {
                    let e = event.event_as_client_request().unwrap();
                    assert_eq!(e.journal_level(), fbs::FbsJournalLevel::FULL);
                    assert_eq!(e.req_id().unwrap().bytes(), b"0190f3a1Bc9XkLmN");
                    assert_eq!(e.start_line().unwrap().bytes(), b"POST /a?b=c HTTP/1.1");
                    assert_eq!(headers(e.headers()).len(), 3);
                    assert_eq!(e.client_ip().unwrap().bytes(), [192, 0, 2, 1]);
                    assert_eq!(e.client_ip_source(), fbs::IpSource::SOCKET);
                }
                fbs::EventPayload::RequestBody => {
                    let e = event.event_as_request_body().unwrap();
                    assert_eq!(e.length() as usize, raw.len());
                    request_body.extend_from_slice(raw);
                }
                fbs::EventPayload::UpstreamRequest => {
                    let e = event.event_as_upstream_request().unwrap();
                    assert!(e.headers().is_none(), "a delta, not the whole set");
                    let delta = e.header_delta().unwrap();
                    assert_eq!(delta.base(), fbs::DeltaBase::CLIENT_REQUEST);
                    let ops: Vec<_> = delta
                        .ops()
                        .unwrap()
                        .iter()
                        .map(|op| (op.kind(), op.base_index(), op.count()))
                        .collect();
                    assert_eq!(
                        ops,
                        vec![
                            (fbs::DeltaOpKind::EMIT, 0, 0),
                            (fbs::DeltaOpKind::COPY, 1, 2),
                            (fbs::DeltaOpKind::EMIT, 0, 0)
                        ]
                    );
                    assert_eq!(delta.ops().unwrap().get(2).name().unwrap().bytes(), b"X-Forwarded-For");
                }
                fbs::EventPayload::UpstreamResponse => {
                    let e = event.event_as_upstream_response().unwrap();
                    assert_eq!((e.status(), e.relayed()), (200, true));
                    assert_eq!(
                        headers(e.headers()),
                        set(&[("Content-Type", "text/plain"), ("Server", "upstream")])
                    );
                }
                fbs::EventPayload::ClientResponse => {
                    let delta = event.event_as_client_response().unwrap().header_delta().unwrap();
                    assert_eq!(delta.base(), fbs::DeltaBase::UPSTREAM_RESPONSE);
                }
                fbs::EventPayload::ResponseBody => assert_eq!(raw, b"done"),
                fbs::EventPayload::EndExchange => {
                    let e = event.event_as_end_exchange().unwrap();
                    assert_eq!(
                        (e.client_start(), e.client_end(), e.status()),
                        (1_700_000_000_000, 1_700_000_000_005, 200)
                    );
                    assert_eq!(e.request_crc32c(), i64::from(crc32c::crc32c(&body)));
                    assert_eq!(
                        e.response_crc32c(),
                        i64::from(u32::MAX),
                        "all ones is a checksum, not absence"
                    );
                    // ISO-8859-1, as Java writes them: é is one byte, ☺ (U+263A) its low byte
                    assert_eq!(
                        headers(e.attributes()),
                        vec![
                            (b"gateway.route".to_vec(), b"api".to_vec()),
                            (b"caf\xe9".to_vec(), vec![0x3a])
                        ]
                    );
                    assert!(!e.request_body_truncated());
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(request_body, body);
        let pieces = kinds.iter().filter(|k| **k == fbs::EventPayload::RequestBody).count();
        assert_eq!(
            pieces,
            if level > 0 { 3 } else { 1 },
            "compressed journals cut bodies into pieces"
        );
        assert_eq!(kinds.first(), Some(&fbs::EventPayload::ClientRequest));
        assert_eq!(kinds.last(), Some(&fbs::EventPayload::EndExchange));
    }
}

#[test]
fn without_a_base_the_whole_set_is_written_and_absent_checksums_read_as_absent() {
    let dir = temp_dir("no-base");
    let journal = Journal::open(&JournalConfig {
        dir: dir.clone(),
        shard_count: 1,
        segment_size: 1 << 20,
        pre_fault: false,
        compression_level: 0,
    })
    .expect("opened");
    let forwarded = set(&[("Host", "backend")]);
    let empty: Set = Vec::new();
    journal
        .upstream_request(Level::Headers, "id", b"GET / HTTP/1.1", &forwarded, None::<&Set>)
        .expect("journaled");
    journal
        .upstream_request(Level::Headers, "id", b"GET / HTTP/1.1", &forwarded, Some(&empty))
        .expect("journaled");
    journal.end_exchange("id", &End::default()).expect("journaled");
    journal.close().expect("closed");

    let entries = decoded_events(&dir);
    for (fb, _) in &entries[..2] {
        let e = fbs::root_as_journal_event(fb)
            .unwrap()
            .event_as_upstream_request()
            .unwrap();
        assert!(e.header_delta().is_none());
        assert_eq!(headers(e.headers()), forwarded);
    }
    let end = fbs::root_as_journal_event(&entries[2].0)
        .unwrap()
        .event_as_end_exchange()
        .unwrap();
    assert_eq!((end.request_crc32c(), end.response_crc32c()), (-1, -1));
    assert!(end.attributes().is_none());
}

#[test]
fn an_exchange_goes_to_one_shard() {
    let dir = temp_dir("shards");
    let journal = Journal::open(&JournalConfig {
        dir: dir.clone(),
        shard_count: 8,
        segment_size: 1 << 20,
        pre_fault: false,
        compression_level: 1,
    })
    .expect("opened");
    exchange(&journal, "abc", b"x");
    journal.close().expect("closed");
    let holding: Vec<_> = r7_journal::sealed_segments(&dir)
        .expect("listed")
        .into_iter()
        .filter(|p| r7_journal::read_segment(p).expect("readable").scan.entry_count > 0)
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(!holding.is_empty());
    assert!(holding.iter().all(|name| name.starts_with("shard-3-")), "{holding:?}");
    assert!(
        Journal::open(&JournalConfig {
            dir,
            shard_count: 3,
            segment_size: 1 << 20,
            pre_fault: false,
            compression_level: 0
        })
        .is_err()
    );
}

#[test]
fn a_journal_that_cannot_open_every_shard_closes_the_ones_it_opened() {
    let dir = temp_dir("half-open");
    // Shard 1's sequence marker is unreadable as one
    fs::write(dir.join("shard-1.seq"), b"not a sequence").expect("written");
    let config = JournalConfig {
        dir: dir.clone(),
        shard_count: 2,
        segment_size: 1 << 20,
        pre_fault: false,
        compression_level: 1,
    };
    assert!(Journal::open(&config).is_err());
    // Shard 0 was closed: its segment sealed, none left active
    let names: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !names.iter().any(|n| n.starts_with("shard-0-") && n.ends_with(".flux")),
        "{names:?}"
    );
}

#[test]
fn a_request_id_is_written_as_iso_8859_1_in_every_event() {
    let mut encoder = events::Encoder::default();
    let id = "caf\u{e9}-\u{2713}";
    let none = set(&[]);
    let mut written = vec![
        encoder
            .client_request(Level::Headers, id, b"GET / HTTP/1.1", &none, b"", IpSource::Socket)
            .to_vec(),
        encoder.request_body(id, 1).to_vec(),
        encoder.response_body(id, 1).to_vec(),
    ];
    written.push(encoder.end_exchange(id, &End::default()).to_vec());
    for event in &written {
        let event = fbs::root_as_journal_event(event).expect("an event");
        let req_id = match event.event_type() {
            fbs::EventPayload::ClientRequest => event.event_as_client_request().and_then(|e| e.req_id()),
            fbs::EventPayload::RequestBody => event.event_as_request_body().and_then(|e| e.req_id()),
            fbs::EventPayload::ResponseBody => event.event_as_response_body().and_then(|e| e.req_id()),
            _ => event.event_as_end_exchange().and_then(|e| e.req_id()),
        };
        assert_eq!(
            req_id.expect("an id").bytes(),
            b"caf\xE9-\x13",
            "{:?}",
            event.event_type()
        );
    }
}
