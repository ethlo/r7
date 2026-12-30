//! Seeds for each target, from the compat corpus.

use std::path::{Path, PathBuf};

pub const TARGETS: [&str; 9] = [
    "config",
    "request",
    "exchange",
    "management",
    "jwt",
    "paths",
    "regex",
    "values",
    "journal",
];

fn compat() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../compat")
}

fn files_with(dir: &Path, wanted: &dyn Fn(&str) -> bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files_with(&path, wanted, out);
        } else if path.file_name().and_then(|n| n.to_str()).is_some_and(wanted) {
            out.push(path);
        }
    }
}

fn files(name: &str) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    files_with(&compat(), &|n| n == name, &mut found);
    found.sort();
    found.iter().filter_map(|f| std::fs::read(f).ok()).collect()
}

/// The compat/http scripts as the bytes they send.
pub fn requests() -> Vec<Vec<u8>> {
    files("request.txt")
        .iter()
        .map(|text| crate::script_bytes(&String::from_utf8_lossy(text)))
        .collect()
}

/// The segments of compat/journal and compat/outputs, sealed and active, and the entries of each.
fn journals() -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    for dir in ["journal", "outputs"] {
        files_with(&compat().join(dir), &|name| name.ends_with(".r7f"), &mut found);
    }
    found.sort();
    let mut out = Vec::new();
    for file in found {
        let read = r7_journal::read_segment(&file).expect("a segment");
        let entries = || read.records.iter().flat_map(|r| &r.entries);
        out.extend([false, true].map(|to_files| crate::journal::packed(entries(), to_files)));
        let mut segment = std::fs::read(&file).expect("read");
        segment.truncate(segment.iter().rposition(|&b| b != 0).map_or(0, |last| last + 1));
        out.extend([0, 1].map(|which| [&[which][..], &segment].concat()));
    }
    out
}

/// Each script behind an upstream that answers plainly, and one request behind each of some answers
/// an upstream should not give, or that r7 has to frame anew.
fn exchanges() -> Vec<Vec<u8>> {
    const ANSWERS: [&[u8]; 15] = [
        b"HTTP/1.1 600 X\r\nContent-Length: 0\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\nX-Trailer: t\r\n\r\n",
        b"HTTP/1.1 200 OK\r\n\r\nuntil the end",
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nContent-Length: 2, 2\r\nSet-Cookie: a=b\r\nSet-Cookie: c=d\r\n\r\nok",
        b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort",
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nokHTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nevil",
        b"HTTP/1.1 204 No Content\r\nContent-Length: 4\r\n\r\nbody",
        b"HTTP/1.1 304 Not Modified\r\nETag: \"x\"\r\nContent-Length: 4\r\n\r\n",
        b"HTTP/1.1 205 Reset Content\r\nContent-Length: 4\r\n\r\nbody",
        b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
        b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\nframes",
        b"HTTP/1.0 200 OK\r\nConnection: X-Secret, close\r\nX-Secret: s\r\n\r\nold",
        b"HTTP/1.1 500 \xe9\r\nX-Bytes: \xff\xfe\r\nContent-Length: 0\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n",
    ];
    const ASKED: [&[u8]; 12] = [
        b"GET http://any.example.com?a=/b HTTP/1.1\r\nHost: any.example.com\r\n\r\n",
        b"OPTIONS * HTTP/1.1\r\nHost: any.example.com\r\n\r\n",
        b"CONNECT any.example.com:443 HTTP/1.1\r\nHost: any.example.com\r\n\r\n",
        b"CONNECT user:secret@h:80 HTTP/1.1\r\nHost: h\r\n\r\n",
        b"CONNECT /user@h HTTP/1.1\r\nHost: h\r\n\r\n",
        b"GET http://any.example.com HTTP/1.1\r\nHost: any.example.com\r\n\r\n",
        b"GET /echo/a?b=c HTTP/1.1\r\nHost: a\r\n\r\nGET /echo/b HTTP/1.1\r\nHost: a\r\n\r\n",
        b"HEAD /f/response HTTP/1.1\r\nHost: a\r\n\r\nGET /echo HTTP/1.1\r\nHost: a\r\n\r\n",
        b"POST /strip/x HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nsent\r\n0\r\n\r\n",
        b"GET /echo HTTP/1.1\r\nHost: a\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\nframes",
        b"GET /echo HTTP/1.0\r\nHost: a\r\nConnection: Upgrade, keep-alive\r\nUpgrade: websocket\r\n\r\nGET /echo HTTP/1.0\r\nHost: a\r\n\r\n",
        b"GET /echo?a[]={b}|^`\\ HTTP/1.1\r\nHost: a\r\n\r\nGET /echo HTTP/1.1\r\nHost: a b\r\n\r\n",
    ];
    let input = |answer: &[u8], asked: &[u8]| {
        let length = u16::try_from(answer.len()).unwrap_or(u16::MAX);
        [&length.to_be_bytes()[..], answer, asked].concat()
    };
    let mut out: Vec<Vec<u8>> = requests().iter().map(|asked| input(b"", asked)).collect();
    out.extend(
        ANSWERS
            .iter()
            .flat_map(|answer| ASKED.iter().map(|asked| input(answer, asked))),
    );
    out.extend(ASKED.iter().map(|asked| input(b"", asked)));
    // Over the limit, and answered without a word as it is a HEAD
    let large = b"HEAD /echo HTTP/1.1\r\nHost: a\r\nContent-Length: 70000\r\n\r\n";
    out.push(input(b"", &[&large[..], &[b'x'; 70_000]].concat()));
    out
}

