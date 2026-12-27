//! The index of a finished WARC file as pywb and OutbackCDX read one: a line for each exchange,
//! `<url key> <14 digits of time> {json}`, sorted, each naming the client's response by file,
//! offset and length.
//!
//! It is made from the file, never from what the writer remembers, so a file sealed after a crash
//! has the same index as any other. Only the client's response is in it, which is what a replay
//! should serve; the upstream's is the record before, named in its `WARC-Concurrent-To`, and has no
//! payload of its own. Request bodies are left out of the keys: an index is copied to more places
//! than the archive.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::LazyLock;

use r7_journal::segment::FILE_MODE;
use regex::Regex;

use crate::frames::{Frames, record};
use crate::json::quote;

/// Indexes `warc`, which will be called `name`, into `index`, and has it on disk when it returns.
pub fn write(warc: &Path, name: &str, index: &Path) -> io::Result<()> {
    let mut lines = lines(&File::open(warc)?, name)?;
    lines.sort_unstable();
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(FILE_MODE)
        .open(index)?;
    let mut out = io::BufWriter::new(file);
    for line in lines {
        out.write_all(&line)?;
        out.write_all(b"\n")?;
    }
    out.into_inner()?.sync_all()
}

type Fields = Vec<(String, String)>;

/// `Name: value` lines up to an empty one, or to the end.
pub fn fields(from: &mut impl BufRead) -> io::Result<Fields> {
    let mut fields = Vec::new();
    loop {
        let line = line(from)?;
        if line.is_empty() {
            return Ok(fields);
        }
        if let Some((name, value)) = line.split_once(':') {
            fields.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
}

fn line(from: &mut impl BufRead) -> io::Result<String> {
    let mut line = Vec::new();
    from.read_until(b'\n', &mut line)?;
    let line = line.strip_suffix(b"\n").unwrap_or(&line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    Ok(String::from_utf8_lossy(line).into_owned())
}

fn first<'a>(fields: &'a Fields, name: &str) -> Option<&'a str> {
    let field = fields.iter().find(|(n, _)| n.eq_ignore_ascii_case(name));
    field.map(|(_, value)| value.as_str())
}

/// The first request record of an exchange, which is the client's; the second is the one forwarded.
#[derive(Default)]
struct Request {
    exchange: Option<String>,
    record_id: String,
    method: String,
}

struct Response {
    record_id: String,
    offset: u64,
    length: u64,
    fields: Fields,
    /// Of the response's own head.
    status: String,
    mime: Option<String>,
    /// The client's method, if this answers the request read last.
    method: Option<String>,
}

fn lines(warc: &File, name: &str) -> io::Result<Vec<Vec<u8>>> {
    let mut lines = Vec::new();
    let mut frames = Frames::of(warc)?;
    let mut request = Request::default();
    // Whether a response is the client's is known from the record after it
    let mut pending: Option<Response> = None;
    while let Some((offset, frame)) = frames.next_frame()? {
        let length = frame.len() as u64;
        let mut record = record(frame)?;
        line(&mut record)?;
        let fields = fields(&mut record)?;
        let kind = first(&fields, "WARC-Type").unwrap_or_default();
        // A request whose body is archived already is a `revisit` too
        let content = first(&fields, "Content-Type").unwrap_or_default();
        let is_request = kind == "request" || (kind == "revisit" && content.ends_with("msgtype=request"));
        let is_response = !is_request && matches!(kind, "response" | "revisit");
        let names = |id: &str| {
            let mut named = fields
                .iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case("WARC-Concurrent-To"));
            named.any(|(_, value)| value == id)
        };
        if let Some(before) = pending.take()
            && !(is_response && names(&before.record_id))
        {
            lines.push(described(&before, name));
        }
        let record_id = first(&fields, "WARC-Record-ID").unwrap_or_default().to_owned();
        if is_request {
            let exchange = first(&fields, "WARC-R7-Request-Id").map(str::to_owned);
            if exchange.is_none() || exchange != request.exchange {
                let start_line = line(&mut record)?;
                request = Request {
                    exchange,
                    record_id,
                    method: start_line.split(' ').next().unwrap_or_default().to_owned(),
                };
            }
        } else if is_response {
            let Some(status) = status(&line(&mut record)?) else {
                tracing::warn!("The response at offset {offset} of {name} is not indexed: it has no status line");
                continue;
            };
            let head = self::fields(&mut record)?;
            pending = Some(Response {
                offset,
                length,
                status,
                mime: if kind == "revisit" {
                    // What pywb knows one by
                    Some("warc/revisit".to_owned())
                } else {
                    first(&head, "Content-Type").map(|value| media_type(value).to_owned())
                },
                method: names(&request.record_id).then(|| request.method.clone()),
                record_id,
                fields,
            });
        }
    }
    if frames.end() != frames.size() {
        let message = format!("no whole Zstandard frame at offset {} of {name}", frames.end());
        return Err(io::Error::new(io::ErrorKind::InvalidData, message));
    }
    lines.extend(pending.map(|last| described(&last, name)));
    Ok(lines)
}

