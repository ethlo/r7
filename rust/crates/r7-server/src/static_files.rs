//! `StaticContent` (Java `StaticContentFactory` and `StaticFiles`): files from local
//! directories, the first that has one answering, with welcome files, a fallback file, conditional
//! requests by ETag and Last-Modified, and one byte range.

use std::collections::HashSet;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};

use crate::body::{BoxError, RtBody};
use crate::headers::Headers;

const NOSNIFF: &str = "nosniff";
const UNAVAILABLE: &str = "Static content directory unavailable";
const WELCOME_FILES: [&str; 4] = ["index.html", "index.htm", "default.html", "default.htm"];
const WELL_KNOWN: &str = ".well-known";
const CHUNK: usize = 64 * 1024;

static WARNED_UNLINKED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);
static WARNED_DENIED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

/// Once per directory, however many paths a client makes up
fn warn_once(set: &Mutex<Option<HashSet<PathBuf>>>, base: &Path, message: impl FnOnce() -> String) {
    if let Ok(mut set) = set.lock()
        && set.get_or_insert_with(HashSet::new).insert(base.to_path_buf())
    {
        tracing::warn!("{}", message());
    }
}

#[derive(Debug)]
pub struct StaticContent {
    directories: Vec<PathBuf>,
    follow_symlinks: bool,
    serve_hidden_files: bool,
    fallback: Option<String>,
}

/// What `StaticFiles.serve` answers with
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    /// Set on the response, in order
    pub headers: Vec<(&'static str, String)>,
    pub body: AnswerBody,
}

#[derive(Debug)]
pub enum AnswerBody {
    Empty,
    Bytes(&'static [u8]),
    /// `length` bytes of the open file from `offset`; none for `HEAD`
    File {
        file: std::fs::File,
        path: PathBuf,
        offset: u64,
        length: u64,
        head_only: bool,
    },
}

/// The request as the static answer sees it, after the upstream filters
pub struct Request<'a> {
    pub method: &'a str,
    /// The decoded path, as filters left it
    pub path: &'a str,
    /// The path the client sent, raw, with its query: where a redirect sends it
    pub client_target: String,
    pub headers: &'a Headers,
}

enum Failure {
    /// The gateway may not read it, under this directory
    Denied(PathBuf),
    /// Any other failure reading what was found
    Other,
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::PermissionDenied {
            Failure::Denied(PathBuf::new())
        } else {
            Failure::Other
        }
    }
}

/// `StaticServeRequest.isHidden`: a segment starting with '.', other than `.well-known`
pub fn is_hidden(relative: &str) -> bool {
    relative
        .split('/')
        .any(|segment| segment.starts_with('.') && segment != WELL_KNOWN)
}

impl StaticContent {
    pub fn new(
        directories: Vec<String>,
        follow_symlinks: bool,
        serve_hidden_files: bool,
        fallback: Option<String>,
    ) -> Self {
        Self {
            directories: directories.into_iter().map(PathBuf::from).collect(),
            follow_symlinks,
            serve_hidden_files,
            fallback,
        }
    }

    /// `StaticFiles.serve`: blocking file system work, so run off the async threads
    pub fn serve(&self, request: &Request<'_>) -> Answer {
        let mut headers = vec![("X-Content-Type-Options", NOSNIFF.to_owned())];
        if request.method != "GET" && request.method != "HEAD" {
            headers.push(("Allow", "GET, HEAD".to_owned()));
            return answer(405, headers, AnswerBody::Empty);
        }
        let relative = request.path.strip_prefix('/').unwrap_or(request.path);
        if !self.serve_hidden_files && is_hidden(relative) {
            return answer(404, headers, AnswerBody::Empty);
        }
        let served = self.serve_relative(request, relative, &mut headers);
        // A file that failed after the headers went to it: they were taken with it
        if served.is_err() && !headers.iter().any(|(name, _)| *name == "X-Content-Type-Options") {
            headers.insert(0, ("X-Content-Type-Options", NOSNIFF.to_owned()));
        }
        match served {
            Ok(answer) => answer,
            Err(Failure::Denied(path)) => {
                let base = self.base_of(&path);
                warn_once(&WARNED_DENIED, &base, || {
                    format!(
                        "Static content under {} is not readable by the user r7 runs as: {}. Make it readable to that user, e.g. chmod -R a+rX, or run the container as the owner.",
                        base.display(),
                        path.display()
                    )
                });
                answer(403, headers, AnswerBody::Empty)
            }
            Err(Failure::Other) => {
                // serveStatic: nothing went out yet, so r7 answers for itself
                headers.push(("Content-Type", "text/plain; charset=utf-8".to_owned()));
                answer(500, headers, AnswerBody::Bytes(b"Error serving static content"))
            }
        }
    }

