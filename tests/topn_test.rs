// acceptance: a panel with top_n_by reports per-label lines in the
// snapshot — the top N by latest value, largest first, plus one "other"
// that sums the rest per timestamp — while `points` stays the per-timestamp
// sum of all series (card value, tone, sparkline unchanged) and a
// single-series panel's JSON is unchanged (no "lines" key). Separate
// binary because the catalog in force is a set-once global (as at boot).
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
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn top_n_by_panel_reports_lines_points_stay_the_sum() {
    let dir = tmp::TmpDir::new("topn");
    let over = dir.join("catalog.toml");
    // The label is one the fake already serves with several values
    // (node_filesystem_* carries one series per mountpoint).
    std::fs::write(
        &over,
        "[[panel]]\nid = \"host.fs\"\ntitle = \"filesystem free\"\nunit = \"GB\"\nkind = \"host\"\nexpr = 'sum by (mountpoint) (node_filesystem_avail_bytes{{host_match}}) / 1e9'\ntop_n_by = \"mountpoint\"\n",
    )
    .unwrap();
    // As main does at boot.
    let text = std::fs::read_to_string(&over).unwrap();
    catalog::set_current(catalog::build(Some(&text), "semconv").unwrap());

    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp() as f64;

    // The dimensioned query answers with one series per mountpoint — the
    // same label values the fake's node_filesystem_* carry — latest values
    // 100, 90, …, 10 GB, distinct so the ranking is unambiguous.
    let mps = [
        "/",
        "/boot",
        "/home",
        "/var",
        "/var/vm",
        "/opt",
        "/srv",
        "/mnt/data",
        "/tmp",
        "/usr/share",
    ];
    let result: Vec<serde_json::Value> = mps
        .iter()
        .enumerate()
        .map(|(i, mp)| {
            let v = 10.0 * (10 - i) as f64;
            serde_json::json!({"metric": {"mountpoint": mp}, "values": [
                [now - 600.0, (v * 0.9).to_string()],
                [now - 300.0, (v * 0.95).to_string()],
                [now, v.to_string()],
            ]})
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .and(query_param(
            "query",
            "sum by (mountpoint) (node_filesystem_avail_bytes{instance=~\"web1:[0-9]+\"}) / 1e9",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"status": "success", "data": {"resultType": "matrix", "result": result}}),
        ))
        .mount(&server)
        .await;
    // Everything else (the default panels) sees one plain series.
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "success", "data": {"resultType": "matrix", "result": [
            {"metric": {"instance": "web1:9100"}, "values": [[now - 600.0, "0.5"], [now, "0.7"]]}]}})))
        .mount(&server)
        .await;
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
    let fs = web1.panels.iter().find(|p| p.id == "host.fs").unwrap();

    // 10 series, default top_n 8: at most 8 lines plus one "other".
    assert_eq!(fs.series.lines.len(), 9);
    for (n, l) in fs.series.lines.iter().take(8).enumerate() {
        assert_eq!(l.label, mps[n], "largest latest value first");
    }
    // "other" is the per-timestamp sum of the two smallest mounts (20, 10).
    assert_eq!(fs.series.lines[8].label, "other");
    assert_eq!(
        fs.series.lines[8].points,
        vec![
            prom::Sample {
                ts: now - 600.0,
                v: 27.0
            },
            prom::Sample {
                ts: now - 300.0,
                v: 28.5
            },
            prom::Sample { ts: now, v: 30.0 },
        ]
    );
    // points stays the per-timestamp sum of ALL series (100+…+10 = 550 at
    // now), so the card value and tone behave as today.
    let last: f64 = fs.series.points.last().unwrap().v;
    assert_eq!(last, 550.0);
    assert_eq!(fs.current, Some(550.0));

    // The JSON shape: lines present on the dimensioned panel…
    let raw: serde_json::Value = serde_json::to_value(&fs.series).unwrap();
    assert_eq!(raw["lines"].as_array().unwrap().len(), 9);
    // …and absent on a single-series panel (serialises exactly as before).
    let cpu = web1.panels.iter().find(|p| p.id == "host.cpu").unwrap();
    let craw: serde_json::Value = serde_json::to_value(&cpu.series).unwrap();
    assert!(craw.get("lines").is_none());
}
