//! Writing responses to the client as the Java gateway's server does: Helidon's
//! `Http1ServerResponse` for ordinary requests, and r7's `UpgradeExchange` for requests that
//! asked to upgrade to WebSocket.

use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::date;
use crate::headers::{Headers, helidon_order};
use crate::status::reason;

/// Which of the Java gateway's two writers a response goes out through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Helidon,
    /// A request with `Upgrade: websocket` and no body (Helidon hands it to r7's upgrader).
    Upgrade,
}

fn is_no_entity(status: u16) -> bool {
    matches!(status, 204 | 205 | 304)
}

/// Helidon's `normalizeNoEntityHeaders`.
fn normalize_no_entity(headers: &mut Headers, status: u16) {
    match status {
        204 => headers.remove("Content-Length"),
        205 => headers.set("Content-Length", "0"),
        _ => {}
    }
    if is_no_entity(status) {
        headers.remove("Transfer-Encoding");
        headers.remove("Trailer");
    }
}

/// A status line, `Date` unless the headers carry one, and the headers in Helidon's order
/// (`Http1ServerResponse.nonEntityBytes`).
pub fn helidon_head(status: u16, headers: &Headers, keep_alive: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(b"HTTP/1.1 ");
    out.extend_from_slice(status.to_string().as_bytes());
    out.push(b' ');
    out.extend_from_slice(reason(status).as_bytes());
    out.extend_from_slice(b"\r\n");
    if !headers.contains("Date") {
        out.extend_from_slice(b"Date: ");
        date::write_now(&mut out);
        out.extend_from_slice(b"\r\n");
    }
    let mut closing;
    let headers = if keep_alive {
        headers
    } else {
        closing = headers.clone();
        closing.set("Connection", "close");
        &closing
    };
    for group in helidon_order(headers.iter()) {
        for value in group.values {
            push_field(&mut out, &group.name, &value);
        }
    }
    out.extend_from_slice(b"\r\n");
    out
}

fn push_field(out: &mut Vec<u8>, name: &str, value: &str) {
    out.extend(name.chars().map(|c| c as u8));
    out.extend_from_slice(b": ");
    out.extend(value.chars().map(|c| c as u8));
    out.extend_from_slice(b"\r\n");
}