    fn serve_relative(
        &self,
        request: &Request<'_>,
        relative: &str,
        headers: &mut Vec<(&'static str, String)>,
    ) -> Result<Answer, Failure> {
        let head_only = request.method == "HEAD";
        let mut present = false;
        let mut unlinked = false;
        let mut directory = false;
        for base in &self.directories {
            if !is_directory(base)? {
                // Momentarily missing, e.g. mid atomic swap: skipped, never masking the rest
                continue;
            }
            if is_unlinked(base) {
                warn_once(&WARNED_UNLINKED, base, || {
                    format!(
                        "Static content directory {} was deleted, but a mount still holds it (a bind mount of the directory itself, replaced on the host). Mount its parent directory instead, or restart to see the new one.",
                        base.display()
                    )
                });
                unlinked = true;
                continue;
            }
            present = true;
            let Some(resolved) = resolve(base, relative, self.follow_symlinks) else {
                continue;
            };
            let Some(attributes) = attributes(&resolved)? else {
                continue;
            };
            if attributes.is_file() {
                return serve_file(
                    request,
                    base,
                    &resolved,
                    self.follow_symlinks,
                    head_only,
                    std::mem::take(headers),
                );
            }
            if attributes.is_dir() {
                if !searchable(&resolved) {
                    return Err(Failure::Denied(resolved));
                }
                if !relative.is_empty() && !relative.ends_with('/') {
                    headers.push(("Location", with_trailing_slash(&request.client_target)));
                    return Ok(answer(302, std::mem::take(headers), AnswerBody::Empty));
                }
                if let Some(welcome) = welcome_file(&resolved, self.follow_symlinks)? {
                    return serve_file(
                        request,
                        base,
                        &welcome,
                        self.follow_symlinks,
                        head_only,
                        std::mem::take(headers),
                    );
                }
                directory = true;
            }
            // Anything else (a device node, a dangling link) is absent here: the next directory
        }
        let headers = std::mem::take(headers);
        Ok(if directory {
            answer(403, headers, AnswerBody::Empty)
        } else if !present && unlinked {
            answer(503, headers, AnswerBody::Bytes(UNAVAILABLE.as_bytes()))
        } else if !present {
            // Every directory momentarily missing: a clean 404, never a hang or a 500
            answer(404, headers, AnswerBody::Bytes(UNAVAILABLE.as_bytes()))
        } else if let Some(fallback) = &self.fallback {
            self.serve_fallback(request, fallback, head_only, headers)?
        } else {
            answer(404, headers, AnswerBody::Empty)
        })
    }

    fn serve_fallback(
        &self,
        request: &Request<'_>,
        fallback: &str,
        head_only: bool,
        headers: Vec<(&'static str, String)>,
    ) -> Result<Answer, Failure> {
        for base in &self.directories {
            let file = if is_directory(base)? && !is_unlinked(base) {
                resolve(base, fallback, self.follow_symlinks)
            } else {
                None
            };
            if let Some(file) = file
                && attributes(&file)?.is_some_and(|a| a.is_file())
            {
                return serve_file(request, base, &file, self.follow_symlinks, head_only, headers);
            }
        }
        Ok(answer(404, headers, AnswerBody::Empty))
    }

    /// The configured directory `file` lies under, for one warning per directory
    fn base_of(&self, file: &Path) -> PathBuf {
        let absolute = normalize(&absolute(file));
        self.directories
            .iter()
            .find(|base| absolute.starts_with(normalize(&absolute_of(base))))
            .cloned()
            .or_else(|| self.directories.first().cloned())
            .unwrap_or(absolute)
    }
}

fn answer(status: u16, headers: Vec<(&'static str, String)>, body: AnswerBody) -> Answer {
    Answer { status, headers, body }
}

fn absolute_of(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn absolute(path: &Path) -> PathBuf {
    absolute_of(path)
}

/// Java `Path.normalize`: `.` dropped, `..` taking the segment before it, lexically
fn normalize(path: &Path) -> PathBuf {
    let mut out: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) => {}
                _ => out.push(component),
            },
            other => out.push(other),
        }
    }
    out.iter().collect()
}

