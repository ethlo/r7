//! Every YAML snippet in the user docs (`docs/`, `README.md` and the config editor's example) loads with the loader and the
//! validation r7 runs at startup. A snippet that no longer loads is a doc that no longer tells
//! the truth.
//!
//! What a snippet is checked as is written in its fence:
//!
//! - ```` ```yaml title="server.yaml" ````: the whole of that file, one of [`FILES`]. The title is
//!   also the file name the docs site shows above the snippet.
//! - ```` ```yaml ```` with no title: part of a `routes.yaml`, either top-level keys (`routes`,
//!   `filters`, ...) or the keys of one route (`match`, `filters`, `journal`, ...), completed
//!   with [`PLACEHOLDER_ROUTE`] before it is loaded.
//! - `<!-- docs-check: skip -->` on the line right above the fence: not checked. For a snippet
//!   that is wrong on purpose; keep these rare, since nothing else stops them rotting.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use r7_core::check::{self, ROUTES_VARIABLE, SERVER_VARIABLE, VALID};

const ROUTES: &str = "routes.yaml";
const SERVER: &str = "server.yaml";
const TAILER: &str = "tailer.yaml";
/// The JVM sidecar's file: Rust has no reaper, so it is only parsed here.
const REAPER: &str = "reaper.yaml";
/// Docker's format, only parsed: the r7 files it mounts are checked in their own snippets.
const DOCKER_COMPOSE: &str = "docker-compose.yaml";
const FILES: [&str; 5] = [ROUTES, SERVER, TAILER, REAPER, DOCKER_COMPOSE];

/// Values for the `${VAR}` references the snippets make without a default.
const VARIABLES: [(&str, &str); 3] = [
    (
        "ALICE_HTPASSWD_ENTRY",
        "$2y$12$agcM9nDVmZGTJPT.ldejs.zoYitvQGSKw4FIG2Bt9bpsYf89eaeLG",
    ),
    (
        "BOB_HTPASSWD_ENTRY",
        "$2y$12$agcM9nDVmZGTJPT.ldejs.zoYitvQGSKw4FIG2Bt9bpsYf89eaeLG",
    ),
    (
        "R7_FINGERPRINT_KEY",
        "docs-check-fingerprint-key-of-at-least-32-characters",
    ),
];

/// Directories the snippets name that a filter requires to exist, as a real deployment has
/// them. Each is swapped for one the test creates.
const HOST_DIRECTORIES: [&str; 4] = [
    "/var/www/html/",
    "/srv/site/assets/",
    "/srv/common/assets/",
    // The config editor's example
    "/var/www/frontend/",
];

const ROOT_KEYS: [&str; 5] = ["version", "filters", "upstream", "routes", "unrouted"];
const ROUTE_KEYS: [&str; 5] = ["id", "match", "upstream", "filters", "journal"];

/// The route an untitled snippet's route keys go into, by key, and the one route of the
/// routes.yaml a server.yaml snippet is checked beside.
const PLACEHOLDER_ROUTE: [(&str, &str); 3] = [
    ("id", "id: docs-example\n"),
    ("match", "match:\n  - PathPrefix:\n      prefix: /\n"),
    ("upstream", "upstream:\n  targets:\n    - url: http://127.0.0.1:9\n"),
];

#[derive(Debug)]
struct Snippet {
    source: String,
    line: usize,
    title: Option<String>,
    yaml: String,
}

impl std::fmt::Display for Snippet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.source, self.line)
    }
}

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("the repository")
}

fn snippets() -> Vec<Snippet> {
    let root = repository();
    let mut sources = vec![root.join("README.md")];
    let mut docs = Vec::new();
    let mut pending = vec![root.join("docs")];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).expect("docs/") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|e| e == "md") {
                docs.push(path);
            }
        }
    }
    docs.sort();
    sources.extend(docs);
    let mut snippets: Vec<Snippet> = sources.iter().flat_map(|source| read(&root, source)).collect();
    // What the config editor opens with is a whole routes.yaml, and a doc as much as any page
    let example = "r7-editor/example-config.yaml";
    snippets.push(Snippet {
        source: example.to_owned(),
        line: 1,
        title: Some(ROUTES.to_owned()),
        yaml: std::fs::read_to_string(root.join(example)).expect("the editor's example"),
    });
    snippets
}

