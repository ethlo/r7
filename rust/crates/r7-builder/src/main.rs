//! `r7-build`, the program of the builder image: a gateway with the plug-ins that
//! `/plugins/plugins.toml` lists, each line a crate as Cargo's `[dependencies]` names one.
//!
//! It writes one more crate into r7's own workspace, a `main` that registers every plug-in, and
//! builds that. So r7 and what it is made of keep the versions, the release profile and the
//! compiled dependencies of the published image, and only what a plug-in adds is new.

use std::fmt::Write;
use std::path::Path;
use std::process::{Command, ExitCode};

use toml::{Table, Value};

const PLUGINS: &str = "/plugins";
const FILE: &str = "plugins.toml";
/// r7's workspace, as the image has it
const WORKSPACE: &str = "/src/rust";
const OUT: &str = "/out";
/// The generated crate
const NAME: &str = "r7-with-plugins";

fn main() -> ExitCode {
    match run() {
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

    let target = host()?;
    // The tailer and reaper beside it are built already. They are named because Cargo chooses the
    // features of what they share for all it is asked to build: without them those crates would
    // be others than the compiled ones, and than those the profile was made of
    let status = Command::new("cargo")
        .current_dir(WORKSPACE)
        .args(["build", "--release", "--target", &target])
        .args(["-p", NAME, "-p", "r7-tailer", "-p", "r7-reaper"])
        .status()
        .map_err(|e| format!("cannot run cargo: {e}"))?;
    if !status.success() {
        return Err("the gateway did not build; the messages above say why".to_owned());
    }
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
    let mut plugins: Table = text.parse().map_err(|e| format!("{e}"))?;
    if plugins.is_empty() {
        return Err("it lists no plug-in".to_owned());
    }
    let mut calls = String::new();
    for (name, plugin) in &mut plugins {
        if name == "r7" {
            return Err("r7 is the gateway itself, not a plug-in".to_owned());
        }
        match plugin {
            Value::String(_) => {}
            Value::Table(plugin) => absolute(name, plugin, directory)?,
            _ => return Err(format!("{name} must be a version or a table with a path or git")),
        }
        // As a path in the program and not a variable of it, so that no name can clash
        let _ = writeln!(calls, "    ::{}::register(&mut gateway);", name.replace('-', "_"));
    }
    let names = plugins.keys().cloned().collect();
    plugins.insert(
        "r7".to_owned(),
        Value::Table(Table::from_iter([("path".to_owned(), Value::from("../r7"))])),
    );
    let manifest = Table::from_iter([
        (
            "package".to_owned(),
            Value::Table(Table::from_iter([
                ("name".to_owned(), Value::from(NAME)),
                ("version".to_owned(), Value::from("0.0.0")),
                ("edition".to_owned(), Value::from("2024")),
            ])),
        ),
        ("dependencies".to_owned(), Value::Table(plugins)),
        ("lints".to_owned(), Value::Table(Table::new())),
    ]);
    Ok(Generated {
        names,
        manifest: manifest.to_string(),
        main: format!(
            "fn main() -> std::process::ExitCode {{\n    let mut gateway = r7::Gateway::new();\n{calls}    gateway.run()\n}}\n"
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
        for name in ["geo_ip", "own", "third"] {
            assert!(
                generated
                    .main
                    .contains(&format!("    ::{name}::register(&mut gateway);\n"))
            );
        }
        let manifest: Table = generated.manifest.parse().expect("TOML");
        let dependencies = manifest["dependencies"].as_table().expect("a table");
        assert_eq!(dependencies["geo-ip"]["tag"].as_str(), Some("1.2"));
        assert_eq!(dependencies["third"].as_str(), Some("1"));
        assert_eq!(dependencies["r7"]["path"].as_str(), Some("../r7"));
        let own = dependencies["own"]["path"].as_str().expect("a path");
        assert_eq!(Path::new(own), example.canonicalize().expect("there"));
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
