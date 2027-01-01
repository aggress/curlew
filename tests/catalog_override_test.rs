// acceptance: an override file adds a panel without a rebuild — the
// poller fetches it and the entity snapshot carries it. A separate binary
// because the catalog in force is a set-once global (as at boot).
#[path = "mods/alert.rs"]
mod alert;
#[path = "mods/burn.rs"]
mod burn;
#[path = "mods/cache.rs"]
mod cache;
#[path = "mods/catalog.rs"]
mod catalog;
#[path = "mods/config.rs"]
mod config;
#[path = "mods/db.rs"]
mod db;
#[path = "mods/discover.rs"]
mod discover;
#[path = "mods/logs.rs"]
mod logs;
#[path = "mods/narrate.rs"]
mod narrate;
#[path = "mods/notify.rs"]
mod notify;
#[path = "mods/pins.rs"]
mod pins;
#[path = "mods/poller.rs"]
mod poller;
#[path = "mods/prom.rs"]
mod prom;
#[path = "mods/pushover.rs"]
mod pushover;
#[path = "mods/report.rs"]
mod report;
#[path = "common/tmp.rs"]
mod tmp;

use std::sync::Arc;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn override_file_adds_a_panel_the_poller_fetches() {
    let dir = tmp::TmpDir::new("catover");
    let over = dir.join("catalog.toml");
    std::fs::write(&over, "[[panel]]\nid = \"host.load\"\ntitle = \"load\"\nkind = \"host\"\nexpr = 'node_load1{{host_match}}'\n").unwrap();
    // As main does at boot.
    let text = std::fs::read_to_string(&over).unwrap();
    catalog::set_current(catalog::build(Some(&text), "semconv").unwrap());

    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp() as f64;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"status": "success", "data": [
            {"__name__": "up", "job": "node", "instance": "web1:9100"}]})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "success", "data": {"resultType": "vector", "result": [{"metric": {}, "value": [now, "0"]}]}})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "success", "data": {"resultType": "matrix", "result": [
            {"metric": {"instance": "web1:9100"}, "values": [[now - 600.0, "0.5"], [now, "0.7"]]}]}})))
        .mount(&server)
        .await;
    let mut c = config::Config {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    };
    c.backends.metrics = server.uri();
    c.discovery.refresh = config::Dur::from_secs(1);
    let c = Arc::new(c);
    let db = Arc::new(db::Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let cache = Arc::new(cache::Cache::new());
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let p = poller::Poller::new(c, Arc::clone(&db), disc, Arc::clone(&cache), pover);
    p.pass().await.unwrap();
    let snap = cache.get();
    let web1 = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "web1")
        .unwrap();
    let ids: Vec<&str> = web1.panels.iter().map(|p| p.id.as_str()).collect();
    assert!(
        ids.contains(&"host.load"),
        "override panel fetched: {ids:?}"
    );
    assert!(ids.contains(&"host.cpu"), "defaults kept: {ids:?}");
    // this server answers no /api/v1/metadata, so the type
    // cross-check is skipped and no panel degrades.
    let disk = web1.panels.iter().find(|p| p.id == "host.disk").unwrap();
    assert_eq!(
        disk.series.threshold,
        Some(4.0),
        "missing metadata never degrades a panel"
    );
}
