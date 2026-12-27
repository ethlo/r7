//! Hot reload of routes.yaml: settled changes go live whole, refused ones leave the routes.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use r7_config::server::ServerConfig;
use r7_server::reload::{self, Builder, Gateway};

fn routes(ids: &[&str]) -> String {
    let mut text = String::from("routes:\n");
    for id in ids {
        text.push_str(&format!(
            "  - id: {id}\n    match:\n      - PathPrefix: {{prefix: /{id}}}\n    upstream:\n      targets:\n        - url: http://127.0.0.1:9\n"
        ));
    }
    text
}

fn build() -> Builder {
    reload::builder(ServerConfig::default(), Arc::new(|_: &str| None))
}

fn ids(gateway: &Gateway) -> Vec<String> {
    gateway.current().routes.list.iter().map(|r| r.id.clone()).collect()
}

fn start(dir: &Path, first: &str) -> (Arc<Gateway>, std::path::PathBuf) {
    let file = dir.join("routes.yaml");
    std::fs::write(&file, first).unwrap();
    let runtime = build()(&file, first).unwrap();
    (Gateway::new(runtime), file)
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("r7-reload-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn a_settled_change_goes_live_and_a_refused_one_leaves_the_routes() {
    let dir = temp_dir("settled");
    let (gateway, file) = start(&dir, &routes(&["a"]));
    let watcher = reload::watch_every(
        gateway.clone(),
        file.clone(),
        build(),
        Duration::from_millis(20),
        Duration::from_millis(60),
    );
    let before = gateway.status().loaded_at;
    std::fs::write(&file, routes(&["a", "b"])).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(ids(&gateway), ["a"], "not before it has settled");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(ids(&gateway), ["a", "b"]);
    assert!(gateway.status().loaded_at > before);
    assert!(gateway.status().rejected_at.is_none());

    std::fs::write(&file, "routes:\n  - id: [\n").unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(ids(&gateway), ["a", "b"], "a file that does not load changes nothing");
    assert!(gateway.status().rejected_at.is_some());

    std::fs::remove_file(&file).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(ids(&gateway), ["a", "b"], "nor does a missing file");
    watcher.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_file_still_being_written_is_not_loaded_halfway() {
    let dir = temp_dir("halfway");
    let (gateway, file) = start(&dir, &routes(&["a"]));
    let watcher = reload::watch_every(
        gateway.clone(),
        file.clone(),
        build(),
        Duration::from_millis(20),
        Duration::from_millis(100),
    );
    // A writer that keeps changing the file faster than it settles: a prefix of the routes
    // list is valid YAML, and must never go live
    for n in 1..=5 {
        let names: Vec<String> = (0..n).map(|i| format!("r{i}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        std::fs::write(&file, routes(&names)).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(ids(&gateway), ["a"], "loaded while still changing");
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(ids(&gateway), ["r0", "r1", "r2", "r3", "r4"]);
    watcher.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_request_keeps_the_routes_it_came_under() {
    let dir = temp_dir("inflight");
    let (gateway, file) = start(&dir, &routes(&["a"]));
    let held = gateway.current();
    gateway.replace(build()(&file, &routes(&["b"])).unwrap());
    assert_eq!(held.routes.list[0].id, "a");
    assert_eq!(ids(&gateway), ["b"]);
    let _ = std::fs::remove_dir_all(&dir);
}
