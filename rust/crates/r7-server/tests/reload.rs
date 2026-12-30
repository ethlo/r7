//! Hot reload of routes.yaml: settled changes go live whole, refused ones leave the routes.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use r7_config::server::ServerConfig;
use r7_server::reload::{self, Builder, Gateway, Loaded};
use r7_server::runtime::Shared;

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
    reload::builder(ServerConfig::default(), Arc::new(|_: &str| None), Shared::default())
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

fn watch(gateway: &Arc<Gateway>, file: &Path, loaded: &str, settle_ms: u64) -> tokio::task::JoinHandle<()> {
    let modified = std::fs::metadata(file).unwrap().modified().ok();
    reload::watch_every(
        gateway.clone(),
        file.to_owned(),
        Loaded {
            modified,
            content: loaded.as_bytes(),
        },
        build(),
        Duration::from_millis(20),
        Duration::from_millis(settle_ms),
    )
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
    let watcher = watch(&gateway, &file, &routes(&["a"]), 60);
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

    std::fs::write(&file, routes(&["a", "b", "c"])).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(ids(&gateway), ["a", "b", "c"]);
    assert!(
        gateway.status().rejected_at.is_none(),
        "a load clears the refusal before it"
    );

    std::fs::remove_file(&file).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(ids(&gateway), ["a", "b", "c"], "nor does a missing file");
    watcher.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_file_still_being_written_is_not_loaded_halfway() {
    let dir = temp_dir("halfway");
    let (gateway, file) = start(&dir, &routes(&["a"]));
    let watcher = watch(&gateway, &file, &routes(&["a"]), 100);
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
async fn an_edit_made_while_starting_up_is_loaded() {
    let dir = temp_dir("startup");
    let (gateway, file) = start(&dir, &routes(&["a"]));
    // Startup read "a"; the file already says otherwise when the watcher begins
    std::fs::write(&file, routes(&["a", "late"])).unwrap();
    let watcher = watch(&gateway, &file, &routes(&["a"]), 60);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(ids(&gateway), ["a", "late"]);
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

#[tokio::test]
async fn a_reload_changes_the_window_of_a_route_that_has_counters() {
    let shared = Shared::default();
    let build = reload::builder(ServerConfig::default(), Arc::new(|_: &str| None), shared.clone());
    let text = |settings: &str| format!("{}    filters:\n      - SimpleMetrics: {settings}\n", routes(&["a"]));
    let first = build(Path::new("routes.yaml"), &text("{period: 10s, interval: 1s}")).unwrap();
    let gateway = Gateway::new(first);
    let bucket = shared.metrics.bucket("a", 10, Duration::from_secs(1));
    let changed = build(Path::new("routes.yaml"), &text("{period: 1h, interval: 1m}")).unwrap();
    assert_eq!(
        bucket.view("a").sparkline_data.metadata.capacity,
        10,
        "not before it is in service"
    );
    gateway.replace(changed);
    assert_eq!(bucket.view("a").sparkline_data.metadata.capacity, 60);
}