/// A fence's opening line: its indent, its fence characters, its language and the rest.
fn opening(line: &str) -> Option<(usize, &str, &str, &str)> {
    let indent = line.len() - line.trim_start().len();
    let rest = &line[indent..];
    let mark = rest.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let fence_len = rest.chars().take_while(|c| *c == mark).count();
    if fence_len < 3 {
        return None;
    }
    let (fence, after) = rest.split_at(fence_len);
    let after = after.trim_start();
    let language_len = after
        .find(|c: char| c == '`' || c.is_whitespace())
        .unwrap_or(after.len());
    let (language, attributes) = after.split_at(language_len);
    (!attributes.contains('`') || mark == '~').then_some((indent, fence, language, attributes))
}

fn title(attributes: &str) -> Option<String> {
    let start = attributes.find("title=\"")? + "title=\"".len();
    let end = attributes[start..].find('"')?;
    Some(attributes[start..start + end].to_owned())
}

fn skipped(line: &str) -> bool {
    let line = line.trim();
    line.strip_prefix("<!--")
        .and_then(|l| l.strip_suffix("-->"))
        .and_then(|l| l.trim_start().strip_prefix("docs-check:"))
        .is_some_and(|l| {
            let l = l.trim_start();
            l.strip_prefix("skip")
                .is_some_and(|r| !r.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
        })
}

fn read(root: &Path, source: &Path) -> Vec<Snippet> {
    let text = std::fs::read_to_string(source).expect("a docs page");
    let lines: Vec<&str> = text.lines().collect();
    let name = source
        .strip_prefix(root)
        .expect("in the repository")
        .display()
        .to_string();
    let mut snippets = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let Some((indent, fence, language, attributes)) = opening(lines[i]) else {
            i += 1;
            continue;
        };
        let skip = i > 0 && skipped(lines[i - 1]);
        let start = i + 1;
        let closing = |line: &str| {
            let t = line.trim();
            t.starts_with(fence) && t.chars().all(|c| fence.starts_with(c))
        };
        let mut body = String::new();
        i += 1;
        while i < lines.len() && !closing(lines[i]) {
            let line = lines[i];
            let spaces = line.len() - line.trim_start_matches(' ').len();
            body.push_str(&line[spaces.min(indent)..]);
            body.push('\n');
            i += 1;
        }
        i += 1;
        if !skip && (language == "yaml" || language == "yml") {
            snippets.push(Snippet {
                source: name.clone(),
                line: start,
                title: title(attributes),
                yaml: body,
            });
        }
    }
    snippets
}

/// The snippet cut into its top-level keys, each with its lines; comments and blank lines go
/// with the key below them, or the last one at the end. Indented and indentless block styles
/// both, as the docs write YAML; a flow mapping at the top is not looked into.
fn top_level(snippet: &Snippet) -> Result<Vec<(String, String)>, String> {
    let mut blocks: Vec<(String, String)> = Vec::new();
    let mut pending = String::new();
    for line in snippet.yaml.lines() {
        // Document markers carry nothing of the mapping, and the completed file is one document;
        // a node on the marker's own line would be dropped with it, so that form is refused
        if let Some(rest) = line.strip_prefix("---").or_else(|| line.strip_prefix("...")) {
            let rest = rest.trim();
            if rest.is_empty() || rest.starts_with('#') {
                continue;
            }
            if line.starts_with("--- ") || line.starts_with("... ") {
                return Err(format!(
                    "{snippet}: put the mapping on the line after the document marker"
                ));
            }
        }
        // A flow mapping at the top is a mapping this check would not see into
        if line.starts_with('{') {
            return Err(format!(
                "{snippet}: write the snippet in block style, or give it a title"
            ));
        }
        let filler = line.trim().is_empty() || line.trim_start().starts_with('#');
        // An indentless sequence (`filters:` then `- SimpleMetrics` at column 0) belongs to
        // the key above it
        let continues = line.starts_with(' ') || line.starts_with('-');
        if !filler && !continues {
            let key = line
                .split_once(':')
                .map(|(k, _)| k.trim().to_owned())
                .ok_or_else(|| format!("{snippet}: '{line}' is not a key of a mapping"))?;
            blocks.push((key, format!("{}{line}\n", std::mem::take(&mut pending))));
        } else if filler {
            pending.push_str(line);
            pending.push('\n');
        } else {
            let (_, block) = blocks
                .last_mut()
                .ok_or_else(|| format!("{snippet} is not a YAML mapping"))?;
            block.push_str(&std::mem::take(&mut pending));
            block.push_str(line);
            block.push('\n');
        }
    }
    if let Some((_, block)) = blocks.last_mut() {
        block.push_str(&pending);
    }
    Ok(blocks)
}