/// The status code in a `HTTP/1.1 200 OK`.
fn status(line: &str) -> Option<String> {
    let mut parts = line.strip_prefix("HTTP/")?.splitn(3, ' ');
    let version = parts.next()?;
    let code = parts.next()?;
    let is_code = code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit());
    (!version.is_empty() && is_code).then(|| code.to_owned())
}

/// A media type without its parameters.
fn media_type(value: &str) -> &str {
    value.split(';').next().unwrap_or_default().trim_end()
}

fn described(response: &Response, file: &str) -> Vec<u8> {
    let target = first(&response.fields, "WARC-Target-URI").unwrap_or_default();
    let mut key = url_key(target);
    if let Some(method) = response.method.as_deref().filter(|method| *method != "GET") {
        // pywb's way to keep a DELETE and a GET of one address apart
        let separator = if target.contains('?') { '&' } else { '?' };
        key = url_key(&format!("{target}{separator}__wb_method={method}"));
    }
    let date = first(&response.fields, "WARC-Date").unwrap_or_default();
    let time: String = date.chars().filter(char::is_ascii_digit).take(14).collect();

    let mut line = format!("{key} {time} {{").into_bytes();
    let digest = first(&response.fields, "WARC-Payload-Digest");
    let (length, offset) = (response.length.to_string(), response.offset.to_string());
    let members = [
        ("url", Some(target)),
        ("mime", response.mime.as_deref()),
        ("status", Some(&response.status)),
        ("digest", digest),
        ("length", Some(&length)),
        ("offset", Some(&offset)),
        ("filename", Some(file)),
    ];
    let mut separator = "";
    for (name, value) in members {
        if let Some(value) = value {
            line.extend(format!("{separator}\"{name}\": ").as_bytes());
            quote(&mut line, value.as_bytes());
            separator = ", ";
        }
    }
    line.push(b'}');
    line
}

fn pattern(pattern: &str) -> Regex {
    #[expect(clippy::expect_used, reason = "the patterns are constants a test compiles")]
    Regex::new(pattern).expect("a valid pattern")
}

/// Session ids in a query, as the SURT rules leave them out.
static QUERY_SESSIONS: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        "(?:jsessionid=[0-9a-zA-Z]{32}|phpsessid=[0-9a-zA-Z]{32}|sid=[0-9a-zA-Z]{32}\
         |aspsessionid[a-zA-Z]{8}=[a-zA-Z]{24}|cfid=[^&]+&cftoken=[^&]+)(?:&|$)",
    )
});
/// Those ASP.NET puts in a path.
static PATH_SESSIONS: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    [
        pattern(r"/\([a-z]\([0-9a-z]{24}\)\)(/[^?]+.aspx)"),
        pattern(r"/\([0-9a-z]{24}\)(/[^?]+.aspx)"),
    ]
});

