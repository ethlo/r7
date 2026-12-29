//! The bodies of r7's fuzz targets. Each takes any bytes and must neither panic nor hang; the
//! cargo-fuzz targets in `rust/fuzz` call them, and `tests/corpus.rs` runs them over the compat
//! corpus on stable Rust, so a target that stops building or breaks on a seed fails CI.
//!
//! - [`config`]: routes.yaml and server.yaml as written by anyone, through the whole build.
//! - [`request`]: raw bytes on a connection to a gateway serving compat/http's routes.
//! - [`exchange`]: raw bytes from the client and raw bytes from the upstream, what each side then
//!   gets, and what the journal says of it.
//! - [`management`]: raw bytes to the gateway, then to its management port, and what that reports.
//! - [`jwt`]: JWKS documents, and tokens whose header and payload are fuzzed but signed, so the
//!   claim rules are reached and not only the signature check.
//! - [`paths`]: request-target decoding, the ambiguous-path guard and query strings.
//! - [`regex`]: patterns as the config takes them, and texts to match.
//! - [`values`]: the parsers of single values, from `X-Forwarded-For` to a tailer's checkpoints.
//! - [`journal`]: segments and entries of a journal, through the tailer to its lines and files.

pub mod corpus;
mod exchange;
mod gateway;
pub mod journal;
mod management;
mod tokens;
mod values;
mod wire;

pub use exchange::exchange;
pub use gateway::request;
pub use journal::journal;
pub use management::management;
pub use tokens::jwt;
pub use values::{regex, values};

use std::path::Path;

/// Every `${...}` reference resolves, so the build goes past the environment
fn env(name: &str) -> Option<String> {
    Some(match name {
        n if n.ends_with("PORT") => "8080".to_owned(),
        n if n.ends_with("DIR") => std::env::temp_dir().display().to_string(),
        _ => "value".to_owned(),
    })
}

/// routes.yaml or server.yaml, as the first byte picks: loaded, and built routes made runnable.
pub fn config(data: &[u8]) {
    let Some((&which, rest)) = data.split_first() else {
        return;
    };
    if which & 1 == 0 {
        let file = Path::new("routes.yaml");
        let Ok(text) = r7_core::check::decode(file, rest.to_vec()) else {
            return;
        };
        if let Ok(snapshot) = r7_core::build::build_from(file, &text, &env) {
            let _ = r7_server::runtime::Runtime::new(
                &r7_config::server::ServerConfig::default(),
                &snapshot,
                r7_server::runtime::Shared::default(),
            );
        }
    } else {
        let file = Path::new("server.yaml");
        let Ok(text) = r7_core::check::decode(file, rest.to_vec()) else {
            return;
        };
        let _ = r7_config::server::load(file, Some(&text), &env);
    }
}

/// The request target and query: decoded, checked, parsed and written back.
pub fn paths(data: &[u8]) {
    let Ok(target) = std::str::from_utf8(data) else {
        return;
    };
    let origin = r7_server::paths::origin_form(target);
    let (path, query) = origin.split_once('?').unwrap_or((origin, ""));
    let decoded = r7_server::paths::decode(path);
    let _ = r7_server::paths::check(&decoded);
    let mut query = r7_server::params::Query::parse(query);
    let _ = query.get_first("fuzz");
    query.add("fuzz", target);
    let again = r7_server::params::Query::parse(&query.to_query_string());
    assert_eq!(
        again.get_all("fuzz").last(),
        Some(target),
        "a value written into a query string reads back as it was"
    );
}

/// The bytes a compat/http `request.txt` stands for (compat/README.md): line breaks in the file
/// are layout, `\r`, `\n`, `\t`, `\\` and `\xHH` are the bytes. The request target's seeds.
pub fn script_bytes(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        match b {
            b'\n' | b'\r' => {}
            b'\\' if i < bytes.len() => {
                let next = bytes[i];
                i += 1;
                match next {
                    b'r' => out.push(b'\r'),
                    b'n' => out.push(b'\n'),
                    b't' => out.push(b'\t'),
                    b'x' => {
                        let hex = text.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok());
                        out.extend(hex);
                        i += 2;
                    }
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
    }
    out
}
