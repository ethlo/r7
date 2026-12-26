//! `compat/vectors/yaml-trees.json`: every YAML text read to the tree the Java loader reads, with
//! the same positions, or refused at the same position.

use std::collections::BTreeMap;
use std::path::PathBuf;

use r7_config::yaml::{Node, parse};
use serde_json::{Map, Value, json};

/// The refusals of invalid YAML that r7 words itself, rather than the parser.
const R7_WORDED: [&str; 3] = ["levels deep", "a number longer than", "is a version r7 does not read"];

fn vectors() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../compat/vectors/yaml-trees.json");
    // The nesting vectors are deeper than serde_json reads by default
    let text = std::fs::read_to_string(path).unwrap();
    let mut deserializer = serde_json::Deserializer::from_str(&text);
    deserializer.disable_recursion_limit();
    deserializer.into_iter::<Value>().next().unwrap().unwrap()
}

/// A node in the vectors' typed form.
fn typed(node: &Node) -> Value {
    match node {
        Node::Null => json!({ "null": null }),
        Node::Bool(b) => json!({ "bool": b }),
        Node::Int(v) => json!({ "int": v.to_string() }),
        Node::Long(v) => json!({ "long": v.to_string() }),
        Node::BigInt(v) => json!({ "bigint": v }),
        Node::Str(s) => json!({ "str": s }),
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
                // only the refusal is held to. r7's own limits are held to in full.
                if first.contains("invalid YAML: ") && !R7_WORDED.iter().any(|w| first.contains(w)) {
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
                let got_tree = doc.root.as_ref().map_or_else(|| json!({ "other": "MISSING: " }), typed);
                if got_tree != *expected_tree {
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
