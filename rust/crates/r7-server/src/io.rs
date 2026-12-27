//! Buffered reading from a socket, and a client's request body as Helidon frames it.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::request::{is_token, latin1};

const BUFFER: usize = 16 * 1024;

/// A read half with its own buffer, so a head, a body and a tunnel can take bytes in turn.
pub struct Input<R> {
    reader: R,
    buf: Vec<u8>,
    start: usize,
    end: usize,
}

impl<R: AsyncRead + Unpin> Input<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            buf: vec![0; BUFFER],
            start: 0,
            end: 0,
        }
    }

    /// The bytes read and not yet taken.
    pub fn data(&self) -> &[u8] {
        &self.buf[self.start..self.end]
    }

    pub fn consume(&mut self, n: usize) {
        self.start += n;
        if self.start == self.end {
            self.start = 0;
            self.end = 0;
        }
    }

    /// Reads more; `false` at the end of the stream. Keeps what is buffered, growing the buffer
    /// when it is full.
    pub async fn fill(&mut self) -> std::io::Result<bool> {
        if self.start > 0 && self.end == self.buf.len() {
            self.buf.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
        }
        if self.end == self.buf.len() {
            self.buf.resize(self.buf.len() * 2, 0);
        }
        let n = self.reader.read(&mut self.buf[self.end..]).await?;
        self.end += n;
        Ok(n > 0)
    }

    /// Takes up to `max` buffered bytes, reading first when none are buffered; empty at the end
    /// of the stream.
    pub async fn take(&mut self, max: usize) -> std::io::Result<&[u8]> {
        if self.start == self.end && !self.fill().await? {
            return Ok(&[]);
        }
        let n = max.min(self.end - self.start);
        let from = self.start;
        self.start += n;
        Ok(&self.buf[from..from + n])
    }

    /// The line at the front, without its CRLF, once it has arrived; `Err` for an LF without a
    /// CR, a line longer than `max`, or the end of the stream inside the line.
    pub async fn line(&mut self, max: usize) -> Result<String, BodyError> {
        loop {
            let data = self.data();
            if let Some(lf) = data.iter().position(|&b| b == b'\n') {
                if lf == 0 || data[lf - 1] != b'\r' || lf - 1 > max {
                    return Err(BodyError::Bad);
                }
                let line = latin1(&data[..lf - 1]);
                self.consume(lf + 1);
                return Ok(line);
            }
            if data.len() > max + 1 {
                return Err(BodyError::Bad);
            }
            if !self.fill().await.map_err(|_| BodyError::Bad)? {
                return Err(BodyError::Bad);
            }
        }
    }

    pub fn into_parts(self) -> (R, Vec<u8>) {
        let rest = self.buf[self.start..self.end].to_vec();
        (self.reader, rest)
    }

    pub fn reader_mut(&mut self) -> &mut R {
        &mut self.reader
    }
}

/// How a request's body is framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    None,
    Length(u64),
    Chunked,
}

/// Why reading a client's body failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyError {
    /// The chunked body went past the server's `max_entity_size`.
    TooLarge,
    /// Broken framing, or the client went away.
    Bad,
}

const CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";
const MAX_CHUNK_LINE: usize = 8192;

/// Where a client's body stands, read as Helidon's `Http1Connection` reads it.
#[derive(Debug)]
pub struct Body {
    pub framing: Framing,
    remaining: u64,
    chunk_remaining: u64,
    terminator_pending: bool,
    done: bool,
    total: u64,
    max_payload: u64,
    /// `Expect: 100-continue` on a request with a body, until the first read answers it.
    continue_pending: bool,
    pub continue_sent: bool,
    max_trailer_bytes: usize,
}

impl Body {
    pub fn new(framing: Framing, max_payload: u64, expect_continue: bool, max_trailer_bytes: usize) -> Self {
        Self {
            framing,
            remaining: match framing {
                Framing::Length(n) => n,
                _ => 0,
            },
            chunk_remaining: 0,
            terminator_pending: false,
            done: framing == Framing::None || framing == Framing::Length(0),
            total: 0,
            max_payload,
            continue_pending: expect_continue && framing != Framing::None,
            continue_sent: false,
            max_trailer_bytes,
        }
    }

    pub fn has_entity(&self) -> bool {
        !matches!(self.framing, Framing::None | Framing::Length(0))
    }

    /// Whether every byte of the body has been read.
    pub fn consumed(&self) -> bool {
        self.done
    }

