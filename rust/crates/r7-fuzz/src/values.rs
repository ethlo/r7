//! The small parsers behind single values: what a proxy, a client or a config file writes, each held
//! to something that is true of every answer it may give.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use r7_config::cidr::CidrRange;
use r7_config::human_units;
use r7_server::headers::Headers;
use r7_server::params;
use r7_server::remote::RemoteAddressResolver;
use r7_server::static_files;

/// The parsers by number: the first byte of the input picks one.
pub const KINDS: u8 = 8;

pub fn values(data: &[u8]) {
    let Some((&which, rest)) = data.split_first() else {
        return;
    };
    if which % KINDS == 0 {
        return checkpoints(rest);
    }
    let Ok(text) = std::str::from_utf8(rest) else {
        return;
    };
    match which % KINDS {
        1 => units(text),
        2 => range(text),
        3 => forwarded(text),
        4 => cookies(text),
        5 => files(text),
        6 => dates(text),
        _ => interpolated(text),
    }
}

/// What is read from a checkpoint file is written so that it reads the same.
fn checkpoints(bytes: &[u8]) {
    use r7_journal::progress::Checkpoints;
    if let Ok(read) = Checkpoints::parse(bytes) {
        assert_eq!(Checkpoints::parse(&read.to_json()).as_ref(), Ok(&read));
    }
}

fn units(text: &str) {
    if let Ok(duration) = human_units::parse_duration(text) {
        let shown = human_units::format_duration(duration);
        assert_eq!(human_units::parse_duration(&shown).ok(), Some(duration), "{shown}");
    }
    if let Ok(size) = human_units::parse_size(text) {
        let shown = human_units::format_size(size);
        assert_eq!(human_units::parse_size(&shown).ok(), Some(size), "{shown}");
    }
}

/// A range has the address it is written with, and a URL's host is what r7 says of it.
fn range(text: &str) {
    if let Ok(range) = CidrRange::parse(text) {
        let address = text.split('/').next().and_then(r7_config::cidr::parse_literal);
        assert!(address.is_some_and(|a| range.contains(a)), "{text}");
    }
    let _ = r7_server::upstream::TargetAddress::of(text);
    let shown = r7_core::uri::redacted(text);
    assert!(
        !r7_core::uri::has_user_info(text) || r7_core::uri::has_user_info(&shown) && shown.contains("******@"),
        "{shown}"
    );
}

/// A client of a trusted proxy is never taken for a trusted one that the chain does not end in.
fn forwarded(text: &str) {
    let trusted = [CidrRange::parse("127.0.0.1/32"), CidrRange::parse("10.0.0.0/8")].map(|r| r.expect("a range"));
    let resolver = RemoteAddressResolver::new(trusted.to_vec());
    let mut headers = Headers::new();
    for (i, line) in text.split('\n').enumerate() {
        let (name, value) = match line.strip_prefix('!') {
            Some(real) => ("X-Real-IP", real),
            None if i % 3 == 2 => ("x-forwarded-for", line),
            None => ("X-Forwarded-For", line),
        };
        headers.add(name, value);
    }
    let is_trusted = |a| trusted.iter().any(|r| r.contains(a));
    let named = resolver.resolve("127.0.0.1".parse().ok(), &headers).address;
    let chain: Vec<&str> = headers.all("X-Forwarded-For").flat_map(|l| l.split(',')).collect();
    if chain.iter().any(|entry| !entry.trim().is_empty()) {
        let hops: Vec<_> = chain.iter().map(|e| r7_config::cidr::parse_literal(e.trim())).collect();
        let client = hops
            .iter()
            .rev()
            .find(|hop| !hop.is_some_and(is_trusted))
            .unwrap_or(&hops[0]);
        assert_eq!(named, *client, "{headers:?}");
    }
    let stranger = "192.0.2.1".parse().ok();
    assert_eq!(
        resolver.resolve(stranger, &headers).address,
        stranger,
        "a stranger's word was taken"
    );
}

/// Of the cookies a client sent, only the one named changes.
fn cookies(text: &str) {
    let mut headers = Headers::new();
    for line in text.split('\n') {
        headers.add("Cookie", line);
    }
    let others = |headers: &Headers| {
        let mut all = params::cookies(headers);
        // One without a name is dropped, as a browser would not have sent it
        all.retain(|(name, _)| name != "session" && !name.is_empty());
        all
    };
    let before = others(&headers);
    let _ = params::all_cookies(&headers, "session", |_| true);
    params::remove_cookie(&mut headers, "session");
    assert_eq!(others(&headers), before);
    assert!(!params::all_cookies(&headers, "session", |_| true), "{headers:?}");
    assert_eq!(params::cookie(&params::cookies(&headers), "session"), None);
    params::set_cookie(&mut headers, "session", "mine");
    assert_eq!(others(&headers), before);
    assert!(params::all_cookies(&headers, "session", |v| v == "mine"), "{headers:?}");
}