/// The head `UpgradeExchange.head` writes: no `Date`, r7's own order, and `Connection: close` and
/// `Content-Length` last when it adds them.
pub fn upgrade_head(status: u16, headers: &Headers, close: bool, content_length: Option<usize>) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(format!("HTTP/1.1 {status} {}\r\n", reason(status)).as_bytes());
    for (name, value) in headers.iter() {
        if (close && name.eq_ignore_ascii_case("Connection"))
            || (content_length.is_some() && name.eq_ignore_ascii_case("Content-Length"))
        {
            continue;
        }
        push_field(&mut out, name, value);
    }
    if close {
        out.extend_from_slice(b"Connection: close\r\n");
    }
    if let Some(length) = content_length {
        out.extend_from_slice(format!("Content-Length: {length}\r\n").as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out
}

/// What the writer needs to know about the request it answers.
#[derive(Debug, Clone, Copy)]
pub struct Answering {
    pub mode: Mode,
    /// The request did not say `Connection: close`.
    pub keep_alive: bool,
    /// The method is exactly `HEAD`.
    pub head_request: bool,
    /// `Expect: 100-continue` went unanswered and the body was not read.
    pub expect_unconsumed: bool,
}

impl Answering {
    fn prepare(&self, headers: &mut Headers) -> bool {
        if self.expect_unconsumed {
            headers.set("Connection", "close");
        }
        self.keep_alive && !headers.contains_token("Connection", "close")
    }
}

/// Writes a whole response; whether the connection may stay open after it.
pub async fn send<W: AsyncWrite + Unpin>(
    w: &mut W,
    how: Answering,
    status: u16,
    headers: &Headers,
    body: &[u8],
) -> std::io::Result<bool> {
    if how.mode == Mode::Upgrade {
        let mut out = upgrade_head(status, headers, true, Some(body.len()));
        out.extend_from_slice(body);
        w.write_all(&out).await?;
        w.flush().await?;
        return Ok(false);
    }
    let mut headers = headers.clone();
    let no_entity = is_no_entity(status);
    let mut chunked = false;
    if no_entity {
        normalize_no_entity(&mut headers, status);
    } else if headers.contains_token("Transfer-Encoding", "chunked") {
        headers.remove("Content-Length");
        chunked = true;
    } else if !headers.contains("Content-Length") {
        headers.set("Content-Length", body.len().to_string());
    }
    let keep_open = how.prepare(&mut headers);
    let mut out = helidon_head(status, &headers, how.keep_alive);
    if !how.head_request && !no_entity {
        if chunked {
            if !body.is_empty() {
                out.extend_from_slice(format!("{:x}\r\n", body.len()).as_bytes());
                out.extend_from_slice(body);
                out.extend_from_slice(b"\r\n");
            }
            out.extend_from_slice(b"0\r\n\r\n");
        } else {
            out.extend_from_slice(body);
        }
    }
    w.write_all(&out).await?;
    w.flush().await?;
    Ok(keep_open)
}

/// The 101 head of a switch to another protocol.
pub async fn switch_protocols<W: AsyncWrite + Unpin>(w: &mut W, headers: &Headers) -> std::io::Result<()> {
    w.write_all(&upgrade_head(101, headers, false, None)).await?;
    w.flush().await
}

const STREAM_BUFFER: usize = 4096;

/// A streamed body: Helidon's `ClosingBufferedOutputStream` (4 KiB) over its
/// `BlockingOutputStream`. Without a `Content-Length` a body that fits the buffer still gets
/// one; a longer one goes chunked.
pub struct Stream {
    how: Answering,
    status: u16,
    headers: Headers,
    buffer: Vec<u8>,
    first: Option<Vec<u8>>,
    head_sent: bool,
    chunked: bool,
    written: usize,
    pub keep_open: bool,
}

impl Stream {
    pub fn new(how: Answering, status: u16, headers: &Headers) -> Self {
        let mut headers = headers.clone();
        let keep_open = how.mode == Mode::Helidon && how.prepare(&mut headers);
        Self {
            how,
            status,
            chunked: !headers.contains("Content-Length"),
            headers,
            buffer: Vec::with_capacity(STREAM_BUFFER),
            first: None,
            head_sent: false,
            written: 0,
            keep_open,
        }
    }

    pub fn head_sent(&self) -> bool {
        self.head_sent
    }

    /// For the upgrade writer: the head goes out at once, without a length, and the connection
    /// closes after the body.
    pub async fn start<W: AsyncWrite + Unpin>(&mut self, w: &mut W) -> std::io::Result<()> {
        if self.how.mode == Mode::Upgrade && !self.head_sent {
            self.head_sent = true;
            w.write_all(&upgrade_head(self.status, &self.headers, true, None))
                .await?;
        }
        Ok(())
    }

    pub async fn write<W: AsyncWrite + Unpin>(&mut self, w: &mut W, data: &[u8]) -> std::io::Result<()> {
        if self.how.mode == Mode::Upgrade {
            self.start(w).await?;
            return w.write_all(data).await;
        }
        if data.len() >= STREAM_BUFFER {
            self.flush_buffer(w).await?;
            return self.deliver(w, data.to_vec()).await;
        }
        if data.len() > STREAM_BUFFER - self.buffer.len() {
            self.flush_buffer(w).await?;
        }
        self.buffer.extend_from_slice(data);
        Ok(())
    }

    async fn flush_buffer<W: AsyncWrite + Unpin>(&mut self, w: &mut W) -> std::io::Result<()> {
        if !self.buffer.is_empty() {
            let data = std::mem::replace(&mut self.buffer, Vec::with_capacity(STREAM_BUFFER));
            self.deliver(w, data).await?;
        }
        Ok(())
    }

    /// `BlockingOutputStream.write`.
    async fn deliver<W: AsyncWrite + Unpin>(&mut self, w: &mut W, data: Vec<u8>) -> std::io::Result<()> {
        if self.how.head_request {
            self.written += data.len();
            return Ok(());
        }
        if !self.chunked {
            self.written += data.len();
            if self.head_sent {
                return w.write_all(&data).await;
            }
            self.head_sent = true;
            let mut out = helidon_head(self.status, &self.headers, self.how.keep_alive);
            out.extend_from_slice(&data);
            return w.write_all(&out).await;
        }
        if !self.head_sent && self.first.is_none() {
            self.first = Some(data);
            return Ok(());
        }
        if !self.head_sent {
            self.head_sent = true;
            self.headers.set("Transfer-Encoding", "chunked");
            let mut out = helidon_head(self.status, &self.headers, self.how.keep_alive);
            let mut combined = self.first.take().unwrap_or_default();
            combined.extend_from_slice(&data);
            push_chunk(&mut out, &combined);
            return w.write_all(&out).await;
        }
        let mut out = Vec::with_capacity(data.len() + 12);
        push_chunk(&mut out, &data);
        w.write_all(&out).await
    }

    /// The end of the body (`close`, then `BlockingOutputStream.commit`).
    pub async fn finish<W: AsyncWrite + Unpin>(&mut self, w: &mut W) -> std::io::Result<()> {
        if self.how.mode == Mode::Upgrade {
            self.start(w).await?;
            return w.flush().await;
        }
        self.flush_buffer(w).await?;
        if is_no_entity(self.status) && !self.head_sent {
            normalize_no_entity(&mut self.headers, self.status);
            self.head_sent = true;
            w.write_all(&helidon_head(self.status, &self.headers, self.how.keep_alive))
                .await?;
        } else if self.how.head_request {
            if !self.head_sent {
                if !self.headers.contains("Content-Length") {
                    self.headers.set("Content-Length", self.written.to_string());
                }
                self.head_sent = true;
                w.write_all(&helidon_head(self.status, &self.headers, self.how.keep_alive))
                    .await?;
            }
        } else if !self.head_sent {
            let first = self.first.take().unwrap_or_default();
            self.headers.set("Content-Length", first.len().to_string());
            self.headers.remove("Transfer-Encoding");
            self.head_sent = true;
            let mut out = helidon_head(self.status, &self.headers, self.how.keep_alive);
            out.extend_from_slice(&first);
            w.write_all(&out).await?;
        } else if self.chunked {
            w.write_all(b"0\r\n\r\n").await?;
        }
        w.flush().await
    }

    /// What reaches the client when the body fails part-way: what was buffered, then nothing more.
    pub async fn abort<W: AsyncWrite + Unpin>(&mut self, w: &mut W) {
        if self.how.mode == Mode::Helidon {
            let _ = self.flush_buffer(w).await;
            if !self.head_sent && self.first.is_some() {
                let _ = self.deliver(w, Vec::new()).await;
            }
        }
        let _ = w.flush().await;
    }
}

fn push_chunk(out: &mut Vec<u8>, data: &[u8]) {
    if data.is_empty() {
        return;
    }
    out.extend_from_slice(format!("{:x}\r\n", data.len()).as_bytes());
    out.extend_from_slice(data);
    out.extend_from_slice(b"\r\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(bytes: &[u8]) -> String {
        let s = String::from_utf8_lossy(bytes).into_owned();
        let start = s.find("Date: ").map(|i| i + 6);
        match start {
            Some(i) => {
                let end = s[i..].find("\r\n").map_or(s.len(), |e| i + e);
                format!("{}<date>{}", &s[..i], &s[end..])
            }
            None => s,
        }
    }

    const PLAIN: Answering = Answering {
        mode: Mode::Helidon,
        keep_alive: false,
        head_request: false,
        expect_unconsumed: false,
    };

    #[tokio::test]
    async fn a_whole_response_in_helidons_order() {
        let mut h = Headers::new();
        h.add("Content-Type", "text/plain");
        h.add("X-Gateway", "r7");
        let mut out = Vec::new();
        let keep = send(&mut out, PLAIN, 200, &h, b"ok").await.unwrap();
        assert!(!keep);
        assert_eq!(
            text(&out),
            "HTTP/1.1 200 OK\r\nDate: <date>\r\nConnection: close\r\nContent-Length: 2\r\nContent-Type: text/plain\r\nX-Gateway: r7\r\n\r\nok"
        );
    }

    #[tokio::test]
    async fn a_short_stream_gets_a_length_and_a_long_one_goes_chunked() {
        let mut out = Vec::new();
        let mut s = Stream::new(PLAIN, 200, &Headers::new());
        s.write(&mut out, b"abc").await.unwrap();
        s.write(&mut out, b"de").await.unwrap();
        s.finish(&mut out).await.unwrap();
        assert_eq!(
            text(&out),
            "HTTP/1.1 200 OK\r\nDate: <date>\r\nConnection: close\r\nContent-Length: 5\r\n\r\nabcde"
        );
        let mut out = Vec::new();
        let mut s = Stream::new(PLAIN, 200, &Headers::new());
        let big = vec![b'x'; 5000];
        s.write(&mut out, &big).await.unwrap();
        s.write(&mut out, &big).await.unwrap();
        s.finish(&mut out).await.unwrap();
        let t = text(&out);
        assert!(
            t.starts_with(
                "HTTP/1.1 200 OK\r\nDate: <date>\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n2710\r\n"
            ),
            "{t}"
        );
        assert!(t.ends_with("\r\n0\r\n\r\n"));
    }

    #[test]
    fn the_upgrade_writer_keeps_r7s_order() {
        let mut h = Headers::new();
        h.add("Content-Type", "text/plain");
        h.add("Content-Length", "2");
        h.add("Connection", "Upgrade");
        assert_eq!(
            String::from_utf8(upgrade_head(200, &h, true, None)).unwrap(),
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n"
        );
    }
}
