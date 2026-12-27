//! The listener and the connection loop: request heads read and refused as Helidon's
//! `Http1Connection` reads and refuses them, then each request handed to the pipeline.

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

use crate::headers::Headers;
use crate::io::{Body, Framing, Input};
use crate::pipeline::{self, Client, Exchange, Incoming};
use crate::request::{self, HeadError, RequestHead};
use crate::response::{self, Mode};
use crate::runtime::Runtime;

/// Accepts connections until the listener fails.
pub async fn serve(listener: TcpListener, runtime: Arc<Runtime>) -> std::io::Result<()> {
    loop {
        let (stream, peer) = listener.accept().await?;
        let runtime = runtime.clone();
        tokio::spawn(async move {
            connection(runtime, stream, peer).await;
        });
    }
}

/// What Helidon answers when it refuses a request itself: the status, `Date`,
/// `Connection: close` and an empty body.
async fn refuse(client: &mut Client, status: u16) {
    let mut headers = Headers::new();
    headers.add("Content-Length", "0");
    let head = response::helidon_head(status, &headers, false);
    let _ = client.out.write_all(&head).await;
    let _ = client.out.flush().await;
}

/// The request's framing as Helidon's `Http1Connection.route` decides it.
fn framing(headers: &Headers, max_entity: u64) -> Result<Framing, u16> {
    if headers.contains("Transfer-Encoding") {
        if headers.contains("Content-Length") {
            return Err(400);
        }
        let codings: Vec<String> = headers
            .all("Transfer-Encoding")
            .flat_map(|v| v.split(','))
            .map(|c| c.trim().to_ascii_lowercase())
            .collect();
        let chunked = codings.iter().filter(|c| *c == "chunked").count();
        if codings.is_empty() || codings.last().map(String::as_str) != Some("chunked") || chunked > 1 {
            return Err(400);
        }
        if codings.len() > 1 {
            return Err(501);
        }
        return Ok(Framing::Chunked);
    }
    let mut values = headers.all("Content-Length");
    let Some(value) = values.next() else {
        return Ok(Framing::None);
    };
    if values.next().is_some() {
        return Err(400);
    }
    let length = content_length(value).ok_or(400u16)?;
    if length > max_entity {
        return Err(413);
    }
    Ok(if length == 0 {
        Framing::None
    } else {
        Framing::Length(length)
    })
}

fn content_length(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse::<i64>().ok().map(|v| v as u64)
}

/// Whether Helidon hands the request to r7's WebSocket upgrader (`Http1Connection.handle`).
fn takes_upgrade(headers: &Headers) -> bool {
    if headers.first("Upgrade") != Some("websocket") || headers.contains("Transfer-Encoding") {
        return false;
    }
    let mut values = headers.all("Content-Length");
    match values.next() {
        None => true,
        Some(value) => values.next().is_none() && content_length(value) == Some(0),
    }
}

async fn read_head(client: &mut Client, runtime: &Runtime) -> Option<Result<RequestHead, u16>> {
    loop {
        match request::parse(client.input.data(), runtime.settings.head_limits) {
            Ok(head) => {
                client.input.consume(head.length);
                return Some(Ok(head));
            }
            Err(HeadError::Refuse(status)) => return Some(Err(status)),
            Err(HeadError::Incomplete) => match client.input.fill().await {
                Ok(true) => {}
                _ => return None,
            },
        }
    }
}

async fn connection(runtime: Arc<Runtime>, stream: TcpStream, peer: SocketAddr) {
    let _ = stream.set_nodelay(true);
    let (read, write) = stream.into_split();
    let mut client = Client {
        input: Input::new(read),
        out: write,
        peer: Some(peer),
    };
    let max_entity = runtime.settings.max_entity;
    let max_trailers = runtime.settings.head_limits.max_headers;
    loop {
        let head = match read_head(&mut client, &runtime).await {
            None => return,
            Some(Err(status)) => {
                refuse(&mut client, status).await;
                return;
            }
            Some(Ok(head)) => head,
        };
        let upgrade = takes_upgrade(&head.headers);
        let framing = if upgrade {
            Framing::None
        } else {
            match framing(&head.headers, max_entity) {
                Ok(framing) => framing,
                Err(status) => {
                    refuse(&mut client, status).await;
                    return;
                }
            }
        };
        let keep_alive = !head.headers.contains_token("Connection", "close");
        let expect_continue = !upgrade && head.headers.contains_token("Expect", "100-continue");
        let mode = if upgrade { Mode::Upgrade } else { Mode::Helidon };
        let incoming = Incoming {
            mode,
            method: head.method,
            raw_path: head.raw_path,
            query: head.query,
            headers: head.headers,
            body: Body::new(framing, max_entity, expect_continue, max_trailers),
            expect_continue,
        };
        let mut exchange = Exchange::new(incoming, keep_alive);
        pipeline::handle(&runtime, &mut exchange, &mut client).await;
        if let Some(tunnel) = exchange.tunnel.take() {
            pipeline::run_tunnel(tunnel, client).await;
            return;
        }
        if mode == Mode::Upgrade || exchange.aborted || !exchange.keep_open {
            let _ = client.out.shutdown().await;
            return;
        }
        if !exchange.body.consumed() && exchange.body.drain(&mut client.input, &mut client.out).await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> Headers {
        let mut h = Headers::new();
        for (n, v) in pairs {
            h.add(*n, *v);
        }
        h
    }

    #[test]
    fn framing_as_helidon_decides_it() {
        assert_eq!(
            framing(&headers(&[("Content-Length", "5")]), 10),
            Ok(Framing::Length(5))
        );
        assert_eq!(framing(&headers(&[("Content-Length", "+5")]), 10), Err(400));
        assert_eq!(framing(&headers(&[("Content-Length", "11")]), 10), Err(413));
        assert_eq!(
            framing(&headers(&[("Transfer-Encoding", "gzip, chunked")]), 10),
            Err(501)
        );
        assert_eq!(
            framing(&headers(&[("Transfer-Encoding", "chunked, gzip")]), 10),
            Err(400)
        );
        assert_eq!(
            framing(
                &headers(&[("Transfer-Encoding", "chunked"), ("Content-Length", "1")]),
                10
            ),
            Err(400)
        );
    }
}
