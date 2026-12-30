//! HTTP/1.1 as RFC 9112 writes it and nothing more: what r7 sends, to an upstream or to a client,
//! must read one way only, so this reader refuses whatever a lenient one could read in another.

/// One message off the wire. Header names in lower case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// The three parts of the start line
    pub line: [String; 3],
    pub headers: Vec<(String, Vec<u8>)>,
    pub body: Vec<u8>,
    pub trailers: Vec<(String, Vec<u8>)>,
    /// A response without a length, which its connection's end ends
    pub until_close: bool,
}

impl Message {
    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [u8]> {
        self.headers.iter().filter(move |(n, _)| n == name).map(|(_, v)| &**v)
    }

    pub fn has(&self, name: &str) -> bool {
        self.all(name).next().is_some()
    }

    pub fn status(&self) -> u16 {
        self.line[1].parse().unwrap_or(0)
    }
}

/// Why no message was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unread {
    /// What is there is right, and there is not all of it
    Partial,
    Malformed(&'static str),
}

use Unread::{Malformed, Partial};

type Read<T> = Result<T, Unread>;

fn is_token(text: &[u8]) -> bool {
    !text.is_empty()
        && text
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b))
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn line(&mut self) -> Read<&'a [u8]> {
        let rest = &self.bytes[self.at..];
        let end = rest.iter().position(|b| matches!(b, b'\r' | b'\n')).ok_or(Partial)?;
        match rest[end..] {
            [b'\r', b'\n', ..] => {
                self.at += end + 2;
                Ok(&rest[..end])
            }
            [b'\r'] => Err(Partial),
            _ => Err(Malformed("a bare CR or LF")),
        }
    }

    fn take(&mut self, length: usize) -> Read<&'a [u8]> {
        let rest = &self.bytes[self.at..];
        let taken = rest.get(..length).ok_or(Partial)?;
        self.at += length;
        Ok(taken)
    }

    fn fields(&mut self) -> Read<Vec<(String, Vec<u8>)>> {
        let mut fields = Vec::new();
        loop {
            let line = self.line()?;
            if line.is_empty() {
                return Ok(fields);
            }
            let colon = line
                .iter()
                .position(|&b| b == b':')
                .ok_or(Malformed("a field without a colon"))?;
            let (name, value) = (&line[..colon], &line[colon + 1..]);
            if !is_token(name) {
                return Err(Malformed("a field name that is no token"));
            }
            if value.iter().any(|&b| (b < b' ' && b != b'\t') || b == 0x7f) {
                return Err(Malformed("a control character in a field value"));
            }
            // Blanks and tabs only, of which `trim_ascii` takes more
            let from = value
                .iter()
                .position(|b| !matches!(b, b' ' | b'\t'))
                .unwrap_or(value.len());
            let to = value
                .iter()
                .rposition(|b| !matches!(b, b' ' | b'\t'))
                .map_or(from, |last| last + 1);
            let value = &value[from..to];
            fields.push((String::from_utf8_lossy(name).to_ascii_lowercase(), value.to_vec()));
        }
    }

    fn chunks(&mut self) -> Read<Vec<u8>> {
        let mut body = Vec::new();
        loop {
            // Also no extension: r7 frames each body anew and writes none
            let size = self.line()?;
            if size.is_empty() || size.len() > 8 || !size.iter().all(u8::is_ascii_hexdigit) {
                return Err(Malformed("a chunk size"));
            }
            let size = usize::from_str_radix(std::str::from_utf8(size).unwrap_or_default(), 16).unwrap_or(0);
            if size == 0 {
                return Ok(body);
            }
            body.extend_from_slice(self.take(size)?);
            if self.take(2)? != b"\r\n" {
                return Err(Malformed("a chunk without its line end"));
            }
        }
    }

    /// The body as the fields frame it; `None` when they do not say.
    fn body(&mut self, message: &mut Message) -> Read<bool> {
        match framing(message)? {
            Framing::None => return Ok(false),
            Framing::Chunked => {
                message.body = self.chunks()?;
                message.trailers = self.fields()?;
            }
            Framing::Length(length) => message.body = self.take(length)?.to_vec(),
        }
        Ok(true)
    }
}

pub const OLD: &str = "HTTP/1.0";

enum Framing {
    None,
    Chunked,
    Length(usize),
}

