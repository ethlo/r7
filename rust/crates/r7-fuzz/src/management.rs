//! The management port, after traffic that ends up in what it reports.

use serde_json::Value;

use crate::exchange::{answers, requests};
use crate::gateway;

/// On every answer, whatever was asked
const SECURITY: [&str; 5] = [
    "cache-control",
    "x-content-type-options",
    "x-frame-options",
    "referrer-policy",
    "content-security-policy",
];

/// A name that could be another site's, where one is told from an address by its letters: the
/// port must not answer to it (DNS rebinding).
fn foreign(host: &[u8]) -> bool {
    let host = String::from_utf8_lossy(host).to_lowercase();
    let name = host.split(':').next().unwrap_or_default().trim_end_matches('.');
    !host.starts_with('[') && name != "localhost" && name.contains(|c: char| c.is_ascii_alphabetic())
}

/// A line of Prometheus's text format: a comment, or a name, labels in quotes, and a number.
fn is_sample(line: &str) -> bool {
    if line.starts_with("# HELP ") || line.starts_with("# TYPE ") {
        return true;
    }
    let name = line.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
    let mut rest = &line[name.unwrap_or(line.len())..];
    if let Some(labels) = rest.strip_prefix('{') {
        let mut quoted = false;
        let mut chars = labels.char_indices();
        let end = loop {
            match chars.next() {
                Some((_, '\\')) if quoted => match chars.next() {
                    Some((_, 'n' | '"' | '\\')) => {}
                    _ => return false,
                },
                Some((_, '"')) => quoted = !quoted,
                Some((at, '}')) if !quoted => break at,
                Some(_) => {}
                None => return false,
            }
        };
        rest = &labels[end + 1..];
    }
    rest.strip_prefix(' ').is_some_and(|value| value.parse::<f64>().is_ok())
}

/// Two bytes of length, what a client of the gateway sends of that length, and what one of the
/// management port sends.
pub fn management(data: &[u8]) {
    let Some((length, rest)) = data.split_first_chunk::<2>() else {
        return;
    };
    let (traffic, sent) = rest.split_at(rest.len().min(u16::from_be_bytes(*length).into()));
    let served = gateway::served();
    if !traffic.is_empty() {
        gateway::request(traffic);
        served.report.render();
    }
    let answer = gateway::ask(served.management, sent);
    let (asked, whole) = requests(sent);
    if whole {
        let (answered, cut) = answers(&answer, &asked).unwrap_or_else(|why| panic!("{why}"));
        assert!(!cut, "an answer cut short: {:?}", String::from_utf8_lossy(&answer));
        for (asked, answer) in asked.iter().zip(&answered) {
            // Refused by hyper or before the port saw it
            if matches!(answer.status(), 400 | 413 | 414 | 431 | 501 | 505) && !answer.has(SECURITY[0]) {
                continue;
            }
            for name in SECURITY {
                assert_eq!(
                    answer.all(name).count(),
                    1,
                    "{name} of the answer to {asked:?}: {answer:?}"
                );
            }
            let read = matches!(asked.line[0].as_str(), "GET" | "HEAD");
            let status = answer.status();
            assert!(read || matches!(status, 405 | 421), "{asked:?} was answered {status}");
            if asked.all("host").next().is_some_and(foreign) {
                assert!(
                    status == 421 && answer.body.is_empty(),
                    "{asked:?} was answered {answer:?}"
                );
            }
        }
    }
    if traffic.is_empty() {
        return;
    }
    let own = |path: &str, accept: &str| {
        let asked = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nAccept: {accept}\r\nConnection: close\r\n\r\n");
        let answer = gateway::ask(served.management, asked.as_bytes());
        let (asked, _) = requests(asked.as_bytes());
        let (mut answered, _) = answers(&answer, &asked).unwrap_or_else(|why| panic!("{why}"));
        let answer = answered.pop().expect("an answer");
        assert_eq!(answer.status(), 200, "{path}");
        String::from_utf8(answer.body).expect("UTF-8")
    };
    let report: Value = serde_json::from_str(&own("/", "application/json")).expect("JSON");
    assert!(report.is_object());
    let metrics = own("/metrics", "*/*");
    if let Some(line) = metrics.lines().find(|line| !is_sample(line)) {
        panic!("not a sample: {line:?}");
    }
}