    /// The next piece of the body into `out`; 0 at its end.
    pub async fn read<R, W>(&mut self, input: &mut Input<R>, writer: &mut W, out: &mut [u8]) -> Result<usize, BodyError>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        if self.done {
            return Ok(0);
        }
        if self.continue_pending {
            self.continue_pending = false;
            writer.write_all(CONTINUE).await.map_err(|_| BodyError::Bad)?;
            writer.flush().await.map_err(|_| BodyError::Bad)?;
            self.continue_sent = true;
        }
        match self.framing {
            Framing::None => Ok(0),
            Framing::Length(_) => {
                let max = (self.remaining.min(out.len() as u64)) as usize;
                let data = input.take(max).await.map_err(|_| BodyError::Bad)?;
                if data.is_empty() {
                    return Err(BodyError::Bad);
                }
                let n = data.len();
                out[..n].copy_from_slice(data);
                self.remaining -= n as u64;
                self.done = self.remaining == 0;
                Ok(n)
            }
            Framing::Chunked => self.read_chunked(input, out).await,
        }
    }

    async fn read_chunked<R: AsyncRead + Unpin>(
        &mut self,
        input: &mut Input<R>,
        out: &mut [u8],
    ) -> Result<usize, BodyError> {
        if self.chunk_remaining == 0 {
            if self.terminator_pending {
                while input.data().len() < 2 {
                    if !input.fill().await.map_err(|_| BodyError::Bad)? {
                        return Err(BodyError::Bad);
                    }
                }
                if &input.data()[..2] != b"\r\n" {
                    return Err(BodyError::Bad);
                }
                input.consume(2);
                self.terminator_pending = false;
            }
            let line = input.line(MAX_CHUNK_LINE).await?;
            let size = chunk_size(&line).ok_or(BodyError::Bad)?;
            self.total += size;
            if self.total > self.max_payload {
                return Err(BodyError::TooLarge);
            }
            if size == 0 {
                self.trailers(input).await?;
                self.done = true;
                return Ok(0);
            }
            self.chunk_remaining = size;
        }
        let max = (self.chunk_remaining.min(out.len() as u64)).min(8192) as usize;
        let data = input.take(max).await.map_err(|_| BodyError::Bad)?;
        if data.is_empty() {
            return Err(BodyError::Bad);
        }
        let n = data.len();
        out[..n].copy_from_slice(data);
        self.chunk_remaining -= n as u64;
        self.terminator_pending = self.chunk_remaining == 0;
        Ok(n)
    }

    /// Trailer fields after the last chunk, checked as header fields and dropped.
    async fn trailers<R: AsyncRead + Unpin>(&mut self, input: &mut Input<R>) -> Result<(), BodyError> {
        let mut budget = self.max_trailer_bytes;
        loop {
            let line = input.line(budget).await?;
            if line.is_empty() {
                return Ok(());
            }
            budget = budget.checked_sub(line.len() + 2).ok_or(BodyError::Bad)?;
            let bytes: Vec<u8> = line.chars().map(|c| c as u8).collect();
            let colon = bytes.iter().position(|&b| b == b':').ok_or(BodyError::Bad)?;
            let value = &bytes[colon + 1..];
            if !is_token(&bytes[..colon]) || value.iter().any(|&c| (c < 0x20 && c != b'\t') || c == 0x7f) {
                return Err(BodyError::Bad);
            }
        }
    }

    /// Reads and drops what is left, so the connection can take the next request.
    pub async fn drain<R, W>(&mut self, input: &mut Input<R>, writer: &mut W) -> Result<(), BodyError>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        // An unanswered 100-continue means the client may not send the body at all
        self.continue_pending = false;
        let mut scratch = [0u8; 8192];
        while self.read(input, writer, &mut scratch).await? > 0 {}
        Ok(())
    }
}

/// A chunk size as Helidon's `ParserHelper.parseNonNegative(hex, 16)` reads it: hex digits only,
/// within a Java int.
fn chunk_size(line: &str) -> Option<u64> {
    if line.is_empty() || !line.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let digits = line.trim_start_matches('0');
    if digits.len() > 8 {
        return None;
    }
    let value = u64::from_str_radix(if digits.is_empty() { "0" } else { digits }, 16).ok()?;
    (value <= i32::MAX as u64).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_a_chunked_body_with_trailers() {
        let wire: &[u8] = b"5\r\nhello\r\n6\r\n world\r\n0\r\nX-T: t\r\n\r\nNEXT";
        let mut input = Input::new(wire);
        let mut body = Body::new(Framing::Chunked, 1 << 20, false, 4096);
        let mut sink = Vec::new();
        let mut got = Vec::new();
        let mut buf = [0u8; 3];
        loop {
            let n = body.read(&mut input, &mut sink, &mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, b"hello world");
        assert_eq!(input.data(), b"NEXT");
    }

    #[tokio::test]
    async fn refuses_broken_chunks() {
        for wire in [
            &b"5\nhello\n0\n\n"[..],
            b"zz\r\nhello\r\n0\r\n\r\n",
            b"ffffffffffffffffff\r\nhello\r\n",
            b"5\r\nhelloX0\r\n\r\n",
            b"5;ext=1\r\nhello\r\n0\r\n\r\n",
        ] {
            let mut input = Input::new(wire);
            let mut body = Body::new(Framing::Chunked, 1 << 20, false, 4096);
            let mut buf = [0u8; 64];
            let mut sink = Vec::new();
            let mut result = Ok(1);
            while matches!(result, Ok(n) if n > 0) {
                result = body.read(&mut input, &mut sink, &mut buf).await;
            }
            assert_eq!(result, Err(BodyError::Bad), "{:?}", String::from_utf8_lossy(wire));
        }
    }

    #[test]
    fn chunk_sizes() {
        assert_eq!(chunk_size("100"), Some(256));
        assert_eq!(chunk_size("7fffffff"), Some(i32::MAX as u64));
        assert_eq!(chunk_size("80000000"), None);
        assert_eq!(chunk_size(" 5"), None);
    }
}