/// How the fields frame a body, if they do.
fn framing(message: &Message) -> Read<Framing> {
    let codings: Vec<&[u8]> = message.all("transfer-encoding").collect();
    let lengths: Vec<&[u8]> = message.all("content-length").collect();
    match (&codings[..], &lengths[..]) {
        ([], []) => Ok(Framing::None),
        ([coding], []) if coding.eq_ignore_ascii_case(b"chunked") => Ok(Framing::Chunked),
        ([], [length]) => {
            if length.is_empty() || length.len() > 18 || !length.iter().all(u8::is_ascii_digit) {
                return Err(Malformed("a Content-Length"));
            }
            let length = std::str::from_utf8(length).ok().and_then(|l| l.parse().ok());
            Ok(Framing::Length(length.unwrap_or(usize::MAX)))
        }
        (_, []) => Err(Malformed("a Transfer-Encoding that is not one chunked")),
        _ => Err(Malformed("more than one framing")),
    }
}

fn started(line: &[u8], fields: Vec<(String, Vec<u8>)>) -> Read<Message> {
    let mut parts = line.splitn(3, |&b| b == b' ');
    let mut part = || {
        parts
            .next()
            .map(|p| p.iter().map(|&b| char::from(b)).collect::<String>())
            .ok_or(Malformed("a start line"))
    };
    Ok(Message {
        line: [part()?, part()?, part()?],
        headers: fields,
        body: Vec::new(),
        trailers: Vec::new(),
        until_close: false,
    })
}

/// The request at the start of `bytes`, and its length: of HTTP/1.0 only if `old` is taken, which
/// a client may send and r7 may not.
pub fn request(bytes: &[u8], old: bool) -> Read<(Message, usize)> {
    let mut reader = Reader { bytes, at: 0 };
    let line = reader.line()?;
    let fields = reader.fields()?;
    let mut message = started(line, fields)?;
    let [method, target, version] = &message.line;
    if !is_token(method.as_bytes()) {
        return Err(Malformed("a method"));
    }
    // One character a byte: past ASCII none is a byte a target may have. A fragment is never sent
    if target.is_empty() || target.chars().any(|c| !c.is_ascii_graphic() || c == '#') {
        return Err(Malformed("a request target"));
    }
    let absolute = target.split_once("://").is_some_and(|(scheme, rest)| {
        ["http", "https"].iter().any(|s| scheme.eq_ignore_ascii_case(s)) && !rest.starts_with(['/', '?'])
    });
    if !(target.starts_with('/') || absolute || method == "CONNECT" || (method == "OPTIONS" && target == "*")) {
        return Err(Malformed("a request target in no form there is"));
    }
    if version != "HTTP/1.1" && !(old && version == OLD) {
        return Err(Malformed("a version"));
    }
    if message.all("host").count() != 1 {
        return Err(Malformed("not one Host"));
    }
    reader.body(&mut message)?;
    Ok((message, reader.at))
}

/// The response at the start of `bytes` to a request of `method`, and its length. `closed` says
/// that nothing comes after them.
pub fn response(bytes: &[u8], method: &str, closed: bool) -> Read<(Message, usize)> {
    let mut reader = Reader { bytes, at: 0 };
    let line = reader.line()?;
    let fields = reader.fields()?;
    let mut message = started(line, fields)?;
    let status = message.status();
    // Up to 999, as r7 passes on the number that an upstream chose
    if !matches!(&*message.line[0], "HTTP/1.1" | OLD) || message.line[1].len() != 3 || !(100..1000).contains(&status) {
        return Err(Malformed("a status line"));
    }
    if message.line[2].chars().any(|c| c.is_ascii_control() && c != '\t') {
        return Err(Malformed("a control character in a reason"));
    }
    let framed = framing(&message)?;
    if !matches!(framed, Framing::None) && matches!(status, 100..=199 | 204) {
        return Err(Malformed("a length where there can be no body (RFC 9110 section 8.6)"));
    }
    if method == "HEAD" || matches!(status, 100..=199 | 204 | 304) {
        return Ok((message, reader.at));
    }
    if !reader.body(&mut message)? {
        if !closed {
            return Err(Partial);
        }
        message.until_close = true;
        message.body = bytes[reader.at..].to_vec();
        reader.at = bytes.len();
    }
    if status == 205 && !message.body.is_empty() {
        return Err(Malformed("a body in a 205 (RFC 9110 section 15.3.6)"));
    }
    Ok((message, reader.at))
}
