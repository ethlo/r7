//! `compat/vectors/yaml-binding.json`: every kind of setting r7 has, bound from the same YAML
//! values as the Java loader binds them, to the same value or the same error line.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use r7_config::bind::{ConfigDuration, DataSize, HttpStatus, bind};
use r7_config::human_units::{format_duration, format_size};
use r7_config::source::Source;
use r7_config::yaml::parse;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

fn vectors() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../compat/vectors/yaml-binding.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[derive(Deserialize)]
struct Setting<T> {
    v: T,
}

#[derive(Deserialize)]
struct Primitive<T: Default> {
    #[serde(default)]
    v: T,
}

#[derive(Deserialize, Debug, Clone, Copy)]
#[allow(clippy::upper_case_acronyms)]
enum JournalLevel {
    NONE,
    METADATA,
    HEADERS,
    FULL,
}

#[derive(Deserialize, Debug, Clone, Copy)]
#[allow(non_camel_case_types, clippy::upper_case_acronyms)]
enum Strategy {
    ROUND_ROBIN,
}

#[derive(Deserialize)]
struct Inner {
    name: Option<String>,
    count: Option<i32>,
}

fn inner(value: &Inner) -> Value {
    json!({ "name": value.name, "count": value.count })
}

/// The value bound from `v: <yaml>`, or the error lines as Java prints them.
fn bound<T: DeserializeOwned>(yaml: &str) -> Result<T, String> {
    let text = format!("v: {yaml}\n");
    let document = parse(&text).map_err(|p| format!("{p:?}"))?;
    let root = document.root.clone().unwrap_or(r7_config::yaml::Node::Null);
    bind::<T>(&root).map_err(|e| {
        let source = Source::new(&document);
        e.in_file(Path::new("t.yaml"), |path| source.position(path))
            .lines()
            .join("\n")
    })
}

fn check<T: DeserializeOwned>(failures: &mut Vec<String>, vectors: &Value, kind: &str, render: impl Fn(T) -> Value) {
    for case in vectors[kind].as_array().unwrap() {
        let yaml = case["yaml"].as_str().unwrap();
        let got = bound::<T>(yaml).map(&render);
        let differs = match (&got, case.get("value"), case.get("error")) {
            (Ok(value), Some(expected), _) => value != expected,
            (Err(error), _, Some(expected)) => error != expected.as_str().unwrap(),
            _ => true,
        };
        if differs {
            failures.push(format!(
                "{kind} {yaml:?}: got {got:?}, expected {}",
                case.get("value").or(case.get("error")).unwrap()
            ));
        }
    }
}

#[test]
fn yaml_binding() {
    let v = vectors();
    let mut f = Vec::new();
    check(&mut f, &v, "Boolean", |s: Setting<Option<bool>>| json!(s.v));
    check(&mut f, &v, "boolean", |s: Primitive<bool>| json!(s.v));
    check(&mut f, &v, "Integer", |s: Setting<Option<i32>>| json!(s.v));
    check(&mut f, &v, "int", |s: Primitive<i32>| json!(s.v));
    check(&mut f, &v, "Long", |s: Setting<Option<i64>>| json!(s.v));
    check(&mut f, &v, "Double", |s: Setting<Option<f64>>| json!(s.v));
    check(&mut f, &v, "String", |s: Setting<Option<String>>| json!(s.v));
    check(&mut f, &v, "Duration", |s: Setting<Option<ConfigDuration>>| {
        json!(s.v.map(|d| format_duration(d.0)))
    });
    check(&mut f, &v, "DataSize", |s: Setting<Option<DataSize>>| {
        json!(s.v.map(|d| format_size(d.0)))
    });
    check(&mut f, &v, "JournalLevel", |s: Setting<Option<JournalLevel>>| {
        json!(s.v.map(|l| format!("{l:?}")))
    });
    check(&mut f, &v, "Strategy", |s: Setting<Option<Strategy>>| {
        json!(s.v.map(|l| format!("{l:?}")))
    });
    check(&mut f, &v, "HttpStatus", |s: Setting<Option<HttpStatus>>| {
        json!(s.v.map(|c| c.0))
    });
    check(&mut f, &v, "List<String>", |s: Setting<Option<Vec<String>>>| json!(s.v));
    check(&mut f, &v, "List<Integer>", |s: Setting<Option<Vec<i32>>>| json!(s.v));
    check(
        &mut f,
        &v,
        "Map<String,String>",
        |s: Setting<Option<BTreeMap<String, String>>>| json!(s.v),
    );
    check(&mut f, &v, "Mapping", |s: Setting<Option<Inner>>| {
        s.v.as_ref().map_or(Value::Null, inner)
    });
    check(&mut f, &v, "List<Mapping>", |s: Setting<Option<Vec<Inner>>>| {
        s.v.map_or(Value::Null, |items| Value::Array(items.iter().map(inner).collect()))
    });
    assert!(f.is_empty(), "{} cases differ:\n{}", f.len(), f.join("\n"));
}
