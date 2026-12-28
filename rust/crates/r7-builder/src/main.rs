//! `r7-build`, the program of the builder image: an r7 whose gateway has the plug-ins that
//! `/plugins/plugins.toml` lists, each line a crate as Cargo's `[dependencies]` names one.
//!
//! It writes one more crate into r7's own workspace, a `main` that registers every plug-in, and
//! builds that. So r7 and what it is made of keep the versions, the release profile and the
//! compiled dependencies of the published image, and only what a plug-in adds is new. Where a
//! plug-in needs a newer version of something, it says which.
//!
//! `r7-build new <name>` writes a folder to start from: a plug-in crate with a filter and a test,
//! `plugins.toml`, a Dockerfile, a route and the rules in AGENTS.md.
//!
//! `r7-build test` runs the tests of each plug-in that `plugins.toml` names by `path`, against
//! this same r7: a plug-in's `r7::testing` is the gateway the image is built from.

use std::collections::BTreeSet;
use std::fmt::Write;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use toml::{Table, Value};

const PLUGINS: &str = "/plugins";
const FILE: &str = "plugins.toml";
/// r7's workspace, as the image has it
const WORKSPACE: &str = "/src/rust";
const OUT: &str = "/out";
/// The generated crate
const NAME: &str = "r7-with-plugins";
/// The beginning of the name of a plug-in's place in the workspace while its tests run
const TESTED: &str = "tested-plugin-";
/// Where `r7-build test` compiles: the template's Dockerfile mounts a cache there
const TEST_TARGET: &str = "/src/rust/target-test";