/// `StaticFiles.resolve`: the file `relative` names under `base`, or none when it would leave
/// the base or pass through a link that may not be followed. The base itself may be a link.
pub fn resolve(base: &Path, relative: &str, follow_symlinks: bool) -> Option<PathBuf> {
    if relative.contains('\0') {
        return None;
    }
    let root = normalize(&absolute_of(base));
    // Java's Path.resolve: an absolute path replaces the base, and then lies outside it
    let resolved = normalize(&root.join(relative));
    if !resolved.starts_with(&root) {
        return None;
    }
    if !follow_symlinks {
        let mut current = root.clone();
        for segment in resolved.strip_prefix(&root).ok()?.components() {
            current.push(segment);
            if std::fs::symlink_metadata(&current).is_ok_and(|m| m.file_type().is_symlink()) {
                return None;
            }
        }
    }
    Some(resolved)
}

/// Opens `file`, which [`resolve`] found under `base`. Without `follow_symlinks`, every
/// directory below the base and the file itself are opened without following a link, each
/// relative to the one opened before it, so a link swapped in after [`resolve`] looked fails
/// the open instead of serving what it points at. The base itself may be a link.
fn open(base: &Path, file: &Path, follow_symlinks: bool) -> io::Result<std::fs::File> {
    use rustix::fs::{Mode, OFlags};
    if follow_symlinks {
        return std::fs::File::open(file);
    }
    let root = normalize(&absolute_of(base));
    let relative = file
        .strip_prefix(&root)
        .map_err(|_| io::Error::from(io::ErrorKind::NotFound))?;
    let names: Vec<_> = relative.components().collect();
    let Some((last, directories)) = names.split_last() else {
        return Err(io::ErrorKind::NotFound.into());
    };
    let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut current = rustix::fs::open(&root, directory, Mode::empty())?;
    for name in directories {
        current = rustix::fs::openat(&current, name.as_os_str(), directory | OFlags::NOFOLLOW, Mode::empty())?;
    }
    let fd = rustix::fs::openat(
        &current,
        last.as_os_str(),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(std::fs::File::from(fd))
}

/// The attributes of `path`, following links; none when nothing is there. A path the gateway
/// may not look at is not taken for absent.
fn attributes(path: &Path) -> Result<Option<std::fs::Metadata>, Failure> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Err(Failure::Denied(path.to_path_buf())),
        Err(_) => Ok(None),
    }
}

fn is_directory(path: &Path) -> Result<bool, Failure> {
    Ok(attributes(path)?.is_some_and(|m| m.is_dir()))
}

/// Deleted, and reached only through a mount that still holds it
fn is_unlinked(directory: &Path) -> bool {
    std::fs::metadata(directory).is_ok_and(|m| m.nlink() == 0)
}

/// Java `Files.isExecutable` on a directory: whether the gateway may look inside it, as a
/// `stat` of an entry in it tells
fn searchable(directory: &Path) -> bool {
    match std::fs::metadata(directory.join(".")) {
        Err(e) => e.kind() != io::ErrorKind::PermissionDenied,
        Ok(_) => true,
    }
}