fn indented(text: &str, by: &str) -> String {
    text.lines()
        .map(|l| {
            if l.is_empty() {
                "\n".to_owned()
            } else {
                format!("{by}{l}\n")
            }
        })
        .collect()
}

/// A routes.yaml whose one route holds `route` (key, lines), the placeholder's keys filling in
/// what it lacks.
fn with_route(root: &str, route: &[(String, String)]) -> String {
    let mut keys: Vec<String> = PLACEHOLDER_ROUTE
        .iter()
        .filter(|(key, _)| !route.iter().any(|(k, _)| k == key))
        .map(|(_, lines)| (*lines).to_owned())
        .collect();
    keys.extend(route.iter().map(|(_, lines)| lines.clone()));
    let item = indented(&keys.concat(), "    ");
    format!("{root}routes:\n  - {}", item.trim_start())
}

/// The whole routes.yaml a routes snippet stands for: a titled one as written, an untitled one
/// completed. Top-level keys stay top-level, the keys of one route go into the placeholder route,
/// and a file without routes gets the placeholder route.
fn routes_file(snippet: &Snippet) -> Result<String, String> {
    if snippet.title.is_some() {
        return Ok(snippet.yaml.clone());
    }
    // As YAML first: completing works on lines and drops document markers, so a second
    // document or a syntax error must be caught here, as the loader would catch it
    parses(&snippet.yaml).map_err(|why| format!("{snippet}: {why}"))?;
    let blocks = top_level(snippet)?;
    // filters and upstream are keys of both: the root's in a snippet with a list of routes, the
    // placeholder route's in a fragment of one route
    let whole_file = blocks.iter().any(|(k, _)| k == "routes");
    let mut root = String::new();
    let mut route = Vec::new();
    for (key, lines) in blocks {
        let both = ROOT_KEYS.contains(&key.as_str()) && ROUTE_KEYS.contains(&key.as_str());
        if ROOT_KEYS.contains(&key.as_str()) && (!both || whole_file) {
            root.push_str(&lines);
        } else if ROUTE_KEYS.contains(&key.as_str()) {
            route.push((key, lines));
        } else {
            return Err(format!(
                "{snippet}: '{key}' is neither a routes.yaml key nor a route's. If the snippet is another file, say \
                 which with title=\"...\" on its fence (one of {FILES:?})"
            ));
        }
    }
    if !route.is_empty() && whole_file {
        return Err(format!("{snippet} mixes the keys of one route with a list of routes"));
    }
    Ok(if whole_file { root } else { with_route(&root, &route) })
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("r7-docs-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a temporary directory");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn variable(name: &str) -> Option<String> {
    VARIABLES.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_owned())
}

/// `r7 --validate-only` on `routes` and, when given, `server`; what it printed when it refused.
fn gateway(dir: &Path, routes: &str, server: Option<&str>) -> Result<(), String> {
    let mut routes = routes.to_owned();
    for host in HOST_DIRECTORIES {
        if routes.contains(host) {
            let local = dir.join(format!("host{host}"));
            std::fs::create_dir_all(&local).expect("a host directory");
            // What a `fallback` names must exist too
            std::fs::write(local.join("index.html"), "").expect("index.html");
            routes = routes.replace(host, &format!("{}/", local.display()));
        }
    }
    let mut files = HashMap::new();
    std::fs::write(dir.join(ROUTES), routes).expect("routes.yaml");
    files.insert(ROUTES_VARIABLE, dir.join(ROUTES).display().to_string());
    if let Some(server) = server {
        std::fs::write(dir.join(SERVER), server).expect("server.yaml");
        files.insert(SERVER_VARIABLE, dir.join(SERVER).display().to_string());
    }
    let outcome = check::run(&|name: &str| files.get(name).cloned(), &variable);
    (outcome.status == VALID)
        .then_some(())
        .ok_or(format!("{}{}", outcome.out, outcome.err))
}