/// A directory to serve, a file beside it, and links that lead out of it.
fn tree() -> &'static PathBuf {
    static TREE: OnceLock<PathBuf> = OnceLock::new();
    TREE.get_or_init(|| {
        let root = std::env::temp_dir().join(format!("r7-fuzz-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("www/a/b")).expect("created");
        for (file, content) in [
            ("secret", "OUTSIDE"),
            ("www/index.html", "in"),
            ("www/a/b/c.txt", "in"),
            ("www/.hidden", "HIDDEN"),
        ] {
            std::fs::write(root.join(file), content).expect("written");
        }
        std::os::unix::fs::symlink("..", root.join("www/a/up")).expect("linked");
        std::os::unix::fs::symlink("../secret", root.join("www/link")).expect("linked");
        root
    })
}

/// Whatever is asked for, and with whatever fields: nothing outside the directory, and no hidden file.
fn files(text: &str) {
    let root = tree().join("www");
    let content = static_files::StaticContent::new(vec![root.display().to_string()], false, false, None);
    let (path, fields) = text.split_once('\n').unwrap_or((text, ""));
    let mut headers = Headers::new();
    for (name, value) in ["Range", "If-Modified-Since", "If-Range", "If-None-Match"]
        .iter()
        .zip(fields.split('\n').filter(|f| !f.is_empty()))
    {
        headers.add(name, value);
    }
    let answer = content.serve(&static_files::Request {
        method: "GET",
        path,
        client_target: path.to_owned(),
        headers: &headers,
    });
    if let static_files::AnswerBody::File {
        file, offset, length, ..
    } = answer.body
    {
        use std::os::unix::fs::FileExt;
        let size = file.metadata().expect("a file").len();
        assert!(offset + length <= size, "{offset}+{length} of {size}");
        let mut all = vec![0; size as usize];
        file.read_exact_at(&mut all, 0).expect("read");
        assert_eq!(all, b"in", "{path}");
    }
}

fn dates(text: &str) {
    if let Some(seconds) = static_files::parse_http_date(text)
        && (0..=253_402_300_799).contains(&seconds)
    {
        let shown = static_files::http_date(seconds);
        assert_eq!(static_files::parse_http_date(&shown), Some(seconds), "{shown}");
    }
    for size in [0, 1, 2, 1000, 1 << 40] {
        if let Some(Some((offset, length))) = static_files::parse_range(text, size) {
            assert!(
                length > 0 && offset.checked_add(length).is_some_and(|end| end <= size),
                "{text} of {size}"
            );
        }
    }
}

/// A value put in for a reference is never read for references itself.
fn interpolated(text: &str) {
    let lookup = |name: &str| name.starts_with('A').then(|| "${B}".to_owned());
    let _ = r7_config::interpolate::interpolate(text, lookup);
    if !text.contains("${") {
        assert_eq!(
            r7_config::interpolate::interpolate(text, lookup).ok().as_deref(),
            Some(text)
        );
    }
}

/// Longer than a match may take, and far shorter than one without the budget would
const TOO_LONG: Duration = Duration::from_secs(2);

/// A pattern as the config takes it, a line end, and a text to look for it in: compiled or refused, and
/// matched in bounded time. What matches the whole input is also found in it.
pub fn regex(data: &[u8]) {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let (pattern, input) = text
        .split_once('\n')
        .unwrap_or((text, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa!"));
    let Ok(found) = r7_core::regex::compile(pattern) else {
        assert!(r7_core::regex::whole_input(pattern).is_err(), "{pattern}");
        return;
    };
    let whole = match r7_core::regex::whole_input(pattern) {
        Ok(whole) => whole,
        // Just below the engine's size limit without the anchors and above it with them
        Err(why) if why.contains("building NFA") => return,
        // The engine takes a condition on the whole match, `(?(0)a)`, only where nothing follows it but `\K`
        Err(why) if why.contains("Invalid back reference to group 0") => return,
        Err(why) => panic!("{pattern} compiles and is refused with its anchors: {why}"),
    };
    let started = Instant::now();
    let matched = whole.is_match(input);
    let seen = found.is_match(input);
    if matches!(matched, Ok(true)) {
        assert!(
            !matches!(seen, Ok(false)),
            "{pattern} takes all of {input} and is not in it"
        );
    }
    let _ = r7_core::filters::template::rewrite_parts(&found, input);
    assert!(started.elapsed() < TOO_LONG, "{pattern} took {:?}", started.elapsed());
}
