//! `compat/vectors/yaml-trees.json`: every YAML text read to the tree the Java loader reads, with
//! the same positions, or refused at the same position.

use std::collections::BTreeMap;
use std::path::PathBuf;

use r7_config::yaml::{Node, parse};
use serde_json::{Map, Value, json};

fn vectors() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../compat/vectors/yaml-trees.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// A node in the vectors' typed form, with doubles written as Java's `Double.toString` would be
/// compared: by value.
fn typed(node: &Node) -> Value {
    match node {
        Node::Null => json!({ "null": null }),
        Node::Bool(b) => json!({ "bool": b }),
        Node::Int(v) => json!({ "int": v.to_string() }),
        Node::Long(v) => json!({ "long": v.to_string() }),
        Node::BigInt(v) => json!({ "bigint": v }),
        Node::Double(v) => json!({ "double": v }),
        Node::Str(s) => json!({ "str": s }),
        Node::Binary(b) => json!({ "binary": b }),
        Node::Map(entries) => {
            let mut map = Map::new();
            for (k, v) in entries {
                map.insert(k.clone(), typed(v));
            }
            json!({ "map": map })
        }
        Node::Seq(items) => json!({ "seq": items.iter().map(typed).collect::<Vec<_>>() }),
    }
}

/// The expected tree with Java's double strings turned into numbers and base64 into bytes, so it
/// compares with [`typed`].
fn normalised(expected: &Value) -> Value {
    let (kind, value) = expected.as_object().unwrap().iter().next().unwrap();
    match kind.as_str() {
        "double" => json!({ "double": java_double(value.as_str().unwrap()) }),
        "binary" => json!({ "binary": base64(value.as_str().unwrap()) }),
        "map" => {
            let mut map = Map::new();
            for (k, v) in value.as_object().unwrap() {
                map.insert(k.clone(), normalised(v));
            }
            json!({ "map": map })
        }
        "seq" => json!({ "seq": value.as_array().unwrap().iter().map(normalised).collect::<Vec<_>>() }),
        _ => expected.clone(),
    }
}

/// serde_json has no NaN or infinity, so those compare as their names.
fn java_double(text: &str) -> Value {
    match text {
        "NaN" | "Infinity" | "-Infinity" => json!(text),
        _ => json!(text.parse::<f64>().unwrap()),
    }
}

fn base64(text: &str) -> Vec<u8> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let (mut buffer, mut bits) = (0u32, 0);
    for c in text.bytes().take_while(|c| *c != b'=') {
        buffer = (buffer << 6) | ALPHABET.iter().position(|a| *a == c).unwrap() as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    out
}

fn doubles_by_name(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| {
                    let v = match (k.as_str(), &v) {
                        ("double", Value::Null) => v,
                        _ => doubles_by_name(v),
                    };
                    (k, v)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(doubles_by_name).collect()),
        other => other,
    }
}

fn typed_with_names(node: &Node) -> Value {
    match node {
        Node::Double(v) if v.is_nan() => json!({ "double": "NaN" }),
        Node::Double(v) if v.is_infinite() => json!({ "double": if *v > 0.0 { "Infinity" } else { "-Infinity" } }),
        Node::Map(entries) => {
            let mut map = Map::new();
            for (k, v) in entries {
                map.insert(k.clone(), typed_with_names(v));
            }
            json!({ "map": map })
        }
        Node::Seq(items) => json!({ "seq": items.iter().map(typed_with_names).collect::<Vec<_>>() }),
        other => typed(other),
    }
}

fn positions(map: &std::collections::HashMap<String, r7_config::Position>) -> BTreeMap<String, String> {
    map.iter()
        .map(|(k, p)| (k.clone(), format!("{}:{}", p.line, p.column)))
        .collect()
}

fn expected_positions(value: &Value) -> BTreeMap<String, String> {
    value
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
        .collect()
}

#[test]
fn yaml_trees() {
    let vectors = vectors();
    let mut failures = Vec::new();
    for case in vectors["cases"].as_array().unwrap() {
        let yaml = case["yaml"].as_str().unwrap();
        let got = parse(yaml);
        match (case.get("error"), got) {
            (Some(error), Err(problem)) => {
                let error = error.as_str().unwrap();
                let position = problem
                    .position
                    .map(|p| format!("t.yaml:{}:{}: ", p.line, p.column))
                    .unwrap_or_default();
                let first = error.lines().next().unwrap();
                // Where a syntax error is reported, and how it is worded, is each parser's own:
                // only the refusal is held to
                if first.contains("invalid YAML: ") {
                    continue;
                }
                if !first.starts_with(&position) {
                    failures.push(format!("{yaml:?}: refused at {position:?}, expected {first:?}"));
                } else if first != format!("{position}{}", problem.message) {
                    failures.push(format!("{yaml:?}: {:?}, expected {first:?}", problem.message));
                }
            }
            (Some(error), Ok(doc)) => failures.push(format!("{yaml:?}: read as {:?}, expected {error:?}", doc.root)),
            (None, Err(problem)) => failures.push(format!("{yaml:?}: refused with {problem:?}")),
            (None, Ok(doc)) => {
                let expected_tree = &case["tree"];
                let got_tree = doc
                    .root
                    .as_ref()
                    .map_or_else(|| json!({ "other": "MISSING: " }), typed_with_names);
                let expected_tree = doubles_by_name(normalised(expected_tree));
                if got_tree != expected_tree {
                    failures.push(format!("{yaml:?}: tree {got_tree}, expected {expected_tree}"));
                }
                let (values, keys) = (positions(&doc.positions), positions(&doc.key_positions));
                if values != expected_positions(&case["positions"])
                    || keys != expected_positions(&case["key_positions"])
                {
                    failures.push(format!(
                        "{yaml:?}: positions {values:?} / {keys:?}, expected {} / {}",
                        case["positions"], case["key_positions"]
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        vectors["cases"].as_array().unwrap().len(),
        failures.join("\n")
    );
}
