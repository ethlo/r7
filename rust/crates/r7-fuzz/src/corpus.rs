//! Seeds for each target, from the compat corpus.

use std::path::{Path, PathBuf};

pub const TARGETS: [&str; 5] = ["config", "request", "jwt", "paths", "journal"];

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

/// The seeds of a target, each as the target takes it (selector byte included).
pub fn seeds(target: &str) -> Vec<Vec<u8>> {
    let prefixed = |which: u8, inputs: Vec<Vec<u8>>| -> Vec<Vec<u8>> {
        inputs.into_iter().map(|i| [vec![which], i].concat()).collect()
    };
    match target {
        "config" => [prefixed(0, files("routes.yaml")), prefixed(1, files("server.yaml"))].concat(),
        "request" => requests(),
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
        "journal" => journals(),
        other => panic!("no fuzz target {other}"),
    }
}