fn welcome_file(directory: &Path, follow_symlinks: bool) -> Result<Option<PathBuf>, Failure> {
    for welcome in WELCOME_FILES {
        let file = directory.join(welcome);
        if !follow_symlinks && std::fs::symlink_metadata(&file).is_ok_and(|m| m.file_type().is_symlink()) {
            continue;
        }
        if attributes(&file)?.is_some_and(|m| m.is_file()) {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

fn serve_file(
    request: &Request<'_>,
    base: &Path,
    file: &Path,
    follow_symlinks: bool,
    head_only: bool,
    mut headers: Vec<(&'static str, String)>,
) -> Result<Answer, Failure> {
    // Opened before anything is answered, HEAD included
    let opened = match open(base, file, follow_symlinks) {
        Ok(opened) => opened,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Err(Failure::Denied(file.to_path_buf())),
        // Replaced since it was resolved, by a link that may not be followed or by nothing
        Err(_) => return Ok(answer(404, headers, AnswerBody::Empty)),
    };
    // Size and time from the open handle, so they describe the file served even if the path is
    // replaced (an atomic rename, a swapped link) in between
    let own = opened.metadata().map_err(|e| denied_at(e, file))?;
    if !own.is_file() {
        return Ok(answer(404, headers, AnswerBody::Empty));
    }
    let size = own.len();
    let modified = own
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64);
    let etag = format!("\"{size:x}-{modified:x}\"");
    set(&mut headers, "Content-Type", content_type(file).to_owned());
    set(&mut headers, "ETag", etag.clone());
    set(&mut headers, "Last-Modified", http_date(modified));
    set(&mut headers, "Accept-Ranges", "bytes".to_owned());

    if precondition_failed(request.headers, &etag, modified) {
        return Ok(answer(412, headers, AnswerBody::Empty));
    }
    if not_modified(request.headers, &etag, modified) {
        return Ok(answer(304, headers, AnswerBody::Empty));
    }
    // Defined for GET alone (RFC 9110 §14.2)
    let range = request.headers.first("Range").filter(|_| !head_only);
    let if_range = request.headers.first("If-Range");
    let (status, offset, length) = match range {
        Some(range) if if_range.is_none_or(|t| t == etag) => match parse_range(range, size) {
            None => (200, 0, size),
            Some(None) => {
                set(&mut headers, "Content-Range", format!("bytes */{size}"));
                return Ok(answer(416, headers, AnswerBody::Empty));
            }
            Some(Some((offset, length))) => {
                set(
                    &mut headers,
                    "Content-Range",
                    format!("bytes {offset}-{}/{size}", offset + length - 1),
                );
                (206, offset, length)
            }
        },
        _ => (200, 0, size),
    };
    set(&mut headers, "Content-Length", length.to_string());
    Ok(answer(
        status,
        headers,
        AnswerBody::File {
            file: opened,
            path: file.to_path_buf(),
            offset,
            length,
            head_only,
        },
    ))
}

fn denied_at(e: io::Error, file: &Path) -> Failure {
    match Failure::from(e) {
        Failure::Denied(_) => Failure::Denied(file.to_path_buf()),
        other => other,
    }
}

/// `headers().set`: replaces a header of that name, case-insensitively
fn set(headers: &mut Vec<(&'static str, String)>, name: &'static str, value: String) {
    headers.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
    headers.push((name, value));
}

/// RFC 9110 §13.1.1, §13.1.4: If-Match wins when present; If-Unmodified-Since only without it
fn precondition_failed(headers: &Headers, etag: &str, modified: i64) -> bool {
    if headers.contains("If-Match") {
        // Compared strongly: a weak tag matches nothing
        return !entity_tags(headers, "If-Match").any(|tag| tag == "*" || tag == etag);
    }
    only_date(headers, "If-Unmodified-Since").is_some_and(|since| modified > since)
}

/// The date of a condition, which counts for nothing when it is no date or there are several
fn only_date(headers: &Headers, name: &str) -> Option<i64> {
    let mut lines = headers.all(name);
    let date = parse_http_date(lines.next()?);
    if lines.next().is_some() { None } else { date }
}

/// The tags a condition lists, over however many lines; a comma inside a quoted tag is part of it
fn entity_tags<'a>(headers: &'a Headers, name: &'a str) -> impl Iterator<Item = &'a str> {
    headers
        .all(name)
        .flat_map(|line| {
            let mut quoted = false;
            line.split(move |c| {
                quoted ^= c == '"';
                c == ',' && !quoted
            })
        })
        .map(crate::params::java_trim)
}

/// RFC 9110 §13.1.2-3: If-None-Match wins when present; If-Modified-Since only without it
fn not_modified(headers: &Headers, etag: &str, modified: i64) -> bool {
    if headers.contains("If-None-Match") {
        return entity_tags(headers, "If-None-Match")
            .any(|tag| tag == "*" || tag == etag || tag.strip_prefix("W/") == Some(etag));
    }
    if let Some(since) = only_date(headers, "If-Modified-Since") {
        return modified <= since;
    }
    false
}

/// `parseRange`: one `bytes=` range as (offset, length); `Some(None)` when it cannot be
/// satisfied; `None` when it is not a single byte range, which is served as a whole file
pub fn parse_range(header: &str, size: u64) -> Option<Option<(u64, u64)>> {
    let spec = header.strip_prefix("bytes=")?;
    if header.contains(',') {
        return None;
    }
    let spec = crate::params::java_trim(spec);
    let dash = spec.find('-')?;
    let first = crate::params::java_trim(&spec[..dash]);
    let last = crate::params::java_trim(&spec[dash + 1..]);
    let size = size as i64;
    if first.is_empty() {
        let suffix = java_long(last)?;
        if suffix <= 0 || size == 0 {
            return Some(None);
        }
        let length = suffix.min(size);
        return Some(Some(((size - length) as u64, length as u64)));
    }
    let start = java_long(first)?;
    if start < 0 || start >= size {
        return Some(None);
    }
    let end = if last.is_empty() {
        size - 1
    } else {
        java_long(last)?.min(size - 1)
    };
    if end < start {
        return None;
    }
    Some(Some((start as u64, (end - start + 1) as u64)))
}

/// `Long.parseLong`: an optional sign, ASCII digits only
fn java_long(text: &str) -> Option<i64> {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

pub fn content_type(file: &Path) -> &'static str {
    let name = file.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    let Some((_, extension)) = name.rsplit_once('.') else {
        return "application/octet-stream";
    };
    match extension.to_lowercase().as_str() {
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "json" | "map" => "application/json",
        "txt" => "text/plain",
        "xml" => "application/xml",
        "csv" => "text/csv",
        "md" => "text/markdown",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "pdf" => "application/pdf",
        "wasm" => "application/wasm",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "webmanifest" => "application/manifest+json",
        _ => "application/octet-stream",
    }
}

pub fn with_trailing_slash(target: &str) -> String {
    // A path sent as //docs would make Location: //docs/, which a browser reads as the host
    // "docs": the redirect keeps exactly one leading slash, on this origin
    let mut target = target;
    while target.starts_with("//") {
        target = &target[1..];
    }
    match target.find('?') {
        None => format!("{target}/"),
        Some(q) => format!("{}/{}", &target[..q], &target[q..]),
    }
}

const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Days since 1970-01-01 to (year, month 1-12, day 1-31)
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date as RFC 9110 §5.6.7 has it sent: IMF-fixdate
pub fn http_date(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    let (year, month, day) = civil(days);
    let weekday = DAYS[(days + 3).rem_euclid(7) as usize];
    format!(
        "{weekday}, {day:02} {} {year:04} {:02}:{:02}:{:02} GMT",
        MONTHS[month as usize - 1],
        time / 3600,
        time % 3600 / 60,
        time % 60
    )
}

/// A date in any form RFC 9110 §5.6.7 has a server read: the one in use, as `RFC_1123_DATE_TIME`
/// parses it (an optional day name that must fit the date, a one or two digit day, seconds
/// optional, and `GMT` or a `+HHMM` offset), and the obsolete RFC 850 and asctime ones
pub fn parse_http_date(text: &str) -> Option<i64> {
    parse_date(text, epoch_seconds(SystemTime::now()))
}

fn parse_date(text: &str, now: i64) -> Option<i64> {
    let (weekday, day, month, year, time, zone) = if let Some((name, rest)) = text.split_once(", ")
        && let Some(short) = name.strip_suffix("day")
    {
        // Sunday, 06-Nov-94 08:49:37 GMT
        let weekday = ["Mon", "Tues", "Wednes", "Thurs", "Fri", "Satur", "Sun"]
            .iter()
            .position(|d| *d == short)?;
        let (date, rest) = rest.split_once(' ')?;
        let (time, zone) = rest.split_once(' ')?;
        let (day, rest) = date.split_once('-')?;
        let (month, year) = rest.split_once('-')?;
        if day.len() != 2 || year.len() != 2 || zone != "GMT" {
            return None;
        }
        let two = year
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| year.parse::<i64>())?
            .ok()?;
        // The latest date with those last digits that is not more than 50 years ahead
        let (this_year, this_month, today) = civil(now.div_euclid(86_400));
        let limit = days_from_civil(this_year + 50, this_month, today) * 86_400 + now.rem_euclid(86_400);
        let year = this_year + 50 - (this_year + 50 - two).rem_euclid(100);
        let date = |year: i64| format!("{day} {month} {year:04} {time} GMT");
        let year = match parse_date(&date(year), now) {
            Some(at) if at <= limit => year,
            _ => year - 100,
        };
        return parse_date(&format!("{}, {}", DAYS[weekday], date(year)), now);
    } else if let Some((name, rest)) = text.split_once(' ')
        && let Some(weekday) = DAYS.iter().position(|d| *d == name)
    {
        // Sun Nov  6 08:49:37 1994
        let (month, rest) = rest.split_once(' ')?;
        let (day, rest) = rest.strip_prefix(' ').unwrap_or(rest).split_once(' ')?;
        let (time, year) = rest.split_once(' ')?;
        (Some(weekday), day, month, year, time, "GMT")
    } else {
        let (weekday, rest) = match text.split_once(", ") {
            Some((name, rest)) => (Some(DAYS.iter().position(|d| *d == name)?), rest),
            None => (None, text),
        };
        let mut parts = rest.split(' ');
        let fields = (
            parts.next()?,
            parts.next()?,
            parts.next()?,
            parts.next()?,
            parts.next()?,
        );
        if parts.next().is_some() {
            return None;
        }
        let (day, month, year, time, zone) = fields;
        (weekday, day, month, year, time, zone)
    };
    if !(1..=2).contains(&day.len()) || year.len() != 4 {
        return None;
    }
    let number = |s: &str| -> Option<u32> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()
    };
    let day = number(day)?;
    let month = MONTHS.iter().position(|m| *m == month)? as u32 + 1;
    let year = i64::from(number(year)?);
    let mut clock = time.split(':');
    let hour = clock.next().filter(|s| s.len() == 2).and_then(number)?;
    let minute = clock.next().filter(|s| s.len() == 2).and_then(number)?;
    let second = match clock.next() {
        Some(s) if s.len() == 2 => number(s)?,
        Some(_) => return None,
        None => 0,
    };
    if clock.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let month_days = match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day == 0 || day > month_days {
        return None;
    }
    let offset = match zone {
        "GMT" => 0,
        z if z.len() == 5 && z.is_ascii() && (z.starts_with('+') || z.starts_with('-')) => {
            let hours = i64::from(number(&z[1..3])?);
            let minutes = i64::from(number(&z[3..5])?);
            let sign = if z.starts_with('-') { -1 } else { 1 };
            sign * (hours * 3600 + minutes * 60)
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    if let Some(weekday) = weekday
        && (days + 3).rem_euclid(7) as usize != weekday
    {
        return None;
    }
    Some(days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second) - offset)
}

/// The body of a file answer: `length` bytes from `offset`, read in chunks; a file that shrank
/// fails the body, so the client sees it cut short
pub struct FileBody {
    file: Option<tokio::fs::File>,
    offset: u64,
    remaining: u64,
    seeked: bool,
    seek_started: bool,
    buffer: Vec<u8>,
}

impl FileBody {
    pub fn body(file: std::fs::File, offset: u64, length: u64) -> RtBody {
        RtBody::new(Self {
            file: Some(tokio::fs::File::from_std(file)),
            offset,
            remaining: length,
            seeked: offset == 0,
            seek_started: false,
            buffer: vec![0; CHUNK],
        })
    }
}

impl Body for FileBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = &mut *self;
        if this.remaining == 0 {
            this.file = None;
            return Poll::Ready(None);
        }
        let Some(file) = this.file.as_mut() else {
            return Poll::Ready(None);
        };
        if !this.seeked {
            if !this.seek_started {
                if let Err(e) = Pin::new(&mut *file).start_seek(io::SeekFrom::Start(this.offset)) {
                    return Poll::Ready(Some(Err(e.into())));
                }
                this.seek_started = true;
            }
            match Pin::new(&mut *file).poll_complete(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Some(Err(e.into()))),
                Poll::Ready(Ok(_)) => this.seeked = true,
            }
        }
        let want = (this.remaining.min(CHUNK as u64)) as usize;
        let mut read = ReadBuf::new(&mut this.buffer[..want]);
        match Pin::new(&mut *file).poll_read(cx, &mut read) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e.into()))),
            Poll::Ready(Ok(())) => {
                let n = read.filled().len();
                if n == 0 {
                    this.file = None;
                    return Poll::Ready(Some(Err("File shrank while it was being served".into())));
                }
                this.remaining -= n as u64;
                Poll::Ready(Some(Ok(Frame::data(Bytes::copy_from_slice(read.filled())))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

/// Seconds since the epoch, for tests that fix a file's time
pub fn epoch_seconds(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_redirect_stays_on_this_origin() {
        assert_eq!(with_trailing_slash("/docs?a=1"), "/docs/?a=1");
        assert_eq!(with_trailing_slash("//docs"), "/docs/");
        assert_eq!(with_trailing_slash("///evil.example/x?y"), "/evil.example/x/?y");
    }

    #[test]
    fn a_file_that_cannot_be_read_is_answered_with_nosniff_still_on() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("r7-static-denied-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("secret.txt");
        std::fs::write(&file, "x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it anyway: nothing to see then
        if std::fs::File::open(&file).is_err() {
            let content = StaticContent::new(vec![root.display().to_string()], false, false, None);
            let headers = Headers::default();
            let answer = content.serve(&Request {
                method: "GET",
                path: "/secret.txt",
                client_target: "/secret.txt".to_owned(),
                headers: &headers,
            });
            assert_eq!(answer.status, 403);
            assert!(answer.headers.contains(&("X-Content-Type-Options", NOSNIFF.to_owned())));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_zone_that_is_not_ascii_is_no_date() {
        assert_eq!(parse_http_date("Thu, 01 Jan 2026 00:00:00 +1\u{e9}1"), None);
    }

    #[test]
    fn hidden_segments_but_not_well_known() {
        assert!(is_hidden(".env"));
        assert!(is_hidden("a/.git/config"));
        assert!(!is_hidden(".well-known/security.txt"));
        assert!(!is_hidden("a/b.c"));
        assert!(!is_hidden(""));
    }

    #[test]
    fn ranges_as_java_reads_them() {
        assert_eq!(parse_range("bytes=0-9", 100), Some(Some((0, 10))));
        assert_eq!(parse_range("bytes=-5", 100), Some(Some((95, 5))));
        assert_eq!(parse_range("bytes=90-", 100), Some(Some((90, 10))));
        assert_eq!(parse_range("bytes=+5-6", 100), Some(Some((5, 2))));
        assert_eq!(parse_range("bytes=100-", 100), Some(None));
        assert_eq!(parse_range("bytes=-0", 100), Some(None));
        assert_eq!(parse_range("bytes=5-3", 100), None);
        assert_eq!(parse_range("bytes=0-1,3-4", 100), None);
        assert_eq!(parse_range("items=0-1", 100), None);
        assert_eq!(parse_range("bytes=a-1", 100), None);
    }

    #[test]
    fn obsolete_dates_are_read_too() {
        let now = 1_798_500_000; // 2026
        let date = 784_111_777; // the example of RFC 9110
        assert_eq!(parse_date("Sun, 06 Nov 1994 08:49:37 GMT", now), Some(date));
        assert_eq!(parse_date("Sunday, 06-Nov-94 08:49:37 GMT", now), Some(date));
        assert_eq!(parse_date("Sun Nov  6 08:49:37 1994", now), Some(date));
        // Up to 50 years ahead, to the second
        assert_eq!(
            parse_date("Wednesday, 01-Jan-76 00:00:00 GMT", now),
            parse_date("Wed, 01 Jan 2076 00:00:00 GMT", now)
        );
        assert_eq!(
            parse_date("Friday, 31-Dec-76 00:00:00 GMT", now),
            parse_date("Fri, 31 Dec 1976 00:00:00 GMT", now)
        );
        assert_eq!(
            parse_date("Saturday, 01-Jan-77 00:00:00 GMT", now),
            parse_date("Sat, 01 Jan 1977 00:00:00 GMT", now)
        );
        for wrong in [
            "Monday, 06-Nov-94 08:49:37 GMT",
            "Sunday, 06-Nov-1994 08:49:37 GMT",
            "Sunday, 06-Nov-94 08:49:37 CET",
            "Sunday, 06-Nov-+4 08:49:37 GMT",
            "Mon Nov  6 08:49:37 1994",
            "Sun Nov  6 08:49:37 94",
            "Sun Nov   6 08:49:37 1994",
            "Sun Nov 6",
        ] {
            assert_eq!(parse_date(wrong, now), None, "{wrong}");
        }
    }

    #[test]
    fn http_dates_round_trip() {
        assert_eq!(http_date(1_767_225_600), "Thu, 01 Jan 2026 00:00:00 GMT");
        assert_eq!(parse_http_date("Thu, 1 Jan 2026 00:00:00 GMT"), Some(1_767_225_600));
        assert_eq!(parse_http_date("Thu, 01 Jan 2026 00:00:00 GMT"), Some(1_767_225_600));
        assert_eq!(parse_http_date("1 Jan 2026 01:00 +0100"), Some(1_767_225_600));
        assert_eq!(parse_http_date("Fri, 1 Jan 2026 00:00:00 GMT"), None);
        assert_eq!(parse_http_date("Thu, 1 Jan 2026 00:00:00 UTC"), None);
        assert_eq!(parse_http_date("31 Feb 2026 00:00:00 GMT"), None);
    }

    #[test]
    fn a_link_under_the_base_is_followed_only_when_allowed_but_the_base_may_be_one() {
        let root = std::env::temp_dir().join(format!("r7-static-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("release/sub")).unwrap();
        std::fs::write(root.join("release/sub/a.txt"), "a").unwrap();
        std::os::unix::fs::symlink(root.join("release"), root.join("current")).unwrap();
        std::os::unix::fs::symlink(root.join("release/sub"), root.join("release/linked")).unwrap();
        let base = root.join("current");
        assert!(
            resolve(&base, "sub/a.txt", false).is_some(),
            "the base itself may be a link"
        );
        assert!(resolve(&base, "linked/a.txt", false).is_none());
        assert!(resolve(&base, "linked/a.txt", true).is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_link_swapped_in_after_resolving_is_not_opened_unless_links_may_be_followed() {
        let root = std::env::temp_dir().join(format!("r7-static-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("www/sub")).unwrap();
        std::fs::create_dir_all(root.join("outside")).unwrap();
        std::fs::write(root.join("outside/secret.txt"), "secret").unwrap();
        std::fs::write(root.join("www/sub/page.html"), "page").unwrap();
        // resolve() saw a directory and a file here; they are links out of the base now
        std::os::unix::fs::symlink(root.join("outside"), root.join("www/assets")).unwrap();
        std::os::unix::fs::symlink(root.join("outside/secret.txt"), root.join("www/sub/index.html")).unwrap();
        let www = root.join("www");
        assert!(open(&www, &www.join("assets/secret.txt"), false).is_err());
        assert!(open(&www, &www.join("sub/index.html"), false).is_err());
        assert!(open(&www, &www.join("assets/secret.txt"), true).is_ok());
        assert_eq!(
            std::io::read_to_string(open(&www, &www.join("sub/page.html"), false).unwrap()).unwrap(),
            "page"
        );
        // The base itself may be a link
        std::os::unix::fs::symlink(&www, root.join("current")).unwrap();
        let current = root.join("current");
        assert!(
            open(
                &current,
                &normalize(&absolute_of(&current)).join("sub/page.html"),
                false
            )
            .is_ok()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resolve_stays_under_the_base() {
        let base = std::env::temp_dir();
        assert!(resolve(&base, "a/../../etc/passwd", true).is_none());
        assert_eq!(resolve(&base, "a/./b", true).unwrap(), normalize(&base.join("a/b")));
        assert!(resolve(&base, "a\0b", true).is_none());
        assert!(resolve(&base, "/etc/passwd", true).is_none());
    }
}