const USAGE: &str = "Usage: r7-build [test [cargo test arguments] | new <name>]\n  builds /out/r7 with the plug-ins of /plugins/plugins.toml\n  test        runs the tests of the plug-ins listed by path instead, as `test -- --nocapture`\n  new <name>  writes a plug-in to start from into /plugins, a crate named <name>\n";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let done = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => run(),
        ["test", ..] => test(&args[1..]),
        ["new", name] => new(name, Path::new(PLUGINS)),
        _ => {
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("r7-build: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let plugins = Path::new(PLUGINS);
    let file = plugins.join(FILE);
    let text = std::fs::read_to_string(&file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    let generated = generate(&text, plugins).map_err(|e| format!("{}: {e}", file.display()))?;
    let member = Path::new(WORKSPACE).join("crates").join(NAME);
    let written = std::fs::create_dir_all(member.join("src"))
        .and_then(|()| std::fs::write(member.join("Cargo.toml"), generated.manifest))
        .and_then(|()| std::fs::write(member.join("src/main.rs"), generated.main));
    written.map_err(|e| format!("cannot write {}: {e}", member.display()))?;

    let locked = locked()?;
    // Settles the versions: those Cargo.lock has, and what the plug-ins add
    cargo(&["metadata", "--format-version", "1"], Stdio::null())?;
    let given_up: Vec<_> = locked.difference(&self::locked()?).cloned().collect();
    if !given_up.is_empty() {
        println!(
            "r7-build: a plug-in needs other versions than the published image has of: {}",
            given_up.join(", ")
        );
    }

    let target = host()?;
    let build = ["build", "--locked", "--release", "--target", &target, "-p", NAME];
    cargo(&build, Stdio::inherit())?;
    let built = Path::new(WORKSPACE)
        .join("target")
        .join(&target)
        .join("release")
        .join(NAME);
    let out = Path::new(OUT).join("r7");
    std::fs::create_dir_all(OUT)
        .and_then(|()| std::fs::copy(built, &out))
        .map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    println!("{} has: {}", out.display(), generated.names.join(", "));
    Ok(())
}

/// The files of `r7-build new`, by where they go; `plugin/` is the crate's directory.
const TEMPLATE: [(&str, &str); 9] = [
    ("AGENTS.md", include_str!("../template/AGENTS.md")),
    ("CLAUDE.md", include_str!("../template/CLAUDE.md")),
    ("plugins.toml", include_str!("../template/plugins.toml")),
    ("Dockerfile", include_str!("../template/Dockerfile")),
    (".dockerignore", include_str!("../template/dockerignore")),
    ("config/routes.yaml", include_str!("../template/config/routes.yaml")),
    ("plugin/Cargo.toml", include_str!("../template/plugin/Cargo.toml")),
    ("plugin/src/lib.rs", include_str!("../template/plugin/src/lib.rs")),
    (
        "plugin/tests/filter.rs",
        include_str!("../template/plugin/tests/filter.rs"),
    ),
];

/// Rust's keywords, strict and reserved, none of which can name a crate.
const KEYWORDS: [&str; 51] = [
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false", "fn",
    "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "self", "static",
    "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while", "abstract", "become", "box", "do",
    "final", "gen", "macro", "override", "priv", "try", "typeof", "unsized", "virtual", "yield",
];

/// The names the template's code uses, from r7 and Rust's prelude, which its filter cannot also
/// take: `test-gateway` would make a second `TestGateway`, `string` would hide `String`.
const TAKEN: [&str; 20] = [
    "Answer",
    "ClientRequest",
    "Filter",
    "Gateway",
    "Deserialize",
    "TestGateway",
    "Config",
    "String",
    "Result",
    "Ok",
    "Err",
    "Option",
    "Some",
    "None",
    "Vec",
    "Box",
    "Default",
    "Clone",
    "Send",
    "Sync",
];

/// Writes the template into `directory` for a crate named `name`, changing no file there.
fn new(name: &str, directory: &Path) -> Result<(), String> {
    let starts = name.chars().next().is_some_and(|c| c.is_ascii_lowercase());
    let valid = name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !starts || !valid || name.ends_with('-') || name.contains("--") {
        return Err(format!(
            "'{name}' cannot name a plug-in crate: lower-case letters, digits and single dashes, from a letter, as tenant-gate"
        ));
    }
    if name == "r7" {
        return Err("r7 is the gateway itself, not a plug-in".to_owned());
    }
    // The template's Cargo.toml depends on these, and a crate cannot share a dependency's name
    if ["serde", "tokio"].contains(&name) {
        return Err(format!(
            "{name} is a crate the plug-in depends on: name the plug-in for what it does"
        ));
    }
    // The workspace a plug-in is tested in has r7's own crates by these names
    if name.starts_with("r7-") {
        return Err(format!(
            "{name}: r7- names r7's own crates; name the plug-in for what it does"
        ));
    }
    // The folders beside the crate's own
    if name == "config" {
        return Err("config is the folder of routes.yaml: name the plug-in for what it does".to_owned());
    }
    let crate_name = name.replace('-', "_");
    if KEYWORDS.contains(&crate_name.as_str()) {
        return Err(format!(
            "{crate_name} is a Rust keyword, which cannot name a crate: name the plug-in for what it does"
        ));
    }
    // tenant-gate: the crate tenant_gate, the filter TenantGate
    let filter: String = name
        .split('-')
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_ascii_uppercase().to_string() + chars.as_str()
            })
        })
        .collect();
    if TAKEN
        .iter()
        .any(|own| filter == *own || filter == format!("{own}Config"))
    {
        return Err(format!(
            "{filter} is a name the template's code uses already: name the plug-in for what it does"
        ));
    }
    if r7_core::filters::NAMES.contains(&filter.as_str()) {
        return Err(format!(
            "{filter} is a built-in filter's name, which a plug-in cannot take: name it for what it does"
        ));
    }
    // The images this builder is published with: a release's version, else main
    let tag = std::env::var("R7_VERSION")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "main".to_owned());
    let files: Vec<_> = TEMPLATE
        .iter()
        .map(|(path, text)| {
            let path = directory.join(path.replacen("plugin/", &format!("{name}/"), 1));
            let text = text
                .replace("{{name}}", name)
                .replace("{{crate}}", &crate_name)
                .replace("{{filter}}", &filter)
                .replace("{{tag}}", &tag);
            (path, text)
        })
        .collect();
    // A folder on the way that is a link would take the files elsewhere
    for (path, _) in &files {
        let mut folder = path.parent();
        while let Some(at) = folder.filter(|at| *at != directory) {
            if at.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(format!("{} is a link: start in an empty folder", at.display()));
            }
            folder = at.parent();
        }
    }
    // A link counts as there, even one that points nowhere, so nothing is written through it
    if let Some((there, _)) = files.iter().find(|(path, _)| path.symlink_metadata().is_ok()) {
        return Err(format!(
            "{} is there already: start in an empty folder",
            there.display()
        ));
    }
    for (path, text) in &files {
        let parent = path.parent().unwrap_or(directory);
        std::fs::create_dir_all(parent)
            .and_then(|()| {
                use std::io::Write;
                // Never over a file made since the check
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(path)?
                    .write_all(text.as_bytes())
            })
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    println!(
        "Wrote the plug-in {name} with the filter {filter}. Next:\n  docker build --target test .\n  docker build -t my-r7 .\nAGENTS.md has the rules and the rest of the commands."
    );
    Ok(())
}