fn tailer(dir: &Path, yaml: &str) -> Result<(), String> {
    let file = dir.join(TAILER);
    r7_config::tailer::load(&file, Some(yaml), &variable)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn parses(yaml: &str) -> Result<(), String> {
    r7_config::yaml::parse(yaml).map(|_| ()).map_err(|e| format!("{e:?}"))
}

fn check(snippet: &Snippet, dir: &Path) -> Result<(), String> {
    let placeholder = with_route("", &[]);
    match snippet.title.as_deref() {
        None | Some(ROUTES) => gateway(dir, &routes_file(snippet)?, None),
        Some(SERVER) => gateway(dir, &placeholder, Some(&snippet.yaml)),
        Some(TAILER) => tailer(dir, &snippet.yaml),
        Some(REAPER | DOCKER_COMPOSE) => parses(&snippet.yaml),
        Some(other) => Err(format!("titled {other}, a file no docs test checks; one of {FILES:?}")),
    }
}

/// `${NAME}` without a default, not escaped as `$${NAME}`.
fn required_variables(yaml: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut rest = yaml;
    while let Some(at) = rest.find("${") {
        let escaped = at > 0 && rest.as_bytes()[at - 1] == b'$';
        let after = &rest[at + 2..];
        if let Some(end) = after.find('}') {
            let name = &after[..end];
            if !escaped && !name.contains(':') {
                names.insert(name.to_owned());
            }
        }
        rest = after;
    }
    names
}

#[test]
fn every_docs_snippet_loads_as_r7_loads_it() {
    let snippets = snippets();
    for file in [None, Some(ROUTES), Some(SERVER), Some(TAILER)] {
        assert!(
            snippets.iter().any(|s| s.title.as_deref() == file),
            "no snippet titled {file:?}: is the docs folder where it was?"
        );
    }
    let mut failures = Vec::new();
    for (n, snippet) in snippets.iter().enumerate() {
        let dir = TempDir::new(&n.to_string());
        let missing: Vec<String> = required_variables(&snippet.yaml)
            .into_iter()
            .filter(|name| variable(name).is_none())
            .collect();
        if !missing.is_empty() {
            failures.push(format!("{snippet} uses {missing:?}; give each a value in VARIABLES"));
        }
        if let Err(why) = check(snippet, &dir.0) {
            failures.push(format!(
                "{snippet} ({}):\n{why}",
                snippet.title.as_deref().unwrap_or("part of routes.yaml")
            ));
        }
    }
    println!("{} snippets checked", snippets.len());
    assert!(
        failures.is_empty(),
        "{} of {} snippets fail:\n{}",
        failures.len(),
        snippets.len(),
        failures.join("\n")
    );
}

#[test]
fn completes_a_route_fragment_and_keeps_a_whole_file() {
    let fragment = Snippet {
        source: "t".into(),
        line: 1,
        title: None,
        yaml: "# a comment\nfilters:\n  - AddRequestHeader:\n      name: X\n      value: y\nid: mine\n".into(),
    };
    let file = routes_file(&fragment).unwrap();
    assert_eq!(
        file,
        "routes:\n  - match:\n      - PathPrefix:\n          prefix: /\n    upstream:\n      targets:\n        - url: \
         http://127.0.0.1:9\n    # a comment\n    filters:\n      - AddRequestHeader:\n          name: X\n          \
         value: y\n    id: mine\n"
    );
    let whole = Snippet {
        source: "t".into(),
        line: 1,
        title: None,
        yaml: "filters: []\nroutes: []\n".into(),
    };
    assert_eq!(routes_file(&whole).unwrap(), "filters: []\nroutes: []\n");
    let indentless = Snippet {
        source: "t".into(),
        line: 1,
        title: None,
        yaml: "---\nfilters:\n- SimpleMetrics\nid: mine\n".into(),
    };
    assert_eq!(
        routes_file(&indentless).unwrap(),
        "routes:\n  - match:\n      - PathPrefix:\n          prefix: /\n    upstream:\n      targets:\n        - url: \
         http://127.0.0.1:9\n    filters:\n    - SimpleMetrics\n    id: mine\n"
    );
    let two_documents = Snippet {
        source: "t".into(),
        line: 1,
        title: None,
        yaml: "version: 1\n---\nroutes: []\n".into(),
    };
    assert!(routes_file(&two_documents).is_err());
    for refused in ["--- {\"routez\": []}\n", "{\"routez\": []}\n"] {
        let snippet = Snippet {
            source: "t".into(),
            line: 1,
            title: None,
            yaml: refused.into(),
        };
        assert!(routes_file(&snippet).is_err(), "{refused}");
    }
    let root_only = Snippet {
        source: "t".into(),
        line: 1,
        title: None,
        yaml: "version: 1\n".into(),
    };
    assert!(
        routes_file(&root_only)
            .unwrap()
            .starts_with("version: 1\nroutes:\n  - id: docs-example\n")
    );
}