/// What compat/management asks and more of it, alone and after some of the scripts to the gateway.
fn managed() -> Vec<Vec<u8>> {
    const ASKED: [&[u8]; 8] = [
        b"GET / HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\n\r\nGET /health HTTP/1.1\r\nHost: 127.0.0.1:1\r\n\r\n",
        b"GET /metrics HTTP/1.1\r\nHost: [::1]\r\n\r\nHEAD /ready HTTP/1.1\r\nHost: localhost\r\n\r\n",
        b"GET / HTTP/1.1\r\nHost: evil.example.com\r\n\r\n",
        b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1\r\n\r\nx",
        b"GET http://evil/ HTTP/1.1\r\nHost: localhost\r\n\r\n",
        b"OPTIONS * HTTP/1.0\r\n\r\n",
        b"GET /health HTTP/1.1\r\nHost: localhost :80\r\n\r\n",
        b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\nGET /health HTTP/1.1\r\nHost: localhost\r\n\r\n",
    ];
    let input = |traffic: &[u8], asked: &[u8]| {
        let length = u16::try_from(traffic.len()).unwrap_or(u16::MAX);
        [&length.to_be_bytes()[..], traffic, asked].concat()
    };
    let mut out: Vec<Vec<u8>> = requests()
        .iter()
        .step_by(4)
        .map(|traffic| input(traffic, ASKED[0]))
        .collect();
    out.extend(ASKED.iter().map(|asked| input(b"", asked)));
    out
}

/// The strings under `key`, however deep, in a file of compat/vectors.
fn vectors(file: &str, key: &str) -> Vec<String> {
    fn collect(value: &serde_json::Value, key: &str, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(fields) => {
                for (name, value) in fields {
                    match value.as_str() {
                        Some(text) if name == key => out.push(text.to_owned()),
                        _ => collect(value, key, out),
                    }
                }
            }
            serde_json::Value::Array(all) => all.iter().for_each(|value| collect(value, key, out)),
            _ => {}
        }
    }
    let text = std::fs::read(compat().join("vectors").join(file)).expect("vectors");
    let mut out = Vec::new();
    collect(&serde_json::from_slice(&text).expect("JSON"), key, &mut out);
    out
}

