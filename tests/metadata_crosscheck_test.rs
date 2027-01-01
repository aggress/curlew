// a panel that declares a metric type the backend does not report
// degrades to a plain line (no threshold, no tone) with one warning, and
// the backend's /api/v1/metadata is read once, on the first pass — never
// re-read. A separate binary because the catalog in force is a set-once
// global (as at boot, like the catalog override test).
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
async fn type_mismatch_degrades_the_panel_to_a_plain_line() {
    let dir = tmp::TmpDir::new("catmeta");
    // node_disk_written_bytes_total is a counter in the backend; the
    // override declares gauge for it — a mismatch.
    let text = "[[panel]]\nid = \"host.disk\"\nmetric = \"node_disk_written_bytes_total\"\ntype = \"gauge\"\n";
    // As main does at boot.
    catalog::set_current(catalog::build(Some(text), "semconv").unwrap());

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
    // 50.0 exceeds host.disk's bad_at (20.0): a non-degraded panel would
    // be tone "bad" with threshold 4.0.
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "success", "data": {"resultType": "matrix", "result": [
            {"metric": {"instance": "web1:9100"}, "values": [[now - 600.0, "50.0"], [now, "50.0"]]}]}})))
        .mount(&server)
        .await;
    // Real Prometheus shape: data = {name: [{type, help, unit}]}.
    Mock::given(method("GET"))
        .and(path("/api/v1/metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "success", "data": {
            "node_disk_written_bytes_total": [{"type": "counter", "help": "Total number of bytes written.", "unit": ""}]}})))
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
    // the degraded set is computed once, from one metadata read —
    // the request count is the call counter (no fake-side recognition).
    p.pass().await.unwrap();
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(
        reqs.iter()
            .filter(|r| r.url.path() == "/api/v1/metadata")
            .count(),
        1,
        "metadata read once on the first pass"
    );
    p.pass().await.unwrap(); // second pass: the stored set applies, no re-read
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(
        reqs.iter()
            .filter(|r| r.url.path() == "/api/v1/metadata")
            .count(),
        1,
        "the degraded set is stored; a later pass neither re-reads nor recomputes"
    );

    let snap = cache.get();
    let web1 = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "web1")
        .unwrap();
    // The mismatching panel is a plain line: no threshold, no tone.
    let disk = web1.panels.iter().find(|p| p.id == "host.disk").unwrap();
    assert!(
        disk.series.threshold.is_none(),
        "degraded panel keeps no threshold: {:?}",
        disk.series.threshold
    );
    assert_eq!(disk.series.threshold_label.as_deref(), None);
    assert_eq!(disk.tone, "", "degraded panel keeps no tone");
    // A panel whose metric is absent from the metadata is not a mismatch.
    let temp = web1.panels.iter().find(|p| p.id == "host.temp").unwrap();
    assert_eq!(
        temp.series.threshold,
        Some(68.0),
        "absent metric does not degrade"
    );
}