/// `uri` as a key that sorts by host, in the form of the Python `surt` module, which pywb looks
/// pages up with: `http://www.api.example.com:80/B/?b=2&a=1` is `com,example,api)/b?a=1&b=2`.
pub fn url_key(uri: &str) -> String {
    let uri: String = uri
        .trim_matches(' ')
        .chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '\t'))
        .collect();
    let (rest, fragment) = match uri.split_once('#') {
        Some((rest, fragment)) => (rest, Some(fragment)),
        None => (uri.as_str(), None),
    };
    let (rest, query) = match rest.split_once('?') {
        Some((rest, query)) => (rest, Some(query)),
        None => (rest, None),
    };
    let is_scheme = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    };
    let (scheme, rest) = rest
        .split_once(':')
        .filter(|(scheme, _)| is_scheme(scheme))
        .unwrap_or(("http", rest));

    let mut key = String::new();
    let mut path = rest;
    let mut has_host = false;
    if let Some(after) = rest.strip_prefix("//") {
        let (authority, after) = after.split_at(after.find('/').unwrap_or(after.len()));
        path = after;
        has_host = true;
        let host = authority.split_once('@').map_or(authority, |(_, host)| host);
        let (host, port) = match host.rsplit_once(':') {
            Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => (host, port),
            _ => (host, ""),
        };
        let host = host.strip_prefix('[').map_or(host, |h| h.trim_end_matches(']'));
        let host = decoded(host).to_lowercase();
        let parts: Vec<&str> = without_www(&host).rsplit('.').filter(|part| !part.is_empty()).collect();
        key.push_str(&escaped(&parts.join(",")));
        let default = matches!(
            (scheme.to_ascii_lowercase().as_str(), port),
            ("http", "80") | ("https", "443")
        );
        if !port.is_empty() && !default {
            key.push(':');
            key.push_str(port);
        }
        key.push(')');
    } else {
        key.push_str(scheme);
        key.push(':');
    }

    let mut path = decoded(path).to_lowercase();
    if has_host {
        path = without_dots(&path);
    }
    for session in PATH_SESSIONS.iter() {
        path = session.replace(&path, "$1").into_owned();
    }
    let path = escaped(&path);
    key.push_str(match path.strip_suffix('/') {
        Some(rest) if !rest.is_empty() => rest,
        _ => &path,
    });

    if let Some(query) = query.filter(|query| !query.is_empty()) {
        let query = escaped(&decoded(query)).to_lowercase();
        let query = QUERY_SESSIONS.replace_all(&query, "");
        let mut parameters: Vec<&str> = query.split('&').collect();
        parameters.sort_unstable();
        key.push('?');
        key.push_str(&parameters.join("&"));
    }
    if let Some(fragment) = fragment {
        key.push('#');
        key.push_str(&escaped(&decoded(fragment)));
    }
    key
}

/// `host` without a leading `www.`, `www2.` and so on.
fn without_www(host: &str) -> &str {
    host.strip_prefix("www")
        .map(|rest| rest.trim_start_matches(|c: char| c.is_ascii_digit()))
        .and_then(|rest| rest.strip_prefix('.'))
        .unwrap_or(host)
}

/// `path` with `.` and `..` followed, and without empty segments.
fn without_dots(path: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    format!("/{}", segments.join("/"))
}

/// `text` with every `%` escape decoded, those that come out of another one too, except bytes that
/// are not UTF-8.
fn decoded(text: &str) -> String {
    let digit = |byte: u8| char::from(byte).to_digit(16);
    let mut bytes: Vec<u8> = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        // In one pass, as what an escape gives can only complete an escape that it ends
        let mut byte = byte;
        while let [.., b'%', high] = bytes[..]
            && let (Some(high), Some(low)) = (digit(high), digit(byte))
        {
            bytes.truncate(bytes.len() - 2);
            byte = (high << 4 | low) as u8;
        }
        bytes.push(byte);
    }
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        for byte in chunk.invalid() {
            let _ = write!(out, "%{byte:02x}");
        }
    }
    out
}

fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if matches!(byte, b'%' | b'#' | 0..=0x20 | 0x7F..) {
            let _ = write!(out, "%{byte:02x}");
        } else {
            out.push(char::from(byte));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_in_a_host_are_decoded_before_anything_else() {
        assert_eq!(url_key("http://%45xample.com/"), "com,example)/");
        assert_eq!(url_key("http://api%2Eexample.com/"), "com,example,api)/");
        assert_eq!(url_key("http://%77ww.example.com/"), "com,example)/");
    }

    #[test]
    fn a_status_line_has_a_version_and_a_code_of_three_digits() {
        for line in ["HTTP/1.1 200 OK", "HTTP/1.0 200", "HTTP/2 200 "] {
            assert_eq!(status(line).as_deref(), Some("200"), "{line}");
        }
        for line in [
            "",
            "not a status line",
            "HTTP/1.1",
            "HTTP/ 200",
            "HTTP/1.1 20",
            "HTTP/1.1 2xx OK",
            "HTTP/1.1  200",
        ] {
            assert_eq!(status(line), None, "{line}");
        }
    }
}