fn regexes() -> Vec<Vec<u8>> {
    let written = [
        "^/f/old/(?<id>\\d+)/(.*)\n/f/old/12/x",
        "(a+)+$\naaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa!",
        "(?=(a+))\\1b\naaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ];
    let vectors = vectors("regexes.json", "pattern")
        .into_iter()
        .map(|p| p + "\nab 12-_\u{e9}");
    vectors
        .chain(written.map(str::to_owned))
        .map(String::into_bytes)
        .collect()
}

fn values() -> Vec<Vec<u8>> {
    let written: [&[&str]; crate::values::KINDS as usize] = [
        &["#c\n0-1=-1\\:5\nopen.0 = 12:4\n", "a\\u00e9:b\\\n  c\r\n!d"],
        &["10ms", "5S", "3d", "8kb", "1024", "9223372036854775807"],
        &[
            "10.0.0.0/8",
            "2001:db8::/32",
            "::ffff:1.2.3.4",
            "http://u:p@h:80/a",
            "https://[::1]:443/",
        ],
        &["1.2.3.4, 10.0.0.1", "[::1]\n10.1.1.1", "!1.2.3.4", "unknown, 10.0.0.1"],
        &["a=1; session=x; b=2\nsession=\"y\"", " session = x;;=;a"],
        &[
            "/a/b/c.txt\nbytes=0-0",
            "/a/up/index.html",
            "/link",
            "/.hidden",
            "/../secret",
            "/a",
        ],
        &[
            "Tue, 29 Dec 2026 08:31:22 GMT",
            "bytes=1-",
            "bytes=-1",
            "9 Jan 2026 08:31 +0130",
        ],
        &["${A}/${B:c}", "$${A}", "${A:${B}}"],
    ];
    (0..)
        .zip(written)
        .flat_map(|(which, all)| all.iter().map(move |text| [&[which], text.as_bytes()].concat()))
        .collect()
}

/// The seeds of a target, each as the target takes it (selector byte included).
pub fn seeds(target: &str) -> Vec<Vec<u8>> {
    let prefixed = |which: u8, inputs: Vec<Vec<u8>>| -> Vec<Vec<u8>> {
        inputs.into_iter().map(|i| [vec![which], i].concat()).collect()
    };
    match target {
        "config" => [prefixed(0, files("routes.yaml")), prefixed(1, files("server.yaml"))].concat(),
        "request" => requests(),
        "exchange" => exchanges(),
        "management" => managed(),
        "jwt" => {
            let header = br#"{"alg":"ES256","kid":"k1","typ":"JWT"}"#;
            let payloads: [&[u8]; 4] = [
                br#"{"iss":"https://auth.example.com/realms/tenant-a","aud":"billing","sub":"s","exp":99999999999,"email":"a@example.com"}"#,
                br#"{"iss":"https://auth.example.com/realms/tenant-a","aud":["billing","x"],"sub":"s","exp":1e400}"#,
                br#"{"iss":"https://auth.example.com/realms/tenant-a","aud":"billing","sub":"s","exp":99999999999,"nbf":-1e30}"#,
                br#"{"iss":"https://auth.example.com/realms/tenant-a","iss":"x"}"#,
            ];
            let mut out: Vec<Vec<u8>> = payloads
                .iter()
                .map(|p| [&[1u8][..], header, &[0xFF], p].concat())
                .collect();
            out.push(
                [
                    &[0u8][..],
                    br#"{"keys":[{"kty":"EC","crv":"P-256","x":"AA","y":"AA"},{"kty":"RSA","n":"","e":"AQAB"}]}"#,
                ]
                .concat(),
            );
            out.push([&[2u8][..], b"Bearer a.b.c"].concat());
            out
        }
        "paths" => {
            let mut out: Vec<Vec<u8>> = [
                "/a/%2e%2E/b?x=%zz&y=%E2%82%AC",
                "http://h/p%2F..%5c?q",
                "/%C0%AF/%ED%A0%80",
                "?=&&=",
            ]
            .iter()
            .map(|s| s.as_bytes().to_vec())
            .collect();
            out.extend(
                requests()
                    .iter()
                    .filter_map(|r| r.split(|&b| b == b' ').nth(1).map(<[u8]>::to_vec)),
            );
            out
        }
        "regex" => regexes(),
        "values" => values(),
        "journal" => journals(),
        other => panic!("no fuzz target {other}"),
    }
}