/// Runs `cargo test` for each plug-in listed by path. Each becomes a member of r7's workspace for
/// it, so its dev-dependencies resolve there, and its `r7` is this one by the workspace's patch.
fn test(extra: &[String]) -> Result<(), String> {
    let plugins = Path::new(PLUGINS);
    let file = plugins.join(FILE);
    let text = std::fs::read_to_string(&file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    let local = local(&text, plugins).map_err(|e| format!("{}: {e}", file.display()))?;
    if local.is_empty() {
        return Err(format!(
            "{} lists no plug-in by path, and one from git is tested where it lives",
            file.display()
        ));
    }
    for (at, plugin) in local.iter().enumerate() {
        // A member by the workspace's crates/* glob; its own directory, so relative paths in its
        // tests start where they do on the author's machine
        let member = Path::new(WORKSPACE).join("crates").join(format!("{TESTED}{at}"));
        let _ = std::fs::remove_file(&member);
        std::os::unix::fs::symlink(&plugin.path, &member)
            .map_err(|e| format!("cannot link {}: {e}", member.display()))?;
    }
    // One run for each, with the features plugins.toml gives it, as the image is built with
    let mut failed = Vec::new();
    for plugin in &local {
        let mut args = vec!["test".to_owned(), "-p".to_owned(), plugin.package.clone()];
        args.extend(plugin.features.iter().cloned());
        // Apart from the release build's: a cache mount there keeps test builds between runs
        // without hiding what the image compiled
        args.extend(["--target-dir".to_owned(), TEST_TARGET.to_owned()]);
        args.extend(extra.iter().cloned());
        let status = Command::new("cargo")
            .current_dir(WORKSPACE)
            .args(&args)
            // The profile of the image's release build, which a test build has no use for
            .env_remove("RUSTFLAGS")
            .status()
            .map_err(|e| format!("cannot run cargo: {e}"))?;
        if !status.success() {
            failed.push(plugin.package.as_str());
        }
    }
    if !failed.is_empty() {
        return Err(format!(
            "the tests of {} failed; the messages above say which",
            failed.join(", ")
        ));
    }
    Ok(())
}

/// A plug-in listed by path.
#[derive(Debug, PartialEq)]
struct Local {
    package: String,
    path: std::path::PathBuf,
    /// Cargo's flags for the features plugins.toml gives it
    features: Vec<String>,
}

/// The plug-ins of `text` listed by path.
fn local(text: &str, directory: &Path) -> Result<Vec<Local>, String> {
    let plugins: Table = text.parse().map_err(|e| format!("{e}"))?;
    let mut local = Vec::new();
    for (name, plugin) in plugins {
        let Value::Table(mut plugin) = plugin else { continue };
        if plugin.get("path").is_none() {
            continue;
        }
        absolute(&name, &mut plugin, directory)?;
        let path = std::path::PathBuf::from(plugin.get("path").and_then(Value::as_str).unwrap_or_default());
        let manifest = std::fs::read_to_string(path.join("Cargo.toml"))
            .map_err(|e| format!("cannot read the Cargo.toml of {name}: {e}"))?;
        let manifest: Table = manifest.parse().map_err(|e| format!("the Cargo.toml of {name}: {e}"))?;
        let package = manifest
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
            .ok_or_else(|| format!("the Cargo.toml of {name} names no package"))?;
        let mut features = Vec::new();
        if plugin.get("default-features").and_then(Value::as_bool) == Some(false) {
            features.push("--no-default-features".to_owned());
        }
        let listed: Vec<_> = plugin
            .get("features")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !listed.is_empty() {
            features.extend(["--features".to_owned(), listed.join(",")]);
        }
        local.push(Local {
            package: package.to_owned(),
            path,
            features,
        });
    }
    Ok(local)
}

/// Runs Cargo in r7's workspace; what it says on standard error is for whoever builds the image.
fn cargo(args: &[&str], stdout: Stdio) -> Result<(), String> {
    let status = Command::new("cargo")
        .current_dir(WORKSPACE)
        .args(args)
        .stdout(stdout)
        .status()
        .map_err(|e| format!("cannot run cargo: {e}"))?;
    if !status.success() {
        return Err("r7 did not build; the messages above say why".to_owned());
    }
    Ok(())
}

/// Every crate of the workspace's Cargo.lock that comes from a registry or git, with its version.
fn locked() -> Result<BTreeSet<String>, String> {
    let file = Path::new(WORKSPACE).join("Cargo.lock");
    let text = std::fs::read_to_string(&file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    crates(&text).map_err(|e| format!("{}: {e}", file.display()))
}

fn crates(lock: &str) -> Result<BTreeSet<String>, String> {
    let lock: Table = lock.parse().map_err(|e| format!("{e}"))?;
    let packages = lock.get("package").and_then(Value::as_array);
    // The workspace's own crates have no source. The builder removes example-plugin, which would
    // otherwise be reported as given up on every build
    let named = |package: &Value| {
        let text = |key| package.get(key).and_then(Value::as_str);
        text("source")?;
        Some(format!("{} {}", text("name")?, text("version")?))
    };
    Ok(packages.into_iter().flatten().filter_map(named).collect())
}

/// The platform this compiler makes programs for.
fn host() -> Result<String, String> {
    let output = Command::new("rustc")
        .arg("-vV")
        .output()
        .map_err(|e| format!("cannot run rustc: {e}"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let host = text.lines().find_map(|line| line.strip_prefix("host: "));
    host.map(str::to_owned)
        .ok_or_else(|| "rustc does not say its host".to_owned())
}

#[derive(Debug)]
struct Generated {
    names: Vec<String>,
    manifest: String,
    main: String,
}

/// The crate for the plug-ins of `text`, whose relative paths start in `directory`.
fn generate(text: &str, directory: &Path) -> Result<Generated, String> {
    let plugins: Table = text.parse().map_err(|e| format!("{e}"))?;
    if plugins.is_empty() {
        return Err("it lists no plug-in".to_owned());
    }
    let mut calls = String::new();
    let mut dependencies = Table::from_iter([(
        "r7".to_owned(),
        Value::Table(Table::from_iter([("path".to_owned(), Value::from("../r7"))])),
    )]);
    let names = plugins.keys().cloned().collect();
    for (at, (name, plugin)) in plugins.into_iter().enumerate() {
        if name == "r7" {
            return Err("r7 is the gateway itself, not a plug-in".to_owned());
        }
        let mut plugin = match plugin {
            Value::String(version) => Table::from_iter([("version".to_owned(), Value::from(version))]),
            Value::Table(plugin) => plugin,
            _ => return Err(format!("{name} must be a version or a table with a path or git")),
        };
        absolute(&name, &mut plugin, directory)?;
        // A name of ours for it in the program: its own can be a keyword, or not that of its library
        plugin.entry("package").or_insert_with(|| Value::from(name));
        let _ = writeln!(calls, "    plugin_{at}::register(&mut gateway);");
        dependencies.insert(format!("plugin_{at}"), Value::Table(plugin));
    }
    let manifest = Table::from_iter([
        (
            "package".to_owned(),
            Value::Table(Table::from_iter([
                ("name".to_owned(), Value::from(NAME)),
                ("version".to_owned(), Value::from("0.0.0")),
                ("edition".to_owned(), Value::from("2024")),
            ])),
        ),
        ("dependencies".to_owned(), Value::Table(dependencies)),
        ("lints".to_owned(), Value::Table(Table::new())),
    ]);
    Ok(Generated {
        names,
        manifest: manifest.to_string(),
        main: format!(
            "#[global_allocator]\nstatic ALLOCATOR: r7::Allocator = r7::Allocator;\n\nfn main() -> std::process::ExitCode {{\n    let mut gateway = r7::Gateway::new();\n{calls}    gateway.run()\n}}\n"
        ),
    })
}

fn absolute(name: &str, plugin: &mut Table, directory: &Path) -> Result<(), String> {
    let Some(path) = plugin.get_mut("path") else {
        return Ok(());
    };
    let written = path
        .as_str()
        .ok_or_else(|| format!("the path of {name} must be a string"))?;
    let found = directory
        .join(written)
        .canonicalize()
        .map_err(|e| format!("the path of {name}, {written}: {e}"))?;
    if !found.join("Cargo.toml").is_file() {
        return Err(format!("the path of {name}, {written}, has no Cargo.toml"));
    }
    *path = Value::from(
        found
            .to_str()
            .ok_or_else(|| format!("the path of {name} is not UTF-8"))?,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_plugin_is_a_dependency_and_registered() {
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../example-plugin");
        let text = "geo-ip = { git = 'https://example.com/geo', tag = '1.2' }\nown = { path = '.', package = 'example-plugin' }\nthird = '1'\n";
        let generated = generate(text, &example).expect("three plug-ins");
        assert_eq!(generated.names, ["geo-ip", "own", "third"]);
        for at in 0..3 {
            let call = format!("    plugin_{at}::register(&mut gateway);\n");
            assert!(generated.main.contains(&call), "{}", generated.main);
        }
        let manifest: Table = generated.manifest.parse().expect("TOML");
        let dependencies = manifest["dependencies"].as_table().expect("a table");
        let of = |at: &str, key: &str| dependencies[at].get(key).and_then(Value::as_str);
        assert_eq!(of("plugin_0", "package"), Some("geo-ip"));
        assert_eq!(of("plugin_0", "tag"), Some("1.2"));
        assert_eq!(of("plugin_1", "package"), Some("example-plugin"));
        assert_eq!(of("plugin_2", "package"), Some("third"));
        assert_eq!(of("plugin_2", "version"), Some("1"));
        assert_eq!(of("r7", "path"), Some("../r7"));
        let own = of("plugin_1", "path").expect("a path");
        assert_eq!(Path::new(own), example.canonicalize().expect("there"));
    }

    #[test]
    fn a_new_plugin_is_written_once_with_its_names() {
        let dir = std::env::temp_dir().join(format!("r7-build-new-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        new("tenant-gate", &dir).expect("written");
        let lib = std::fs::read_to_string(dir.join("tenant-gate/src/lib.rs")).expect("there");
        assert!(lib.contains("pub struct TenantGate {") && lib.contains("const NAME: &'static str = \"TenantGate\";"));
        let test = std::fs::read_to_string(dir.join("tenant-gate/tests/filter.rs")).expect("there");
        assert!(test.contains("use tenant_gate::TenantGate;"));
        let plugins = std::fs::read_to_string(dir.join("plugins.toml")).expect("there");
        assert!(plugins.contains("tenant-gate = { path = \"tenant-gate\" }"));
        assert!(dir.join(".dockerignore").is_file() && dir.join("AGENTS.md").is_file());
        let all = TEMPLATE
            .iter()
            .map(|(path, _)| path.replacen("plugin/", "tenant-gate/", 1));
        for path in all {
            let text = std::fs::read_to_string(dir.join(&path)).expect("there");
            assert!(!text.contains("{{"), "{path} has a placeholder left");
        }
        let again = new("tenant-gate", &dir).expect_err("files are there");
        assert!(again.contains("is there already"), "{again}");
        let _ = std::fs::remove_dir_all(&dir);
        // A link that points nowhere is there too: nothing is written through it
        std::fs::create_dir_all(&dir).expect("made");
        std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join("AGENTS.md")).expect("linked");
        let linked = new("tenant-gate", &dir).expect_err("a link is there");
        assert!(
            linked.contains("is there already") && !dir.join("elsewhere").exists(),
            "{linked}"
        );
        // So does a folder on the way that is a link
        std::fs::remove_file(dir.join("AGENTS.md")).expect("removed");
        std::fs::create_dir_all(dir.join("elsewhere")).expect("made");
        std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join("config")).expect("linked");
        let linked = new("tenant-gate", &dir).expect_err("a folder is a link");
        assert!(linked.contains("is a link"), "{linked}");
        assert!(
            std::fs::read_dir(dir.join("elsewhere"))
                .expect("there")
                .next()
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_name_that_cannot_be_a_crate_is_refused() {
        for name in [
            "",
            "Tenant",
            "1gate",
            "tenant_gate",
            "gate-",
            "a--b",
            "r7",
            "r7-core",
            "r7-builder",
            "serde",
            "tokio",
            "config",
            "type",
            "filter",
            "answer-config",
            "rate-limiter",
            "test-gateway",
            "string",
            "result",
        ] {
            assert!(new(name, Path::new("/nonexistent")).is_err(), "{name}");
        }
    }

    #[test]
    fn only_plugins_by_path_are_tested() {
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../example-plugin");
        let text = "geo-ip = { git = 'https://example.com/geo', tag = '1.2' }\nown = { path = '.', default-features = false, features = ['a', 'b'] }\nthird = '1'\n";
        let local = local(text, &example).expect("one by path");
        let expected = Local {
            package: "example-plugin".to_owned(),
            path: example.canonicalize().expect("there"),
            features: ["--no-default-features", "--features", "a,b"]
                .map(str::to_owned)
                .to_vec(),
        };
        assert_eq!(local, vec![expected]);
    }

    #[test]
    fn the_versions_of_a_lock_file_are_read() {
        let registry = "source = 'registry+https://github.com/rust-lang/crates.io-index'";
        let lock = format!(
            "version = 4\n[[package]]\nname = 'a'\nversion = '1.0.0'\n{registry}\n[[package]]\nname = 'a'\nversion = '2.0.0'\n{registry}\n[[package]]\nname = 'example-plugin'\nversion = '0.1.0'\n"
        );
        let expected = ["a 1.0.0", "a 2.0.0"].map(str::to_owned);
        assert_eq!(crates(&lock), Ok(BTreeSet::from(expected)));
    }

    #[test]
    fn a_list_that_cannot_be_built_says_why() {
        for (text, problem) in [
            ("", "lists no plug-in"),
            ("r7 = '1'", "the gateway itself"),
            ("a = 1", "a must be a version or a table"),
            ("a = { path = 'nowhere' }", "the path of a, nowhere"),
            ("a = { path = 'src' }", "has no Cargo.toml"),
            ("a = {", "TOML parse error"),
        ] {
            let refused = generate(text, Path::new(env!("CARGO_MANIFEST_DIR"))).expect_err("refused");
            assert!(refused.contains(problem), "{refused}");
        }
    }
}
