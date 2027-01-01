// Integration tests for one full poller pass against a wiremock
// Prometheus: discovery, panel population, feed, alert views, the query
// budget, and backend down/stale behaviour (data clock held).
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

use config::{Config, Dur, Rule, Severity};
use db::Db;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn temp_rule() -> Rule {
    Rule {
        id: "host.temp.high".into(),
        summary: "{{entity}} temp {{value}}".into(),
        description: "cpu temperature above comfort".into(),
        expr: "max by (instance) (node_cpu_temp_celsius{instance=~\"{entity}:[0-9]+\"}) - 68"
            .into(),
        entity: "web1".into(),
        severity: Severity::Warn,
        for_duration: None,
        samples_expr: None,
        display: None,
        silence: Default::default(),
        renotify: None,
        gap: None,
        owner: None,
        unit: Some("\u{b0}C".into()),
    }
}

fn cfg(data_dir: &std::path::Path, metrics: &str, budget: usize) -> Config {
    let mut c = Config {
        data_dir: data_dir.to_path_buf(),
        ..Default::default()
    };
    c.backends.metrics = metrics.into();
    c.poll.cadence = Dur::from_secs(5);
    c.poll.max_queries_per_pass = budget;
    c.discovery.refresh = Dur::from_secs(1); // force discovery every pass
    c.alerts.default_for = Dur::from_secs(120);
    c.alerts.rules = vec![temp_rule()];
    c
}

fn tmp_dir(tag: &str) -> tmp::TmpDir {
    tmp::TmpDir::new(&format!("poller-{}", tag))
}

/// 24 h of 5-min points ending now.
fn matrix_body() -> serde_json::Value {
    let now = chrono::Utc::now().timestamp() as f64;
    let start = now - 86400.0;
    let vals: Vec<serde_json::Value> = (0..288)
        .map(|i| serde_json::json!([start + i as f64 * 300.0, ((i % 10) + 1).to_string()]))
        .collect();
    serde_json::json!({
        "status": "success",
        "data": {
            "resultType": "matrix",
            "result": [{ "metric": { "instance": "web1:9100" }, "values": vals }]
        }
    })
}

async fn mount_discovery_async(server: &MockServer, services: &[&str], instances: &[&str]) {
    // Discovery reads /api/v1/series (the strict time-range endpoint):
    // service label sets for {service=~".+"}, node-job label sets for hosts.
    let first_inst = instances.first().copied().unwrap_or("10.0.0.5:8080");
    let svc_sets: Vec<serde_json::Value> = services
        .iter()
        .map(|s| serde_json::json!({"__name__": "http_server_request_duration_seconds_count", "service": s, "instance": first_inst}))
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{service=~\".+\"}"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"status": "success", "data": svc_sets})),
        )
        .mount(server)
        .await;
    let host_sets: Vec<serde_json::Value> = instances
        .iter()
        .map(|i| serde_json::json!({"__name__": "up", "job": "node", "instance": i}))
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{job=\"node\"}"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"status": "success", "data": host_sets})),
        )
        .mount(server)
        .await;
}

async fn build_poller(
    dir: &std::path::Path,
    server: &MockServer,
    budget: usize,
) -> (poller::Poller, Arc<Db>, Arc<cache::Cache>) {
    mount_discovery_async(server, &["web"], &["web1:9100"]).await;
    let c = Arc::new(cfg(dir, &server.uri(), budget));
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let cache = Arc::new(cache::Cache::new());
    let pushover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let poller = poller::Poller::new(c, Arc::clone(&db), disc, Arc::clone(&cache), pushover);
    (poller, db, cache)
}

#[tokio::test]
async fn full_pass_populates_panels_and_status() {
    let dir = tmp_dir("full");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }
            }))
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "max by (instance) (node_cpu_temp_celsius{instance=~\"web1:[0-9]+\"}) - 68"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": { "instance": "web1:9100" }, "value": [1700000000, "-13"] }] }
            }))
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
        .mount(&server)
        .await;

    let (poller, db, cache) = build_poller(dir.path(), &server, 64).await;
    assert!(poller.pass().await.unwrap());

    let snap = cache.get();
    assert_eq!(snap.entities.len(), 2);
    // ordered by kind then name: host web1 first, then service web
    let web1 = &snap.entities[0];
    assert_eq!(web1.entity.name, "web1");
    assert_eq!(web1.panels.len(), 4); // full host catalog
    assert_eq!(web1.panels[0].id, "host.cpu");
    // 288 raw points downsampled to the 144-point spark budget
    assert_eq!(web1.panels[0].series.points.len(), 144);
    assert_eq!(web1.panels[0].current, Some((287 % 10 + 1) as f64));
    assert!(!web1.stale);
    // track reuses the first panel's series
    assert_eq!(web1.track.len(), 144);

    let web = &snap.entities[1];
    assert_eq!(web.entity.name, "web");
    assert_eq!(web.panels.len(), 3);

    // backend fresh (age 5 <= 300s default stale window)
    assert_eq!(snap.backends[0].status, cache::BackendStatus::Ok);
    assert_eq!(snap.backends[0].sample_age_secs, Some(5));

    // rule evaluated to -13 -> false -> no state row written
    assert!(db.load_alert_states().unwrap().is_empty());
    assert!(snap.feed.is_empty());
}

/// the ring holds 48 h; the live series is the last 24 h and the
/// ghost is the day before it, both downsampled at the same density.
#[tokio::test]
async fn pass_splits_live_and_ghost_by_day() {
    let dir = tmp_dir("ghost");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }
            }))
        )
        .mount(&server)
        .await;
    // 576 points at 300 s covering 48 h ending now: first half is yesterday.
    let now = chrono::Utc::now().timestamp() as f64;
    let start = now - 172800.0;
    let vals: Vec<serde_json::Value> = (0..576)
        .map(|i| serde_json::json!([start + i as f64 * 300.0, ((i % 10) + 1).to_string()]))
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "matrix", "result": [{ "metric": { "instance": "web1:9100" }, "values": vals }] }
        })))
        .mount(&server)
        .await;

    let (poller, _db, cache) = build_poller(dir.path(), &server, 64).await;
    assert!(poller.pass().await.unwrap());

    let snap = cache.get();
    let web1 = &snap.entities[0];
    let s = &web1.panels[0].series;
    let live_start = now - 86400.0;
    // Both halves downsampled to the 144-point budget.
    assert_eq!(s.points.len(), 144, "live series length");
    assert_eq!(s.ghost.len(), 144, "ghost series length");
    // Live stays inside the last 24 h, the ghost inside the day before.
    assert!(
        s.points.iter().all(|p| p.ts >= live_start - 1.0),
        "live point before the day boundary"
    );
    assert!(
        s.ghost.iter().all(|p| p.ts < live_start + 300.0),
        "ghost point after the day boundary"
    );
}

/// the first pass fetches the full 24 h span; steady-state passes
/// extend the ring from its newest point (one step, not the full span).
/// The pass also reports its own cost: duration and query count.
#[tokio::test]
async fn steady_state_pass_extends_from_last_point() {
    let dir = tmp_dir("incr");
    let server = MockServer::start().await;
    mount_discovery_async(&server, &["web"], &["web1:9100"]).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }
            }))
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
        .mount(&server)
        .await;

    let (poller, _db, cache) = build_poller(dir.path(), &server, 64).await;
    let now0 = chrono::Utc::now().timestamp() as f64;
    assert!(poller.pass().await.unwrap());

    // wiremock records the full path including the query string.
    let starts_of = |url: &str| -> Option<f64> {
        url.split('?')
            .nth(1)?
            .split('&')
            .find_map(|kv| kv.strip_prefix("start="))
            .and_then(|v| v.parse().ok())
    };
    let first_reqs = server.received_requests().await.unwrap();
    // wiremock records absolute URLs (http://host/path?query).
    let first_starts: Vec<f64> = first_reqs
        .iter()
        .filter(|r| r.url.as_str().contains("/api/v1/query_range"))
        .filter_map(|r| starts_of(r.url.as_str()))
        .collect();
    assert!(!first_starts.is_empty());
    let first = first_starts.iter().cloned().fold(f64::MAX, f64::min);
    assert!(
        first <= now0 - 86_400.0 + 120.0,
        "first pass fetches the full 24 h, got start {first}"
    );

    // Self-metrics: probe + 3 host change queries + 7 panels
    // (4 host, 3 service) + 1 rule = 12.
    let snap = cache.get();
    assert_eq!(snap.pass_queries, 12, "steady-state pass query count");

    // Second pass immediately after: extend from the ring's newest point
    // (~now - one step), not the full span. Disk write (a line per disk)
    // refetches its full span each pass, so it is left out.
    assert!(poller.pass().await.unwrap());
    let all = server.received_requests().await.unwrap();
    let second_starts: Vec<f64> = all
        .iter()
        .skip(first_reqs.len())
        .filter(|r| r.url.as_str().contains("/api/v1/query_range"))
        .filter(|r| !r.url.as_str().contains("node_disk_written_bytes_total"))
        .filter_map(|r| starts_of(r.url.as_str()))
        .collect();
    assert!(!second_starts.is_empty());
    let second = second_starts.iter().cloned().fold(f64::MAX, f64::min);
    assert!(
        second > now0 - 1200.0,
        "steady pass extends from the last point, got start {second}"
    );
}

#[tokio::test]
async fn deploy_ticks_from_event_log_appear_on_panels() {
    let dir = tmp_dir("deploys");
    let now = chrono::Utc::now().timestamp();
    let lines = format!(
        "{}\n{}\n{}\n",
        serde_json::json!({"at": now - 3600, "entity": "web1", "kind": "deploy", "note": "v-1.0"}),
        serde_json::json!({"at": now - 200_000, "entity": "web1", "kind": "deploy", "note": "too old"}),
        serde_json::json!({"at": now - 7200, "entity": "web", "kind": "deploy", "note": "w-9"})
    );
    std::fs::write(dir.join("events.jsonl"), lines).unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [] }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
        .mount(&server)
        .await;

    let (poller, _db, cache) = build_poller(dir.path(), &server, 64).await;
    // freshness probe returns an empty vector -> age None -> backend Down,
    // which is fine here: we only care about deploy tick wiring.
    assert!(poller.pass().await.unwrap());

    let snap = cache.get();
    let web1 = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "web1")
        .unwrap();
    assert_eq!(web1.panels.len(), 4);
    for p in &web1.panels {
        assert_eq!(
            p.series.deploys,
            vec![((now - 3600) as f64, "v-1.0".to_string())],
            "{}",
            p.id
        );
    }
    let web = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "web")
        .unwrap();
    assert_eq!(
        web.panels[0].series.deploys,
        vec![((now - 7200) as f64, "w-9".to_string())]
    );
}

#[tokio::test]
async fn query_budget_caps_the_pass_without_error() {
    let dir = tmp_dir("budget");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }
            }))
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
        .mount(&server)
        .await;

    // Budget 1: only the freshness probe runs; panels and rules are skipped.
    let (poller, _db, cache) = build_poller(dir.path(), &server, 1).await;
    assert!(
        poller.pass().await.unwrap(),
        "budget exhaustion is not an error"
    );

    let snap = cache.get();
    assert_eq!(snap.backends[0].status, cache::BackendStatus::Ok);
    // every chart is left out under budget 1, and keeps its card.
    for e in &snap.entities {
        assert!(!e.panels.is_empty(), "{} keeps its cards", e.entity.name);
        assert!(
            e.panels
                .iter()
                .all(|p| p.left_out && p.series.points.is_empty()),
            "{} must draw no chart under budget 1",
            e.entity.name
        );
    }
    // no alert queries ran; the only state is the budget warning
    let ids: Vec<&str> = snap
        .alert_states
        .values()
        .map(|a| a.rule_id.as_str())
        .collect();
    assert_eq!(ids, vec![poller::QUERY_BUDGET_RULE_ID]);
}

/// a pass that needs 99% of the budget warns with a
/// number, through Pushover like any rule; one with room to spare does not.
#[tokio::test]
async fn query_budget_at_99_percent_warns_with_the_numbers() {
    let dir = tmp_dir("r216-budget");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
        .mount(&server)
        .await;
    mount_discovery_async(&server, &["web"], &["web1:9100"]).await;
    for (budget, warns) in [(3, true), (500, false)] {
        let d = dir.path().join(budget.to_string());
        std::fs::create_dir_all(&d).unwrap();
        let mut c = cfg(&d, &server.uri(), budget);
        c.alerts.default_for = Dur::from_secs(0);
        c.pushover.app_token = "t".into();
        c.pushover.users = vec!["u".into()];
        c.pushover.api_url = format!("{}/no-pushover", server.uri()); // 404: stays queued
        let c = Arc::new(c);
        let db = Arc::new(Db::open(&d.join("curlew.db")).unwrap());
        let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
        let cache = Arc::new(cache::Cache::new());
        let pushover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
        let p = poller::Poller::new(c, Arc::clone(&db), disc, Arc::clone(&cache), pushover);
        p.pass().await.unwrap();
        p.pass().await.unwrap();
        let st = db.load_alert_states().unwrap();
        let b = st
            .iter()
            .find(|s| s.rule_id == poller::QUERY_BUDGET_RULE_ID);
        let pushes = db.due_pushes(i64::MAX, 50).unwrap();
        let push = pushes
            .iter()
            .find(|m| m.rule_id == poller::QUERY_BUDGET_RULE_ID);
        if warns {
            assert_eq!(
                b.map(|s| s.state.as_str()),
                Some("firing"),
                "budget {budget}"
            );
            let push = push.expect("a firing budget warning is queued for Pushover");
            assert_eq!(push.severity, "warn");
            assert!(
                push.summary.contains("query budget") && push.summary.contains("of 3 queries"),
                "{}",
                push.summary
            );
        } else {
            assert!(
                b.is_none_or(|s| s.state == "inactive" || s.state == "resolved"),
                "{b:?}"
            );
            assert!(push.is_none());
        }
    }
}

#[tokio::test]
async fn backend_down_marks_down_and_holds_alerts() {
    let dir = tmp_dir("down");
    let server = MockServer::start().await;
    // everything fails
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503).set_body_string("down"))
        .mount(&server)
        .await;

    let (poller, db, cache) = build_poller(dir.path(), &server, 64).await;
    // Pre-seed a firing alert: it must survive the down pass untouched.
    db.set_alert_state(
        "host.temp.high",
        "web1",
        "firing",
        1000,
        120,
        None,
        None,
        "hot",
        "d",
        Some(72.0),
    )
    .unwrap();

    assert!(poller.pass().await.unwrap());

    let snap = cache.get();
    assert_eq!(snap.backends[0].status, cache::BackendStatus::Down);
    assert!(snap.backends[0].sample_age_secs.is_none());
    for e in &snap.entities {
        assert!(
            e.stale,
            "{} must be stale while the backend is down",
            e.entity.name
        );
    }
    // data clock held: the firing alert is neither resolved nor cleared.
    // The in-pass value refresh (gated on the starting state) writes None
    // into the value column, so the UI shows "—" while data is missing.
    let states = db.load_alert_states().unwrap();
    let s = states
        .iter()
        .find(|s| s.rule_id == "host.temp.high")
        .unwrap();
    assert_eq!(s.state, "firing");
    assert_eq!(s.value, None);
    assert!(!db
        .recent_events(10)
        .unwrap()
        .iter()
        .any(|e| e.state == "resolved"));
    // and it is visible in the UI views
    let view = snap
        .alert_states
        .get("host.temp.high/web1")
        .expect("alert view present");
    assert_eq!(view.state, "firing");
    assert_eq!(view.severity, "warn");
}

// While the backend is unreachable the data clock is held at the
// last known data timestamp — not wall clock — so a data gap cannot advance
// a pending rule's for-duration toward firing.
#[tokio::test]
async fn data_clock_holds_last_known_ts_while_backend_down() {
    let dir = tmp_dir("dataclock");
    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp();
    // Rule queries return 10 (condition true) while the probe says data is
    // 10 s old — pass 1 must leave the rule pending on the data clock.
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [
                { "metric": {}, "value": [(now - 10) as f64, "10"] }
            ] }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [
                { "metric": {}, "value": [(now - 10) as f64, "10"] }
            ] }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
        .mount(&server)
        .await;

    let (poller, db, _cache) = build_poller(dir.path(), &server, 64).await;
    assert!(poller.pass().await.unwrap());
    let ts1 = poller
        .last_data_ts
        .load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        (ts1 - (now - 10)).abs() <= 2,
        "fresh pass sets the data clock: ts1={ts1} now={now}"
    );
    let states = db.load_alert_states().unwrap();
    let s1 = states
        .iter()
        .find(|s| s.rule_id == "host.temp.high")
        .unwrap();
    assert_eq!(s1.state, "pending");
    assert_eq!(s1.pending_since, Some(ts1));

    // The backend now fails everything. Reset first: wiremock answers with
    // the earliest matching mock, so a later catch-all would not shadow the
    // earlier ones (the test used to pass only when both passes fell in the
    // same second).
    server.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503).set_body_string("down"))
        .mount(&server)
        .await;
    assert!(poller.pass().await.unwrap());

    let ts2 = poller
        .last_data_ts
        .load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        ts1, ts2,
        "data clock must not advance while the backend is down"
    );
    // The wall clock ran on, but the for-duration did not: still pending,
    // with the same pending_since, even though for_duration is 120 s and
    // the gap is long enough for wall-clock arithmetic to fire it.
    let states = db.load_alert_states().unwrap();
    let s2 = states
        .iter()
        .find(|s| s.rule_id == "host.temp.high")
        .unwrap();
    assert_eq!(s2.state, "pending", "a data gap must not fire the rule");
    assert_eq!(s2.pending_since, Some(ts1));
}

#[tokio::test]
async fn stale_backend_flagged_but_alerts_still_advance() {
    let dir = tmp_dir("stale");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "1200"] }] }
            }))
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [] }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
        .mount(&server)
        .await;

    let (poller, db, cache) = build_poller(dir.path(), &server, 64).await;
    assert!(poller.pass().await.unwrap());

    let snap = cache.get();
    // age 1200 > default backend_stale_after 300
    assert_eq!(snap.backends[0].status, cache::BackendStatus::Stale);
    assert_eq!(snap.backends[0].sample_age_secs, Some(1200));
    // rule query returned nil -> a pending alert would hold, and a firing one
    // would hold; seed a pending one and check it is held, not resolved.
    db.set_alert_state(
        "host.temp.high",
        "web1",
        "pending",
        900,
        120,
        Some(800),
        None,
        "s",
        "d",
        Some(1.0),
    )
    .unwrap();
    assert!(poller.pass().await.unwrap());
    let s = db
        .load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == "host.temp.high")
        .unwrap();
    assert_eq!(s.state, "pending", "nil data must hold a pending alert");
    assert!(!db
        .recent_events(10)
        .unwrap()
        .iter()
        .any(|e| e.state == "resolved"));
}

#[test]
fn freshness_probe_expression_pinned() {
    // The probe must be an expression a real Prometheus
    // (or VictoriaMetrics) answers — max of timestamp(up) over all targets.
    assert_eq!(poller::FRESHNESS_PROBE, "time() - max(timestamp(up))");
}

#[test]
fn render_rule_formats_value_with_unit() {
    assert_eq!(
        narrate::render_rule("t {{value}}", "e", Some(1.5), "s"),
        "t 1.5 s"
    );
    assert_eq!(
        narrate::render_rule("t {{value}}", "e", Some(57.04), "\u{b0}C"),
        "t 57.0 \u{b0}C"
    ); // precision
    assert_eq!(narrate::render_rule("t {{value}}", "e", None, ""), "t n/a");
    assert_eq!(narrate::render_rule("{{entity}}", "web1", None, ""), "web1");
}

// --- backend health as a real alert --------------------------

/// Mount a Pushover recorder; returns the base URI (config's api_url
/// becomes `{base}/1/messages.json`).
async fn mount_pushover() -> (MockServer, String) {
    let push = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/1/messages.json"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "status": 1, "id": "m1" })),
        )
        .mount(&push)
        .await;
    let api = format!("{}/1/messages.json", push.uri());
    (push, api)
}

async fn backend_poller(
    dir: &std::path::Path,
    prom: &MockServer,
    api_url: &str,
    default_for_secs: i64,
) -> (poller::Poller, Arc<Db>, Arc<cache::Cache>) {
    mount_discovery_async(prom, &[], &[]).await;
    let c = Arc::new({
        let mut c = cfg(dir, &prom.uri(), 64);
        c.alerts.default_for = Dur::from_secs(default_for_secs);
        c.pushover.app_token = "t".into();
        c.pushover.users = vec!["u".into()];
        c.pushover.api_url = api_url.into();
        c
    });
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let cache = Arc::new(cache::Cache::new());
    let pushover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let poller = poller::Poller::new(c, Arc::clone(&db), disc, Arc::clone(&cache), pushover);
    (poller, db, cache)
}

#[tokio::test]
async fn dead_backend_pages_backend_stale() {
    // A dead Prometheus must page, not just show a banner.
    let dir = tmp_dir("bs-down");
    let prom = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&prom)
        .await;
    let (push, api) = mount_pushover().await;
    let (poller, db, _) = backend_poller(dir.path(), &prom, &api, 30).await;

    poller.pass().await.unwrap();
    // for=30s: first pass is pending, a second pass 31s later fires. We
    // don't sleep 30s in tests; assert the pending state and drive the
    // transition with a zero-for poller over the same db.
    let st = db
        .load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == poller::BACKEND_STALE_RULE_ID)
        .unwrap_or_else(|| {
            panic!(
                "no backend_stale state: {:?}",
                db.load_alert_states().unwrap()
            )
        });
    assert_eq!(st.state, "pending");

    let (poller2, _, cache) = backend_poller(dir.path(), &prom, &api, 0).await;
    poller2.pass().await.unwrap();
    let st = db
        .load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == poller::BACKEND_STALE_RULE_ID)
        .unwrap();
    assert_eq!(st.state, "firing");

    // A page went out with the narration sentence, and the banner + alert
    // in the snapshot agree (both say down).
    let reqs = push.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1, "one page on fire");
    let body = String::from_utf8(reqs[0].body.clone()).unwrap();
    assert!(body.contains("unreachable"), "page narration: {body}");
    let snap = cache.get();
    assert_eq!(
        snap.backends[0].status,
        cache::BackendStatus::Down,
        "banner source says down"
    );
    let view = snap
        .alert_states
        .get(&format!("{}/backend", poller::BACKEND_STALE_RULE_ID))
        .unwrap();
    assert_eq!(view.state, "firing", "alert agrees with the banner");
}

#[tokio::test]
async fn stale_backend_pages_then_resolves_on_recovery() {
    // Stale (samples older than backend_stale_after) pages; recovery sends
    // the resolved notification.
    let dir = tmp_dir("bs-stale");
    let prom = MockServer::start().await;
    // probe: newest sample 900s old (limit 300s) for the first two passes;
    // the first-mounted mock has precedence, so this shadows the recovery
    // mock below until it is exhausted.
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "900"] }] }
            }))
        )
        .up_to_n_times(2)
        .mount(&prom)
        .await;
    // from the third pass on: fresh samples (recovery)
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }
            }))
        )
        .mount(&prom)
        .await;
    let (push, api) = mount_pushover().await;
    let (poller, db, _) = backend_poller(dir.path(), &prom, &api, 0).await;
    poller.pass().await.unwrap();
    let st = db
        .load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == poller::BACKEND_STALE_RULE_ID)
        .unwrap();
    assert_eq!(st.state, "pending", "first pass opens the pending state");

    // second pass: for=0 elapses, it fires and pages
    poller.pass().await.unwrap();
    let st = db
        .load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == poller::BACKEND_STALE_RULE_ID)
        .unwrap();
    assert_eq!(st.state, "firing");
    assert!(
        st.summary.contains("stale"),
        "{summary}",
        summary = st.summary
    );

    // Recovery: the stale mock is exhausted; the probe now reports fresh.
    let reqs_before = push.received_requests().await.unwrap().len();
    poller.pass().await.unwrap();
    // resolved rows leave the active set; the event log keeps the record
    assert!(
        !db.load_alert_states()
            .unwrap()
            .iter()
            .any(|s| s.rule_id == poller::BACKEND_STALE_RULE_ID),
        "no longer active after recovery"
    );
    let resolved_event = db
        .recent_events(10)
        .unwrap()
        .into_iter()
        .any(|e| e.rule_id == poller::BACKEND_STALE_RULE_ID && e.state == "resolved");
    assert!(resolved_event, "resolve event recorded");
    let reqs = push.received_requests().await.unwrap();
    assert_eq!(reqs.len(), reqs_before + 1, "resolved notification sent");
    let body = String::from_utf8(reqs.last().unwrap().body.clone()).unwrap();
    assert!(body.contains("resolved"), "{body}");
}

#[tokio::test]
async fn self_watchdog_pages_when_pass_loop_stalls() {
    // ARCHITECTURE §7: last completed pass older than 3× cadence raises the
    // same alert (the pass loop itself is the watched thing).
    let dir = tmp_dir("bs-watchdog");
    let prom = MockServer::start().await;
    let (push, api) = mount_pushover().await;
    let (poller, db, _) = backend_poller(dir.path(), &prom, &api, 0).await;
    let now = chrono::Utc::now().timestamp();
    poller
        .last_pass
        .store(now - 3600, std::sync::atomic::Ordering::Relaxed);
    assert!(
        poller.watchdog_tick().await.unwrap(),
        "stalled pass raises the alert"
    );
    // first tick opens pending (for=0); the next tick fires and pages
    assert!(poller.watchdog_tick().await.unwrap());
    let st = db
        .load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == poller::BACKEND_STALE_RULE_ID)
        .unwrap();
    assert_eq!(st.state, "firing");
    let reqs = push.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    let body = String::from_utf8(reqs[0].body.clone()).unwrap();
    assert!(body.contains("unreachable"), "{body}");

    // A fresh pass stamp does not re-raise.
    poller
        .last_pass
        .store(now, std::sync::atomic::Ordering::Relaxed);
    assert!(!poller.watchdog_tick().await.unwrap());
}

// --- the low-traffic guard is honest ---------------------------

/// A rule that declares a samples_expr and fires as soon as the guard allows.
fn samples_rule() -> Rule {
    Rule {
        id: "host.hot".into(),
        summary: "{{entity}} is hot".into(),
        description: "hotness above limit".into(),
        expr: "node_hot".into(),
        entity: "web1".into(),
        severity: Severity::Warn,
        for_duration: Some(Dur::from_secs(0)),
        samples_expr: Some("node_hot_count".into()),
        unit: None,
        display: None,
        silence: Default::default(),
        renotify: None,
        gap: None,
        owner: None,
    }
}

async fn samples_poller(
    dir: &std::path::Path,
    prom: &MockServer,
) -> (poller::Poller, Arc<Db>, Arc<cache::Cache>) {
    mount_discovery_async(prom, &["web"], &["web1:9100"]).await;
    let c = Arc::new({
        let mut c = cfg(dir, &prom.uri(), 64);
        c.alerts.rules = vec![samples_rule()];
        c
    });
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let cache = Arc::new(cache::Cache::new());
    let pushover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let poller = poller::Poller::new(c, Arc::clone(&db), disc, Arc::clone(&cache), pushover);
    (poller, db, cache)
}

#[tokio::test]
async fn samples_expr_low_count_holds_pending() {
    // The guard is fed a real window sample count from the
    // rule's samples_expr. When that count drops below min_samples, a pending
    // alert is held even though for=0 has elapsed. If the old fake
    // (n.max(min_samples)) were still in place, this would have fired.
    let dir = tmp_dir("samples");
    let prom = MockServer::start().await;

    // freshness probe: fresh (age 5)
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }
            }))
        )
        .mount(&prom)
        .await;

    // main rule expr: hot (13 > 0)
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "node_hot"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": { "instance": "web1:9100" }, "value": [1700000000, "13"] }] }
            }))
        )
        .mount(&prom)
        .await;

    // samples_expr count: 100 on pass 1 (first-mounted wins, one use), then
    // 5 (low traffic) from pass 2 on.
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "node_hot_count"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "100"] }] }
            }))
        )
        .up_to_n_times(1)
        .mount(&prom)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "node_hot_count"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }
            }))
        )
        .mount(&prom)
        .await;

    // panels: empty matrix catch-all
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "matrix", "result": [] }
        })))
        .mount(&prom)
        .await;

    let (poller, db, _) = samples_poller(dir.path(), &prom).await;

    // Pass 1: hot, count 100 (>= min_samples 20) -> absent => pending.
    poller.pass().await.unwrap();
    let st = db
        .load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == "host.hot")
        .unwrap_or_else(|| panic!("no host.hot state: {:?}", db.load_alert_states().unwrap()));
    assert_eq!(st.state, "pending", "sufficient traffic opens pending");

    // Pass 2: still hot, count now 5 (< 20) -> held in pending even though
    // for=0 has elapsed. A faked guard would let this fire.
    poller.pass().await.unwrap();
    let st = db
        .load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == "host.hot")
        .unwrap();
    assert_eq!(
        st.state, "pending",
        "low real traffic holds the alert in pending"
    );
}

// --- entity status is computed in the evaluation pass -----------

#[tokio::test]
async fn pass_computes_entity_statuses_from_alerts_and_freshness() {
    let dir = tmp_dir("statuses");
    let server = MockServer::start().await;
    mount_discovery_async(&server, &["web"], &["web1:9100", "db:9100"]).await;

    // Freshness probe: backend is fresh.
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"status": "success", "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }}))
        )
        .mount(&server)
        .await;
    // web1: a page-severity rule that fires immediately -> degraded
    // ("down" is reserved for liveness rules).
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "max by (instance) (node_cpu_temp_celsius{instance=~\"web1:[0-9]+\"}) - 68",
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": { "instance": "web1:9100" }, "value": [1700000000, "13"] }] }
            }))
        )
        .mount(&server)
        .await;
    // db: a liveness rule (curlew.alive.*) that fires immediately -> down.
    // The probe reports 0 (not answering), so "probe == bool 0" is 1.
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "up{instance=~\"db:[0-9]+\"} == bool 0",
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": { "instance": "db:9100" }, "value": [1700000000, "1"] }] }
            }))
        )
        .mount(&server)
        .await;
    // web: a warn-severity rule that fires immediately -> degraded.
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "sum(rate(http_server_request_duration_seconds_count{job=\"web\"}[5m])) - 0",
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "1"] }] }
            }))
        )
        .mount(&server)
        .await;
    // Panels: exact-matrix mocks for every discovered entity's panels.
    // "idle" deliberately gets none: its fetches 404, so no data touches
    // last_seen (an entity that left Prometheus stays stale).
    let cat = catalog::Catalog::default();
    for (entity, kind) in [
        ("web1", catalog::EntityKind::Host),
        ("db", catalog::EntityKind::Host),
        ("web", catalog::EntityKind::Service),
    ] {
        for spec in cat.panels_for(kind) {
            Mock::given(method("GET"))
                .and(path("/api/v1/query_range"))
                .and(query_param("query", spec.render_expr(entity)))
                .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
                .mount(&server)
                .await;
        }
    }

    let mut c = cfg(dir.path(), &server.uri(), 64);
    c.discovery.stale_grace = Dur::from_secs(300);
    c.alerts.rules = vec![
        Rule {
            id: "host.page.test".into(),
            summary: "{{entity}} is paging".into(),
            description: "page rule".into(),
            expr: "max by (instance) (node_cpu_temp_celsius{instance=~\"{entity}:[0-9]+\"}) - 68"
                .into(),
            entity: "web1".into(),
            severity: Severity::Page,
            for_duration: Some(Dur::from_secs(0)),
            samples_expr: None,
            display: None,
            silence: Default::default(),
            renotify: None,
            gap: None,
            owner: None,
            unit: None,
        },
        Rule {
            id: "curlew.alive.db".into(),
            summary: "{{entity}} is down ({{reason}})".into(),
            description: "its liveness probe reports it is not answering".into(),
            expr: "up{instance=~\"{entity}:[0-9]+\"} == bool 0".into(),
            entity: "db".into(),
            severity: Severity::Page,
            for_duration: Some(Dur::from_secs(0)),
            samples_expr: None,
            display: None,
            silence: Default::default(),
            renotify: None,
            gap: None,
            owner: None,
            unit: None,
        },
        Rule {
            id: "svc.warn.test".into(),
            summary: "{{entity}} is degraded".into(),
            description: "warn rule".into(),
            expr: "sum(rate(http_server_request_duration_seconds_count{job=\"{entity}\"}[5m])) - 0"
                .into(),
            entity: "web".into(),
            severity: Severity::Warn,
            for_duration: Some(Dur::from_secs(0)),
            samples_expr: None,
            display: None,
            silence: Default::default(),
            renotify: None,
            gap: None,
            owner: None,
            unit: None,
        },
    ];
    let c = std::sync::Arc::new(c);
    let db = std::sync::Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    // An entity that left Prometheus an hour ago: absent from the label
    // values above, and its panels return no data, so last_seen stays old.
    let now = chrono::Utc::now().timestamp();
    db.upsert_entity("idle", "service", None, "", now - 3600)
        .unwrap();
    let disc = std::sync::Arc::new(discover::Discovery::new(&c, std::sync::Arc::clone(&db)));
    let cache = std::sync::Arc::new(cache::Cache::new());
    let pover = std::sync::Arc::new(pushover::Pushover::new(
        std::sync::Arc::clone(&c),
        std::sync::Arc::clone(&db),
    ));
    let poller = poller::Poller::new(
        c,
        std::sync::Arc::clone(&db),
        disc,
        std::sync::Arc::clone(&cache),
        pover,
    );

    // Two passes: the first true lands the rules in pending (for=0), the
    // second fires them (the state machine never skips pending).
    assert!(poller.pass().await.unwrap());
    assert!(poller.pass().await.unwrap());

    let status_of = |name: &str| {
        db.list_entities()
            .unwrap()
            .into_iter()
            .find(|e| e.name == name)
            .map(|e| e.status)
            .unwrap_or_else(|| "missing".into())
    };
    assert_eq!(
        status_of("web1"),
        "degraded",
        "page-severity threshold alert firing (not liveness)"
    );
    assert_eq!(
        status_of("db"),
        "down",
        "liveness rule (curlew.alive.*) firing"
    );
    assert_eq!(status_of("web"), "degraded", "warn-severity alert firing");
    assert_eq!(status_of("idle"), "stale", "no fresh data");

    // The published snapshot carries the same statuses.
    let snap = cache.get();
    let snap_status = |name: &str| {
        snap.entities
            .iter()
            .find(|e| e.entity.name == name)
            .map(|e| e.entity.status.clone())
    };
    assert_eq!(snap_status("web1"), Some("degraded".into()));
    assert_eq!(snap_status("db"), Some("down".into()));
    assert_eq!(snap_status("web"), Some("degraded".into()));
}

#[tokio::test]
async fn healthy_entities_stay_ok() {
    // The full_pass fixture: rule evaluates false, backend fresh, data in.
    let dir = tmp_dir("okstatus");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"status": "success", "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }}))
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "max by (instance) (node_cpu_temp_celsius{instance=~\"web1:[0-9]+\"}) - 68"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": { "instance": "web1:9100" }, "value": [1700000000, "-13"] }] }
            }))
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
        .mount(&server)
        .await;

    let (poller, db, _) = build_poller(dir.path(), &server, 64).await;
    assert!(poller.pass().await.unwrap());
    for e in db.list_entities().unwrap() {
        assert_eq!(e.status, "ok", "{} should be ok", e.name);
    }
}

// --- restart reconciliation (ARCH §4.1, §7) ----------------------
//
// A restart is modelled as a fresh Poller + Cache + Pushover over the
// same SQLite file: the state machine has no in-memory authority, the DB
// is the only one. Each phase gets its own mock backend so the data can
// change between phases the way a real backend's would.

async fn mount_temp_fixtures(server: &MockServer, rule_value: &str) {
    mount_temp_rows(
        server,
        serde_json::json!([{ "metric": { "instance": "web1:9100" }, "value": [1700000000, rule_value] }]),
    )
    .await;
}

/// As `mount_temp_fixtures`, with the rule query's full result vector.
async fn mount_temp_rows(server: &MockServer, rule_rows: serde_json::Value) {
    mount_discovery_async(server, &["web"], &["web1:9100"]).await;
    // Freshness probe: age 0, so data_ts is the wall clock.
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"status": "success", "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "0"] }] }}))
        )
        .mount(server)
        .await;
    // The temp rule, with a caller-chosen value (positive -> true).
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "max by (instance) (node_cpu_temp_celsius{instance=~\"web1:[0-9]+\"}) - 68",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": rule_rows }
        })))
        .mount(server)
        .await;
    // Panel data for both discovered entities.
    let cat = catalog::Catalog::default();
    for (entity, kind) in [
        ("web1", catalog::EntityKind::Host),
        ("web", catalog::EntityKind::Service),
    ] {
        for spec in cat.panels_for(kind) {
            Mock::given(method("GET"))
                .and(path("/api/v1/query_range"))
                .and(query_param("query", spec.render_expr(entity)))
                .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
                .mount(server)
                .await;
        }
    }
}

async fn restarted_poller(
    dir: &std::path::Path,
    server: &MockServer,
    api: &str,
    for_secs: i64,
) -> (poller::Poller, Arc<Db>) {
    let mut c = cfg(dir, &server.uri(), 64);
    c.alerts.default_for = Dur::from_secs(for_secs);
    c.pushover.app_token = "t".into();
    c.pushover.users = vec!["u".into()];
    c.pushover.api_url = api.into();
    let c = Arc::new(c);
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let cache = Arc::new(cache::Cache::new());
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    (
        poller::Poller::new(c, Arc::clone(&db), disc, cache, pover),
        db,
    )
}

#[tokio::test]
async fn restart_no_duplicate_page_and_single_resolve() {
    let dir = tmp_dir("restart-fire");

    // Phase A: the alert fires and pages exactly once.
    let prom_a = MockServer::start().await;
    mount_temp_fixtures(&prom_a, "13").await;
    let (push_a, api_a) = mount_pushover().await;
    let (p1, _db) = restarted_poller(dir.path(), &prom_a, &api_a, 0).await;
    p1.pass().await.unwrap(); // pending (for = 0)
    p1.pass().await.unwrap(); // firing + page
    assert_eq!(
        push_a.received_requests().await.unwrap().len(),
        1,
        "first fire pages exactly once"
    );

    // Restart while still firing, data still hot: state must continue,
    // and nothing may page again (last_notified travelled with the row).
    let prom_b = MockServer::start().await;
    mount_temp_fixtures(&prom_b, "13").await;
    let (push_b, api_b) = mount_pushover().await;
    let (p2, db2) = restarted_poller(dir.path(), &prom_b, &api_b, 0).await;
    p2.pass().await.unwrap();
    let st = db2.load_alert_states().unwrap();
    assert_eq!(st.len(), 1);
    assert_eq!(st[0].state, "firing", "firing state survived the restart");
    assert!(
        push_b.received_requests().await.unwrap().is_empty(),
        "restart must not re-page a still-firing alert"
    );

    // Data recovers: exactly one resolve notification, state cleared.
    let prom_c = MockServer::start().await;
    mount_temp_fixtures(&prom_c, "-13").await;
    let (push_c, api_c) = mount_pushover().await;
    let (p3, db3) = restarted_poller(dir.path(), &prom_c, &api_c, 0).await;
    p3.pass().await.unwrap();
    let reqs_c = push_c.received_requests().await.unwrap();
    assert_eq!(reqs_c.len(), 1, "exactly one resolve notification");
    let body = String::from_utf8(reqs_c[0].body.clone()).unwrap();
    assert!(body.contains("resolved"), "{body}");
    assert!(
        db3.load_alert_states().unwrap().is_empty(),
        "resolved state row is gone"
    );
}

#[tokio::test]
async fn restart_pending_continues_from_persisted_pending_since() {
    let dir = tmp_dir("restart-pending");

    // for = 2 s: one true pass lands the rule in pending, not firing.
    let prom_a = MockServer::start().await;
    mount_temp_fixtures(&prom_a, "13").await;
    let (_push_a, api_a) = mount_pushover().await;
    let (p1, db) = restarted_poller(dir.path(), &prom_a, &api_a, 2).await;
    p1.pass().await.unwrap();
    let st = db.load_alert_states().unwrap();
    assert_eq!(st.len(), 1);
    assert_eq!(st[0].state, "pending");
    let since = st[0].pending_since.expect("pending_since persisted");

    // Downtime: the wall clock runs on while curlew is down.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;

    // Restart with the condition still true: the pending clock continued,
    // so the 2 s `for` has already elapsed and the alert fires. If the
    // restart had reset pending_since, it would sit in pending again.
    let prom_b = MockServer::start().await;
    mount_temp_fixtures(&prom_b, "13").await;
    let (_push_b, api_b) = mount_pushover().await;
    let (p2, db2) = restarted_poller(dir.path(), &prom_b, &api_b, 2).await;
    p2.pass().await.unwrap();
    let st2 = db2.load_alert_states().unwrap();
    assert_eq!(st2.len(), 1);
    assert_eq!(st2[0].state, "firing", "pending elapsed during the restart");
    assert_eq!(
        st2[0].pending_since,
        Some(since),
        "pending clock continued from its persisted value, not reset"
    );
}

// --- deploy event transport (D9) ---------------------------------

#[tokio::test]
async fn report_deploy_posts_to_public_url_with_bearer() {
    let dir = tmp_dir("report-deploy");
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/events/deploy"))
        .and(header("authorization", "Bearer sekrit"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let mut c = Config {
        data_dir: dir.path().to_path_buf(),
        public_url: server.uri(),
        ..Default::default()
    };
    c.events.deploy_token = "sekrit".into();
    poller::report_deploy(&c, "web1", "v1.2.3").await.unwrap();
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(body["entity"], "web1");
    assert_eq!(body["note"], "v1.2.3");
}

#[tokio::test]
async fn report_deploy_rejects_bad_token_without_local_fallback() {
    let dir = tmp_dir("report-deploy-401");
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/events/deploy"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let mut c = Config {
        data_dir: dir.path().to_path_buf(),
        public_url: server.uri(),
        ..Default::default()
    };
    c.events.deploy_token = "wrong".into();
    let err = poller::report_deploy(&c, "web1", "").await.unwrap_err();
    assert!(err.to_string().contains("rejected"), "{err}");
    assert!(
        !dir.join("events.jsonl").exists(),
        "a rejection must not be hidden by a local write"
    );
}

#[tokio::test]
async fn report_deploy_falls_back_locally_when_server_down() {
    let dir = tmp_dir("report-deploy-down");
    let c = Config {
        data_dir: dir.path().to_path_buf(),
        public_url: "http://127.0.0.1:1".into(), // closed port
        ..Default::default()
    };
    poller::report_deploy(&c, "web1", "offline").await.unwrap();
    let text = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
    assert!(
        text.contains("\"web1\"") && text.contains("offline"),
        "{text}"
    );
}

// --- rule value semantics (ARCH §4.1) ----------------------------

fn row(
    labels: &[(&str, &str)],
    v: Option<f64>,
) -> (std::collections::BTreeMap<String, String>, Option<f64>) {
    (
        labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        v,
    )
}

#[test]
fn rule_value_is_max_over_matching_rows_not_first() {
    // Healthy stage sorts before the failed one: the first-row rule read 0.
    let rows = vec![
        row(&[("service", "shop"), ("stage", "ingest")], Some(0.0)),
        row(&[("service", "shop"), ("stage", "recommend")], Some(1.0)),
        row(&[("service", "other"), ("stage", "x")], Some(9.0)),
    ];
    assert_eq!(poller::rule_value(&rows, "shop", "service"), (Some(1.0), 2));
    // Instance-matched host rows, NaN ignored.
    let rows = vec![
        row(
            &[("instance", "web1:9100"), ("mountpoint", "/")],
            Some(f64::NAN),
        ),
        row(
            &[("instance", "web1:9100"), ("mountpoint", "/boot")],
            Some(-3.0),
        ),
    ];
    assert_eq!(
        poller::rule_value(&rows, "web1", "service"),
        (Some(-3.0), 2)
    );
}

#[test]
fn rule_value_single_unlabelled_row_and_no_match() {
    assert_eq!(
        poller::rule_value(&[row(&[], Some(2.0))], "web1", "service"),
        (Some(2.0), 1)
    );
    let rows = vec![
        row(&[("instance", "web-1:9100")], Some(1.0)),
        row(&[("instance", "web-2:9100")], Some(1.0)),
    ];
    assert_eq!(poller::rule_value(&rows, "web1", "service"), (None, 0));
    assert_eq!(poller::rule_value(&[], "web1", "service"), (None, 0));
}

#[tokio::test]
async fn rule_fires_when_breaching_row_follows_a_healthy_row() {
    let dir = tmp_dir("r035-max");
    let prom = MockServer::start().await;
    mount_temp_rows(
        &prom,
        serde_json::json!([
            { "metric": { "instance": "web1:9100", "chip": "a" }, "value": [1700000000, "-5"] },
            { "metric": { "instance": "web1:9100", "chip": "b" }, "value": [1700000000, "4"] }
        ]),
    )
    .await;
    let (_push, api) = mount_pushover().await;
    let (p, db) = restarted_poller(dir.path(), &prom, &api, 0).await;
    p.pass().await.unwrap(); // pending (for = 0)
    p.pass().await.unwrap(); // firing
    let st = db.load_alert_states().unwrap();
    assert_eq!(st.len(), 1);
    assert_eq!(
        st[0].state, "firing",
        "the breaching second row must decide"
    );
}

#[tokio::test]
async fn firing_holds_when_fresh_backend_returns_empty_vector() {
    let dir = tmp_dir("r035-empty");
    let prom_a = MockServer::start().await;
    mount_temp_fixtures(&prom_a, "13").await;
    let (_push_a, api_a) = mount_pushover().await;
    let (p1, _) = restarted_poller(dir.path(), &prom_a, &api_a, 0).await;
    p1.pass().await.unwrap();
    p1.pass().await.unwrap();

    // Backend fresh (probe age 0), rule returns []: a data gap, never a resolve.
    let prom_b = MockServer::start().await;
    mount_temp_rows(&prom_b, serde_json::json!([])).await;
    let (push_b, api_b) = mount_pushover().await;
    let (p2, db2) = restarted_poller(dir.path(), &prom_b, &api_b, 0).await;
    p2.pass().await.unwrap();
    p2.pass().await.unwrap();
    let st = db2.load_alert_states().unwrap();
    assert_eq!(st.len(), 1);
    assert_eq!(
        st[0].state, "firing",
        "empty result from a fresh backend holds firing"
    );
    assert!(
        push_b.received_requests().await.unwrap().is_empty(),
        "no resolve sent"
    );
}

// --- the panel's current value is evaluated at `now` --------------

#[tokio::test]
async fn range_start_is_aligned_so_the_last_point_is_now() {
    let dir = tmp_dir("r063-head");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "0"] }] }
        })))
        .mount(&server)
        .await;
    // Grid points 300 s apart, with the newest (a jump to 73) at "now".
    let now = chrono::Utc::now().timestamp() as f64;
    let vals: Vec<serde_json::Value> = (0..288)
        .map(|i| {
            let ts = now - (287 - i) as f64 * 300.0;
            serde_json::json!([ts, if i == 287 { "73" } else { "60" }])
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "matrix", "result": [{ "metric": { "instance": "web1:9100" }, "values": vals }] }
        })))
        .mount(&server)
        .await;
    let (poller, _db, cache) = build_poller(dir.path(), &server, 64).await;
    assert!(poller.pass().await.unwrap());
    assert!(poller.pass().await.unwrap()); // an extension pass keeps the head

    // Every range request ends a whole number of steps after its start, so
    // Prometheus's last evaluation is at `end` (= now), not up to 300 s back.
    for r in server.received_requests().await.unwrap() {
        if r.url.path() != "/api/v1/query_range" {
            continue;
        }
        let q: std::collections::HashMap<String, String> =
            r.url.query_pairs().into_owned().collect();
        let (start, end): (f64, f64) = (q["start"].parse().unwrap(), q["end"].parse().unwrap());
        let steps = (end - start) / 300.0;
        assert!(
            (steps - steps.round()).abs() < 1e-6 && steps >= 1.0,
            "start {start} end {end}"
        );
    }
    let snap = cache.get();
    let web1 = &snap.entities[0];
    assert_eq!(
        web1.panels[0].current,
        Some(73.0),
        "current is the head sample at now"
    );
    assert_eq!(web1.panels[0].series.points.last().map(|p| p.v), Some(73.0));
}

// --- info never repeats; page does -------------------------------

async fn repeat_count(sev: Severity) -> usize {
    let dir = tmp_dir(&format!("r037-repeat-{}", sev.as_str()));
    let prom = MockServer::start().await;
    mount_temp_fixtures(&prom, "13").await;
    let (push, api) = mount_pushover().await;
    let mut c = cfg(dir.path(), &prom.uri(), 64);
    c.alerts.default_for = Dur::from_secs(0);
    c.alerts.repeat_interval = Dur::from_secs(1);
    c.alerts.rules[0].severity = sev;
    c.pushover.app_token = "t".into();
    c.pushover.users = vec!["u".into()];
    c.pushover.api_url = api;
    let c = Arc::new(c);
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let p = poller::Poller::new(
        c,
        Arc::clone(&db),
        disc,
        Arc::new(cache::Cache::new()),
        pover,
    );
    p.pass().await.unwrap(); // pending
    p.pass().await.unwrap(); // firing: queued + delivered
    for _ in 0..2 {
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        p.pass().await.unwrap(); // repeat due for page, never for info
        p.pass().await.unwrap(); // deliver anything queued
    }
    let n = push.received_requests().await.unwrap().len();
    n
}

#[tokio::test]
async fn info_never_repeats_but_page_does() {
    assert_eq!(
        repeat_count(Severity::Info).await,
        1,
        "info: the firing notification only"
    );
    assert!(
        repeat_count(Severity::Page).await >= 2,
        "page repeats after repeat_interval"
    );
}

// --- on_ack — an acked alert repeats only with "continue" --------

/// A temp-rule poller against wiremock with a Pushover mock: `for` 0 s,
/// `repeat_interval` 1 s, one Pushover user. `tweak` adjusts the config
/// before the poller is built.
/// Shared setup for the notification tests: temp fixtures, a
/// Pushover mock, `default_for = 0s`, `repeat_interval = 1s`. Returns the
/// Prometheus mock server too: the poller keeps only its URI, so the caller
/// must hold the handle for the test's duration (a dropped wiremock server
/// is recycled into the crate's shared pool and can be re-mounted by a
/// parallel test).
async fn temp_harness(
    tag: &str,
    tweak: impl FnOnce(&mut Config),
) -> (poller::Poller, Arc<Db>, MockServer, tmp::TmpDir, MockServer) {
    let dir = tmp_dir(tag);
    // A dedicated (non-pooled) server: a fresh OS port per test, so parallel
    // tests can never share a listener or each other's mounted mocks.
    let prom = MockServer::builder().start().await;
    mount_temp_fixtures(&prom, "13").await;
    let (push, api) = mount_pushover().await;
    let mut c = cfg(dir.path(), &prom.uri(), 64);
    c.alerts.default_for = Dur::from_secs(0);
    c.alerts.repeat_interval = Dur::from_secs(1);
    c.pushover.app_token = "t".into();
    c.pushover.users = vec!["u".into()];
    c.pushover.api_url = api;
    tweak(&mut c);
    let c = Arc::new(c);
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let p = poller::Poller::new(
        c,
        Arc::clone(&db),
        disc,
        Arc::new(cache::Cache::new()),
        pover,
    );
    (p, db, push, dir, prom)
}

/// `n` passes, each 1.1 s after the last (the repeat interval is 1 s).
async fn spaced_passes(p: &poller::Poller, n: usize) {
    for _ in 0..n {
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        p.pass().await.unwrap();
    }
}

/// The temp rule's db state, "" if it has not reached the db yet.
fn temp_rule_state(db: &Db) -> String {
    db.load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == "host.temp.high")
        .map(|s| s.state)
        .unwrap_or_default()
}

/// Fire the temp rule, ack it, then let two repeat intervals elapse. Returns
/// (pushover deliveries, final alert state).
async fn acked_repeat_count(on_ack: config::OnAck) -> (usize, String) {
    let tag = match on_ack {
        config::OnAck::Suppress => "suppress",
        config::OnAck::Continue => "continue",
    };
    let (p, db, push, _dir, _prom) =
        temp_harness(&format!("r076-{tag}"), |c| c.alerts.on_ack = on_ack).await;
    p.pass().await.unwrap(); // pending
    p.pass().await.unwrap(); // firing: queued + delivered
    let ok = alert::ack(
        db.as_ref(),
        "host.temp.high",
        "web1",
        chrono::Utc::now().timestamp(),
        "test ack",
    )
    .unwrap();
    assert!(ok, "the firing alert acks");
    for _ in 0..2 {
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        p.pass().await.unwrap(); // repeat interval elapsed
        p.pass().await.unwrap(); // deliver anything queued
    }
    let n = push.received_requests().await.unwrap().len();
    let state = temp_rule_state(db.as_ref());
    (n, state)
}

#[tokio::test]
async fn acked_alert_repeats_only_when_on_ack_continue() {
    // Suppress (the default): the firing page only — the ack holds repeats.
    let (n, state) = acked_repeat_count(config::OnAck::Suppress).await;
    assert_eq!(n, 1, "suppress: no notification follows the ack");
    assert_eq!(state, "acked");
    // Continue: the acked alert re-notifies on the repeat interval…
    let (n, state) = acked_repeat_count(config::OnAck::Continue).await;
    assert!(
        n >= 2,
        "continue: at least one repeat after the ack, got {n}"
    );
    // …and stays acked — a repeat never rewrites the state to firing.
    assert_eq!(state, "acked");
}

// --- silences silence Pushover, not the state machine -----------

#[tokio::test]
async fn silenced_rule_fires_and_repeats_with_no_pushover() {
    let (p, db, push, _dir, _prom) = temp_harness("r084-silenced", |_| {}).await;
    let now = chrono::Utc::now().timestamp();
    db.add_silence("", "", "probe", now - 60, now + 3600, now)
        .unwrap();
    spaced_passes(&p, 4).await; // would be 3 deliveries without the silence
    assert_eq!(
        push.received_requests().await.unwrap().len(),
        0,
        "a silenced rule pages nothing, repeats included"
    );
    assert_eq!(
        temp_rule_state(db.as_ref()),
        "firing",
        "the state machine still runs under a silence"
    );
}

#[tokio::test]
async fn silence_removed_on_firing_alert_pages_once() {
    // An hour's repeat: with the harness's 1 s, a pass slowed by load let
    // the next one page again (build 87).
    let (p, db, push, _dir, _prom) = temp_harness("r084-lift", |c| {
        c.alerts.repeat_interval = Dur::from_secs(3600)
    })
    .await;
    let now = chrono::Utc::now().timestamp();
    let id = db
        .add_silence("", "", "probe", now - 60, now + 3600, now)
        .unwrap();
    spaced_passes(&p, 4).await;
    assert_eq!(push.received_requests().await.unwrap().len(), 0);
    // The silence lifts while the alert is still firing and was never
    // notified: the repeat path pages it once (last_notified is None)…
    db.remove_silence(id).unwrap();
    p.pass().await.unwrap();
    // …and the next pass is inside the repeat interval, so no second page.
    p.pass().await.unwrap();
    assert_eq!(
        push.received_requests().await.unwrap().len(),
        1,
        "one page when the silence lifts"
    );
    assert_eq!(temp_rule_state(db.as_ref()), "firing");
}

#[tokio::test]
async fn silence_for_another_rule_does_not_suppress() {
    let (p, db, push, _dir, _prom) = temp_harness("r084-foreign", |_| {}).await;
    let now = chrono::Utc::now().timestamp();
    db.add_silence("other.rule", "", "scoped", now - 60, now + 3600, now)
        .unwrap();
    spaced_passes(&p, 4).await;
    assert!(
        !push.received_requests().await.unwrap().is_empty(),
        "a foreign-rule silence leaves this rule paging"
    );
    assert_eq!(temp_rule_state(db.as_ref()), "firing");
}

// --- a `silence = "never"` rule ignores silences and acks ------

fn never_silence(c: &mut Config) {
    c.alerts
        .rules
        .iter_mut()
        .find(|r| r.id == "host.temp.high")
        .unwrap()
        .silence = config::SilencePolicy::Never;
}

#[tokio::test]
async fn never_silence_rule_pages_through_every_silence() {
    let (p, db, push, _dir, _prom) = temp_harness("r155-silence", never_silence).await;
    let now = chrono::Utc::now().timestamp();
    // The exact pair (stored directly, as one made before the marker would
    // be) and a whole-fleet wildcard: neither holds the page.
    db.add_silence("host.temp.high", "web1", "old", now - 60, now + 3600, now)
        .unwrap();
    db.add_silence("", "", "fleet", now - 60, now + 3600, now)
        .unwrap();
    spaced_passes(&p, 4).await;
    assert!(
        push.received_requests().await.unwrap().len() >= 2,
        "a never-silence rule pages and repeats under silences"
    );
    assert_eq!(temp_rule_state(db.as_ref()), "firing");
}

#[tokio::test]
async fn never_silence_rule_repeats_after_an_ack_under_suppress() {
    let (p, db, push, _dir, _prom) = temp_harness("r155-ack", |c| {
        never_silence(c);
        c.alerts.on_ack = config::OnAck::Suppress;
    })
    .await;
    p.pass().await.unwrap(); // pending
    p.pass().await.unwrap(); // firing: queued + delivered
    assert!(alert::ack(
        db.as_ref(),
        "host.temp.high",
        "web1",
        chrono::Utc::now().timestamp(),
        "test ack"
    )
    .unwrap());
    for _ in 0..2 {
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        p.pass().await.unwrap();
        p.pass().await.unwrap();
    }
    let n = push.received_requests().await.unwrap().len();
    assert!(
        n >= 2,
        "the ack does not hold a never-silence rule's repeats, got {n}"
    );
    assert_eq!(
        temp_rule_state(db.as_ref()),
        "acked",
        "the ack itself still records"
    );
}

// --- renotify = "on_display_change" -----------------------------

/// Fire the temp rule at 13 (and ack it when asked), change the value to 14,
/// and return the Pushover deliveries. Repeats are an hour away.
async fn display_change_pushes(tag: &str, renotify: bool, ack: bool) -> usize {
    let (p, db, push, _dir, prom) = temp_harness(tag, |c| {
        c.alerts.repeat_interval = Dur::from_secs(3600);
        if renotify {
            c.alerts
                .rules
                .iter_mut()
                .find(|r| r.id == "host.temp.high")
                .unwrap()
                .renotify = Some(config::Renotify::OnDisplayChange);
        }
    })
    .await;
    p.pass().await.unwrap(); // pending
    p.pass().await.unwrap(); // firing: queued + delivered
    if ack {
        assert!(alert::ack(
            db.as_ref(),
            "host.temp.high",
            "web1",
            chrono::Utc::now().timestamp(),
            "test ack"
        )
        .unwrap());
    }
    p.pass().await.unwrap(); // same value: nothing new
    prom.reset().await;
    mount_temp_fixtures(&prom, "14").await;
    p.pass().await.unwrap(); // the value changes
    p.pass().await.unwrap(); // deliver anything queued
    p.pass().await.unwrap(); // and nothing more at the same value
    push.received_requests().await.unwrap().len()
}

#[tokio::test]
async fn renotify_pages_again_when_the_display_value_changes() {
    assert_eq!(
        display_change_pushes("r157-on", true, false).await,
        2,
        "firing: 13 then 14"
    );
    assert_eq!(
        display_change_pushes("r157-acked", true, true).await,
        2,
        "acked: the change still pages"
    );
    assert_eq!(
        display_change_pushes("r157-off", false, false).await,
        1,
        "without the key: one page"
    );
    assert_eq!(
        display_change_pushes("r157-off-acked", false, true).await,
        1
    );
}

#[tokio::test]
async fn renotify_change_across_a_data_gap_still_pages() {
    let (p, _db, push, _dir, prom) = temp_harness("r157-gap", |c| {
        c.alerts.repeat_interval = Dur::from_secs(3600);
        c.alerts
            .rules
            .iter_mut()
            .find(|r| r.id == "host.temp.high")
            .unwrap()
            .renotify = Some(config::Renotify::OnDisplayChange);
    })
    .await;
    p.pass().await.unwrap(); // pending
    p.pass().await.unwrap(); // firing at 13: delivered
    prom.reset().await;
    mount_temp_rows(&prom, serde_json::json!([])).await;
    p.pass().await.unwrap(); // gap: holds, pages nothing
    assert_eq!(
        push.received_requests().await.unwrap().len(),
        1,
        "a gap is not a change"
    );
    prom.reset().await;
    mount_temp_fixtures(&prom, "14").await;
    p.pass().await.unwrap(); // back at 14: 13 -> 14 pages
    p.pass().await.unwrap(); // deliver
    assert_eq!(
        push.received_requests().await.unwrap().len(),
        2,
        "the change across the gap pages"
    );
}

// --- renotify = { on_label_change = "ends" } ------------

fn ends_rule(c: &mut Config) {
    let r = c
        .alerts
        .rules
        .iter_mut()
        .find(|r| r.id == "host.temp.high")
        .unwrap();
    r.summary = "{{entity}} temp {{value}}, ends {{ends}}".into();
    r.renotify = Some(config::Renotify::OnLabelChange("ends".into()));
}

async fn mount_ends(prom: &MockServer, ends: &str) {
    prom.reset().await;
    mount_temp_rows(
        prom,
        serde_json::json!([{ "metric": { "instance": "web1:9100", "ends": ends }, "value": [1700000000, "13"] }]),
    )
    .await;
}

/// a fresh poller over the same database and backends: a restart.
fn restarted(dir: &std::path::Path, prom: &MockServer, push: &MockServer) -> poller::Poller {
    let mut c = cfg(dir, &prom.uri(), 64);
    c.alerts.default_for = Dur::from_secs(0);
    c.alerts.repeat_interval = Dur::from_secs(3600);
    c.pushover.app_token = "t".into();
    c.pushover.users = vec!["u".into()];
    c.pushover.api_url = format!("{}/1/messages.json", push.uri());
    ends_rule(&mut c);
    let c = Arc::new(c);
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    poller::Poller::new(c, db, disc, Arc::new(cache::Cache::new()), pover)
}

async fn pushes(push: &MockServer) -> usize {
    push.received_requests().await.unwrap().len()
}

#[tokio::test]
async fn renotify_pages_once_when_the_named_label_changes() {
    for ack in [false, true] {
        let (p, db, push, _dir, prom) = temp_harness(&format!("r293-{ack}"), |c| {
            c.alerts.repeat_interval = Dur::from_secs(3600);
            ends_rule(c);
        })
        .await;
        mount_ends(&prom, "2027-01-05").await;
        p.pass().await.unwrap(); // pending
        p.pass().await.unwrap(); // firing: one page
        if ack {
            let now = chrono::Utc::now().timestamp();
            assert!(alert::ack(db.as_ref(), "host.temp.high", "web1", now, "test ack").unwrap());
        }
        p.pass().await.unwrap(); // same date: nothing
        assert_eq!(pushes(&push).await, 1, "acked={ack}: one page at firing");
        prom.reset().await;
        mount_temp_rows(&prom, serde_json::json!([])).await;
        p.pass().await.unwrap(); // a gap is not a change
        mount_ends(&prom, "2027-01-12").await;
        p.pass().await.unwrap(); // the date changes: paged
        p.pass().await.unwrap(); // deliver; the same date again: nothing
        p.pass().await.unwrap();
        let sent = push.received_requests().await.unwrap();
        assert_eq!(sent.len(), 2, "acked={ack}: one more page for the new date");
        let body = String::from_utf8_lossy(&sent[1].body).to_string();
        assert!(
            body.contains("2027-01-12"),
            "the page names the new date: {body}"
        );
    }
}

#[tokio::test]
async fn renotify_label_change_across_a_restart_pages_once() {
    let (p, _db, push, dir, prom) = temp_harness("r293-restart", |c| {
        c.alerts.repeat_interval = Dur::from_secs(3600);
        ends_rule(c);
    })
    .await;
    mount_ends(&prom, "2027-01-05").await;
    p.pass().await.unwrap();
    p.pass().await.unwrap(); // firing: one page
    drop(p);
    let p = restarted(dir.path(), &prom, &push);
    p.pass().await.unwrap(); // same date after the restart: nothing
    p.pass().await.unwrap();
    assert_eq!(pushes(&push).await, 1, "a restart alone pages nothing");
    drop(p);
    mount_ends(&prom, "2027-01-12").await;
    let p = restarted(dir.path(), &prom, &push);
    p.pass().await.unwrap(); // a new date while down: paged
    p.pass().await.unwrap();
    p.pass().await.unwrap();
    assert_eq!(
        pushes(&push).await,
        2,
        "the change made while down pages once"
    );
}

// --- resolved events keep the firing's words --------------------

/// Discovery + freshness + panel data, and the `down_probe` query of the
/// rule with a caller-chosen result vector: the fire phase serves a
/// row labelled reason="connect", the resolve phase only the labelless
/// `or vector(0)` row — exactly what a real rule emits on recovery.
async fn mount_down_probe(server: &MockServer, rows: serde_json::Value) {
    mount_discovery_async(server, &["web"], &["web1:9100"]).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "success", "data": {"resultType": "vector", "result": [{"metric": {}, "value": [1700000000, "0"]}]}}))
        )
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "down_probe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "success", "data": {"resultType": "vector", "result": rows}})))
        .mount(server)
        .await;
    let cat = catalog::Catalog::default();
    for (entity, kind) in [
        ("web1", catalog::EntityKind::Host),
        ("web", catalog::EntityKind::Service),
    ] {
        for spec in cat.panels_for(kind) {
            Mock::given(method("GET"))
                .and(path("/api/v1/query_range"))
                .and(query_param("query", spec.render_expr(entity)))
                .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
                .mount(server)
                .await;
        }
    }
}

#[tokio::test]
async fn resolved_event_keeps_the_firing_labels() {
    let (p, db, push, _dir, prom) = temp_harness("r098-resolve-words", |c| {
        c.alerts.rules = vec![Rule {
            id: "host.down.reason".into(),
            summary: "{{entity}} is down ({{reason}})".into(),
            description: "down with reason {{reason}}".into(),
            expr: "down_probe".into(),
            entity: "web1".into(),
            severity: Severity::Warn,
            for_duration: None,
            samples_expr: None,
            display: None,
            silence: Default::default(),
            renotify: None,
            gap: None,
            owner: None,
            unit: None,
        }];
    })
    .await;

    // Firing: the deciding row carries reason="connect".
    prom.reset().await;
    mount_down_probe(
        &prom,
        serde_json::json!([{ "metric": { "reason": "connect" }, "value": [1700000000, "1"] }]),
    )
    .await;
    p.pass().await.unwrap(); // pending (for = 0)
    p.pass().await.unwrap(); // firing: pages the firing sentence
    let st = db
        .load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == "host.down.reason")
        .unwrap();
    assert_eq!(st.state, "firing");
    assert_eq!(
        st.summary, "web1 is down (connect)",
        "the firing words are stored"
    );

    // Recovery: only the labelless `or vector(0)` row answers.
    prom.reset().await;
    mount_down_probe(
        &prom,
        serde_json::json!([{ "metric": {}, "value": [1700000000, "0"] }]),
    )
    .await;
    p.pass().await.unwrap(); // resolved: event + queued page, delivered same pass
    p.pass().await.unwrap(); // inside the repeat interval: nothing more

    let ev = db
        .recent_events(20)
        .unwrap()
        .into_iter()
        .find(|e| e.rule_id == "host.down.reason" && e.state == "resolved")
        .unwrap();
    // Not "web1 is down" (the labelless render) — the firing's words.
    assert_eq!(
        ev.summary, "web1 is down (connect)",
        "the resolved event keeps the firing summary"
    );
    assert_eq!(
        ev.description, "down with reason connect",
        "the resolved event keeps the firing description"
    );

    let reqs = push.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2, "one firing page, one resolved page");
    let body = String::from_utf8(reqs[1].body.clone()).unwrap();
    assert!(
        body.contains("resolved%3A+web1+is+down+%28connect%29"),
        "the resolved Pushover message keeps the firing words: {body}"
    );
}

/// an alert that resolves while still pending keeps the words it
/// was opened with. Its display value is gone by then, and a fresh render
/// reads "metrics are n/a old" (seen on mon1, 25 Oct).
#[tokio::test]
async fn resolved_from_pending_keeps_the_pending_words() {
    let (p, db, _push, _dir, prom) = temp_harness("r198-pending-words", |c| {
        c.alerts.rules = vec![Rule {
            id: "metrics.stale".into(),
            summary: "{{entity}} metrics are {{value}} old".into(),
            description: String::new(),
            expr: "down_probe".into(),
            entity: "web1".into(),
            severity: Severity::Warn,
            for_duration: Some(Dur::from_secs(3600)),
            samples_expr: None,
            display: Some("age_probe".into()),
            silence: Default::default(),
            renotify: None,
            gap: None,
            owner: None,
            unit: Some("min".into()),
        }];
    })
    .await;
    let age = |rows: serde_json::Value| {
        Mock::given(method("GET"))
            .and(path("/api/v1/query"))
            .and(query_param("query", "age_probe"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "success", "data": {"resultType": "vector", "result": rows}})))
    };
    prom.reset().await;
    mount_down_probe(
        &prom,
        serde_json::json!([{ "metric": {}, "value": [1700000000, "1"] }]),
    )
    .await;
    age(serde_json::json!([{ "metric": {}, "value": [1700000000, "5.5"] }]))
        .mount(&prom)
        .await;
    p.pass().await.unwrap(); // pending (for = 1 h)
                             // Recovered: the rule reads 0 and the display query has no sample.
    prom.reset().await;
    mount_down_probe(
        &prom,
        serde_json::json!([{ "metric": {}, "value": [1700000000, "0"] }]),
    )
    .await;
    age(serde_json::json!([])).mount(&prom).await;
    p.pass().await.unwrap();
    let ev = db
        .recent_events(20)
        .unwrap()
        .into_iter()
        .find(|e| e.rule_id == "metrics.stale" && e.state == "resolved")
        .expect("a resolved event");
    assert_eq!(ev.summary, "web1 metrics are 5.5 min old");
}

// --- produced-at clock for relayed services (ARCH D12) -----------

async fn mount_relay(server: &MockServer, generated_at: f64, rule_value: &str) {
    server.reset().await;
    mount_discovery_async(server, &["batch"], &["db1:9100"]).await;
    let vec1 = |v: String| {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [{ "metric": { "service": "batch" }, "value": [1700000000, v] }] }
        }))
    };
    // The backend itself is fresh: node_exporter keeps scraping the file.
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(vec1("0".into()))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "max(batch_metrics_generated_timestamp_seconds{service=\"batch\"})",
        ))
        .respond_with(vec1(format!("{generated_at}")))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "batch_failed{service=\"batch\"}"))
        .respond_with(vec1(rule_value.into()))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
        .mount(server)
        .await;
}

fn relay_poller(
    dir: &std::path::Path,
    server: &MockServer,
    for_secs: i64,
) -> (poller::Poller, Arc<Db>, Arc<cache::Cache>) {
    let mut c = cfg(dir, &server.uri(), 64);
    c.services = vec![config::ServiceConfig {
        host: None,
        name: "batch".into(),
        ingress: config::Ingress::Relay,
        produced_at: Some(
            "max(batch_metrics_generated_timestamp_seconds{service=\"{entity}\"})".into(),
        ),
        alive: None,
        alive_for: None,
        stale_severity: None,
        events: vec![],
        profile: config::Profile::Requests,
        schedule: None,
        units: None,
        report: None,
        known_logs: vec![],
        jobs: vec![],
    }];
    c.alerts.rules = vec![Rule {
        id: "batch.failed".into(),
        summary: "batch failed".into(),
        description: "d".into(),
        expr: "batch_failed{service=\"{entity}\"}".into(),
        entity: "batch".into(),
        severity: Severity::Page,
        for_duration: Some(Dur::from_secs(for_secs)),
        samples_expr: None,
        display: None,
        silence: Default::default(),
        renotify: None,
        gap: None,
        owner: None,
        unit: None,
    }];
    let c = Arc::new(c);
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let cache = Arc::new(cache::Cache::new());
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    (
        poller::Poller::new(c, Arc::clone(&db), disc, Arc::clone(&cache), pover),
        db,
        cache,
    )
}

#[tokio::test]
async fn frozen_relay_goes_stale_and_holds_firing_even_when_it_reads_healthy() {
    let dir = tmp_dir("r048-firing");
    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp() as f64;
    mount_relay(&server, now - 30.0, "1").await;
    let (p, db, cache) = relay_poller(dir.path(), &server, 0);
    p.pass().await.unwrap(); // pending
    p.pass().await.unwrap(); // firing
    assert_eq!(db.load_alert_states().unwrap()[0].state, "firing");
    let snap = cache.get();
    let batch = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "batch")
        .unwrap();
    assert!(!batch.stale, "fresh relay is not stale");

    // The writer dies an hour ago; node_exporter re-serves the file, and the
    // frozen file even reads healthy. That is a gap: firing must hold.
    let frozen = now - 3600.0;
    mount_relay(&server, frozen, "0").await;
    p.pass().await.unwrap();
    p.pass().await.unwrap();
    let st = db.load_alert_states().unwrap();
    assert_eq!(
        st[0].state, "firing",
        "a frozen relay never resolves an alert"
    );
    let snap = cache.get();
    let batch = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "batch")
        .unwrap();
    assert!(
        batch.stale,
        "frozen relay is stale although its series are scraped"
    );
    assert_eq!(batch.produced_at, Some(frozen as i64));
}

#[tokio::test]
async fn frozen_relay_does_not_advance_pending_and_narrates_last_produced() {
    let dir = tmp_dir("r048-pending");
    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp() as f64;
    let frozen = now - 3600.0;
    // Condition true on a file frozen an hour ago, for = 1 s: on the backend
    // clock this would fire at once; on the produced-at clock it cannot.
    mount_relay(&server, frozen, "1").await;
    let (p, db, cache) = relay_poller(dir.path(), &server, 1);
    for _ in 0..3 {
        p.pass().await.unwrap();
    }
    assert!(
        db.load_alert_states()
            .unwrap()
            .iter()
            .all(|s| s.state != "firing"),
        "no alert advances on a frozen relay"
    );
    let batch = db
        .list_entities()
        .unwrap()
        .into_iter()
        .find(|e| e.name == "batch")
        .unwrap();
    assert_eq!(batch.status, "stale");
    let snap = cache.get();
    let line = snap
        .feed
        .iter()
        .find(|f| f.title.contains("batch"))
        .map(|f| format!("{} / {}", f.title, f.support))
        .unwrap_or_default();
    assert!(line.contains("telemetry last produced at"), "feed: {line}");

    // The writer comes back: produced-at advances, the entity is fresh.
    mount_relay(&server, chrono::Utc::now().timestamp() as f64, "0").await;
    p.pass().await.unwrap();
    let batch = db
        .list_entities()
        .unwrap()
        .into_iter()
        .find(|e| e.name == "batch")
        .unwrap();
    assert_eq!(batch.status, "ok");
}

// --- probe first, panels degrade before rules ---------------------

#[tokio::test]
async fn tight_budget_keeps_probe_and_rules_and_drops_panels() {
    let dir = tmp_dir("r042-budget");
    let server = MockServer::start().await;
    mount_temp_fixtures(&server, "13").await;
    // Budget 2 = the probe + the one rule instance. Before rules took priority the panels
    // ran first and starved the rule.
    let (poller, db, cache) = build_poller(dir.path(), &server, 2).await;
    assert!(poller.pass().await.unwrap());
    let snap = cache.get();
    assert_eq!(
        snap.backends[0].status,
        cache::BackendStatus::Ok,
        "the probe always runs"
    );
    assert!(
        snap.entities.iter().all(|e| e
            .panels
            .iter()
            .all(|p| p.left_out && p.series.points.is_empty())),
        "panels degrade first"
    );
    let st = db.load_alert_states().unwrap();
    let state = |id: &str| {
        st.iter()
            .find(|s| s.rule_id == id)
            .map(|s| s.state.as_str())
    };
    assert_eq!(
        state("host.temp.high"),
        Some("pending"),
        "the rule still evaluated"
    );
    assert_eq!(
        state(poller::QUERY_BUDGET_RULE_ID),
        Some("pending"),
        "the cap is known"
    );
    assert_eq!(st.len(), 2);
    assert_eq!(snap.pass_queries, 2);
}

#[tokio::test]
async fn zero_budget_still_probes_and_never_reads_as_backend_down() {
    let dir = tmp_dir("r042-zero");
    let server = MockServer::start().await;
    mount_temp_fixtures(&server, "13").await;
    let (poller, _db, cache) = build_poller(dir.path(), &server, 0).await;
    assert!(poller.pass().await.unwrap());
    let snap = cache.get();
    assert_eq!(
        snap.backends[0].status,
        cache::BackendStatus::Ok,
        "a spent budget is not a dead backend"
    );
}

// --- a skipped rule is named in the snapshot, and demand counts it -

#[tokio::test]
async fn skipped_rule_is_named_and_counts_toward_demand() {
    let dir = tmp_dir("r082-skip");
    let server = MockServer::start().await;
    mount_temp_fixtures(&server, "13").await;
    // Budget 1: the freshness probe spends it; the one rule instance skips.
    let (poller, _db, cache) = build_poller(dir.path(), &server, 1).await;
    assert!(poller.pass().await.unwrap());
    let snap = cache.get();
    assert_eq!(snap.pass_queries, 1, "only the probe ran");
    assert_eq!(
        snap.rules_skipped.len(),
        1,
        "the skipped rule is named, not just counted"
    );
    let s = &snap.rules_skipped[0];
    assert_eq!(
        (s.rule_id.as_str(), s.entity.as_str()),
        ("host.temp.high", "web1")
    );
    assert!(s.summary.contains("was not checked"), "{}", s.summary);
    assert!(
        s.summary.contains("query budget (1 per pass)"),
        "{}",
        s.summary
    );
    // The skipped rule (and the skipped panels) still cost against the cap.
    assert!(
        snap.pass_demand > snap.pass_queries,
        "demand {} must exceed issued {}: the skipped rule counts",
        snap.pass_demand,
        snap.pass_queries
    );
}

// --- self-metric counters survive a restart ------------------------

#[tokio::test]
async fn delivery_and_pass_counters_are_persisted() {
    let dir = tmp_dir("r044-counters");
    let prom = MockServer::start().await;
    mount_temp_fixtures(&prom, "13").await;
    let (_push, api) = mount_pushover().await;
    let (p, db) = restarted_poller(dir.path(), &prom, &api, 0).await;
    p.pass().await.unwrap(); // pending
    p.pass().await.unwrap(); // firing, queued and delivered
    assert_eq!(
        db.counter("curlew_passes_total", "outcome=\"ok\"").unwrap(),
        2
    );
    assert!(db.counter("curlew_queries_total", "").unwrap() >= 4);
    assert_eq!(
        db.counter(
            "curlew_notifications_total",
            "channel=\"pushover\",outcome=\"delivered\""
        )
        .unwrap(),
        1
    );
    assert_eq!(
        db.counter("curlew_pushover_messages_total", "severity=\"warn\"")
            .unwrap(),
        1
    );
    drop((p, db));
    let db2 = Db::open(&dir.join("curlew.db")).unwrap();
    assert_eq!(
        db2.counter("curlew_passes_total", "outcome=\"ok\"")
            .unwrap(),
        2,
        "counters survive a restart"
    );
}

// --- liveness and the relay-gap rule (ARCH D14) --------------------

/// Relayed service "batch" on host db1. `host_up = false` drops db1's
/// node-job series from discovery (the host stopped reporting).
async fn mount_liveness(server: &MockServer, generated_at: f64, alive: &str, host_up: bool) {
    server.reset().await;
    let ok = |data: serde_json::Value| {
        ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"status": "success", "data": data}))
    };
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{service=~\".+\"}"))
        .respond_with(ok(serde_json::json!([{"__name__": "batch_up", "service": "batch", "instance": "db1:9100"}])))
        .mount(server)
        .await;
    let hosts = if host_up {
        serde_json::json!([{"__name__": "up", "job": "node", "instance": "db1:9100"}])
    } else {
        serde_json::json!([])
    };
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{job=\"node\"}"))
        .respond_with(ok(hosts))
        .mount(server)
        .await;
    let vec1 = |labels: serde_json::Value, v: String| {
        ok(
            serde_json::json!({"resultType": "vector", "result": [{ "metric": labels, "value": [1700000000, v] }]}),
        )
    };
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(vec1(serde_json::json!({}), "0".into()))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "max(batch_metrics_generated_timestamp_seconds{service=\"batch\"})",
        ))
        .respond_with(vec1(
            serde_json::json!({"service": "batch"}),
            format!("{generated_at}"),
        ))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "(batch_up{service=\"batch\"}) == bool 0",
        ))
        .respond_with(vec1(
            serde_json::json!({"service": "batch", "reason": "connect"}),
            alive.into(),
        ))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ok(
            serde_json::json!({"resultType": "matrix", "result": []}),
        ))
        .mount(server)
        .await;
}

fn liveness_poller(dir: &std::path::Path, server: &MockServer) -> (poller::Poller, Arc<Db>) {
    let mut c = cfg(dir, &server.uri(), 64);
    c.alerts.rules = vec![];
    c.alerts.default_for = Dur::from_secs(0);
    c.services = vec![config::ServiceConfig {
        host: None,
        name: "batch".into(),
        ingress: config::Ingress::Relay,
        produced_at: Some(
            "max(batch_metrics_generated_timestamp_seconds{service=\"{entity}\"})".into(),
        ),
        alive: Some("batch_up{service=\"{entity}\"}".into()),
        alive_for: None,
        stale_severity: Some(config::StaleSeverity::Page),
        events: vec![],
        profile: config::Profile::Requests,
        schedule: None,
        units: None,
        report: None,
        known_logs: vec![],
        jobs: vec![],
    }];
    c.add_service_rules();
    let c = Arc::new(c);
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    (
        poller::Poller::new(
            c,
            Arc::clone(&db),
            disc,
            Arc::new(cache::Cache::new()),
            pover,
        ),
        db,
    )
}

fn firing_summaries(db: &Db) -> Vec<String> {
    let mut v: Vec<String> = db
        .load_alert_states()
        .unwrap()
        .into_iter()
        .filter(|s| s.state == "firing")
        .map(|s| s.summary)
        .collect();
    v.sort();
    v
}

/// mon1 rebooted 12 Dec 08:57Z: Curlew came up before Prometheus, so it
/// had no produced-at clock for any relayed service, and every relay_stale
/// rule fired (shop's paged) and resolved 30 s later. A backend that
/// doesn't answer is a gap: the rule holds.
#[tokio::test]
async fn relay_stale_holds_while_the_backend_is_down() {
    let now = chrono::Utc::now().timestamp() as f64;
    let dir = tmp_dir("relay-backend-down");
    let server = MockServer::start().await;
    let (p, db) = liveness_poller(dir.path(), &server);
    p.pass().await.unwrap();
    p.pass().await.unwrap();
    let firing = firing_summaries(&db);
    assert!(
        firing
            .iter()
            .all(|s| s.starts_with("metrics backend unreachable")),
        "{firing:?}"
    );

    mount_liveness(&server, now - 30.0, "1", true).await;
    p.pass().await.unwrap();
    assert_eq!(firing_summaries(&db), Vec::<String>::new());
}

#[tokio::test]
async fn three_failures_three_sentences() {
    let now = chrono::Utc::now().timestamp() as f64;

    // 1. Service down, relay healthy: alive = 0 pages with its reason, and
    //    the entity is down with no user rule configured.
    let dir = tmp_dir("r049-down");
    let server = MockServer::start().await;
    mount_liveness(&server, now - 30.0, "1", true).await;
    let (p, db) = liveness_poller(dir.path(), &server);
    p.pass().await.unwrap();
    p.pass().await.unwrap();
    assert_eq!(firing_summaries(&db), vec!["batch is down (connect)"]);
    let batch = db
        .list_entities()
        .unwrap()
        .into_iter()
        .find(|e| e.name == "batch")
        .unwrap();
    assert_eq!(batch.status, "down");

    // 2. Relay stuck: the telemetry-stopped rule fires at stale_severity;
    //    the liveness rule holds (unknown), and the word is "stale".
    let dir = tmp_dir("r049-stuck");
    let server = MockServer::start().await;
    mount_liveness(&server, now - 3600.0, "0", true).await;
    let (p, db) = liveness_poller(dir.path(), &server);
    p.pass().await.unwrap();
    p.pass().await.unwrap();
    assert_eq!(firing_summaries(&db), vec!["batch's telemetry stopped"]);
    let st = db.load_alert_states().unwrap();
    let stopped = st
        .iter()
        .find(|s| s.rule_id == "curlew.relay_stale.batch")
        .unwrap();
    assert!(
        stopped.description.starts_with("last produced at "),
        "{}",
        stopped.description
    );
    let batch = db
        .list_entities()
        .unwrap()
        .into_iter()
        .find(|e| e.name == "batch")
        .unwrap();
    assert_eq!(batch.status, "stale", "a stopped relay is stale, not down");

    // 3. Host down: the service is unknown, and the sentence says why.
    let dir = tmp_dir("r049-host");
    let server = MockServer::start().await;
    mount_liveness(&server, now - 3600.0, "0", true).await;
    let (p, db) = liveness_poller(dir.path(), &server);
    p.pass().await.unwrap(); // discovers db1 and batch-on-db1
    mount_liveness(&server, now - 3600.0, "0", false).await;
    db.upsert_entity("db1", "host", None, "", (now - 3600.0) as i64)
        .unwrap();
    p.pass().await.unwrap();
    p.pass().await.unwrap();
    assert_eq!(
        firing_summaries(&db),
        vec!["batch is unknown: its host db1 stopped reporting"]
    );
}

#[test]
fn fill_labels_names_the_reason_or_drops_it() {
    let mut l = std::collections::BTreeMap::new();
    l.insert("reason".to_string(), "timeout".to_string());
    assert_eq!(
        poller::fill_labels("x is down ({{reason}})", Some(&l)),
        "x is down (timeout)"
    );
    assert_eq!(
        poller::fill_labels("x is down ({{reason}})", None),
        "x is down"
    );
    assert_eq!(poller::fill_labels("{{stage}} failed", None), " failed");
}

// --- the sentence carries the displayed quantity -------------------

#[tokio::test]
async fn display_expr_fills_the_sentence_and_the_stored_value() {
    let dir = tmp_dir("r055-display");
    let prom = MockServer::start().await;
    // The rule decides on the margin (3.9); the display query is the
    // temperature (71.9). Mounted first: wiremock prefers the earliest match.
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "max by (instance) (node_cpu_temp_celsius{instance=~\"web1:[0-9]+\"})"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [{ "metric": { "instance": "web1:9100" }, "value": [1700000000, "71.9"] }] }
        })))
        .mount(&prom)
        .await;
    mount_temp_fixtures(&prom, "3.9").await;
    let (_push, api) = mount_pushover().await;
    let mut c = cfg(dir.path(), &prom.uri(), 64);
    c.alerts.default_for = Dur::from_secs(0);
    c.alerts.rules[0].summary = "{{entity}} is running hot".into(); // no {{value}}: appended
    c.alerts.rules[0].description = "above the 68 °C comfort line".into();
    c.alerts.rules[0].display =
        Some("max by (instance) (node_cpu_temp_celsius{instance=~\"{entity}:[0-9]+\"})".into());
    c.pushover.app_token = "t".into();
    c.pushover.users = vec!["u".into()];
    c.pushover.api_url = api;
    let c = Arc::new(c);
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let p = poller::Poller::new(
        c,
        Arc::clone(&db),
        disc,
        Arc::new(cache::Cache::new()),
        pover,
    );
    p.pass().await.unwrap();
    p.pass().await.unwrap();
    let st = db.load_alert_states().unwrap();
    assert_eq!(st[0].state, "firing");
    assert_eq!(
        st[0].summary, "web1 is running hot (71.9 °C)",
        "the number is the temperature, appended"
    );
    assert_eq!(
        st[0].value,
        Some(71.9),
        "the card shows the display value, not the margin"
    );
}

/// Critique 7 Nov: a firing alert's sentence follows its number each pass
/// ("for 30.5 min" stood beside 166 min); a display miss keeps the last good one.
#[tokio::test]
async fn firing_sentence_follows_the_number() {
    let dir = tmp_dir("firing-sentence");
    let prom = MockServer::start().await;
    let display = "max by (instance) (node_cpu_temp_celsius{instance=~\"web1:[0-9]+\"})";
    let mount = |t: Option<&'static str>| {
        let prom = &prom;
        async move {
            prom.reset().await;
            if let Some(t) = t {
                Mock::given(method("GET"))
                    .and(path("/api/v1/query"))
                    .and(query_param("query", display))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "status": "success",
                        "data": { "resultType": "vector", "result": [{ "metric": { "instance": "web1:9100" }, "value": [1700000000, t] }] }
                    })))
                    .mount(prom)
                    .await;
            }
            mount_temp_fixtures(prom, "3.9").await;
        }
    };
    mount(Some("71.9")).await;
    let mut c = cfg(dir.path(), &prom.uri(), 64);
    c.alerts.default_for = Dur::from_secs(0);
    c.alerts.rules[0].summary = "{{entity}} is running hot".into();
    c.alerts.rules[0].display =
        Some("max by (instance) (node_cpu_temp_celsius{instance=~\"{entity}:[0-9]+\"})".into());
    let c = Arc::new(c);
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let p = poller::Poller::new(
        c,
        Arc::clone(&db),
        disc,
        Arc::new(cache::Cache::new()),
        pover,
    );
    p.pass().await.unwrap();
    p.pass().await.unwrap();
    assert_eq!(
        db.load_alert_states().unwrap()[0].summary,
        "web1 is running hot (71.9 °C)"
    );

    mount(Some("74.2")).await;
    p.pass().await.unwrap();
    let st = db.load_alert_states().unwrap();
    assert_eq!(st[0].state, "firing");
    assert_eq!(
        st[0].summary, "web1 is running hot (74.2 °C)",
        "the sentence follows"
    );

    mount(None).await;
    p.pass().await.unwrap();
    let st = db.load_alert_states().unwrap();
    assert_eq!(st[0].state, "firing");
    assert_eq!(
        st[0].summary, "web1 is running hot (74.2 °C)",
        "a display miss keeps the last good one"
    );
}

/// fire a rule (value 1) whose `display` answers with `rows`, unit
/// "days"; return the stored summary.
async fn display_summary(tag: &str, rows: serde_json::Value) -> String {
    let dir = tmp_dir(tag);
    let prom = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "cert_days_left{instance=~\"web1:[0-9]+\"}",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": rows }
        })))
        .mount(&prom)
        .await;
    mount_temp_fixtures(&prom, "1").await;
    let mut c = cfg(dir.path(), &prom.uri(), 64);
    c.alerts.default_for = Dur::from_secs(0);
    c.alerts.rules[0].summary = "{{entity}} certificate expires in {{value}}".into();
    c.alerts.rules[0].unit = Some("days".into());
    c.alerts.rules[0].display = Some("cert_days_left{instance=~\"{entity}:[0-9]+\"}".into());
    let c = Arc::new(c);
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let p = poller::Poller::new(
        c,
        Arc::clone(&db),
        disc,
        Arc::new(cache::Cache::new()),
        pover,
    );
    p.pass().await.unwrap();
    p.pass().await.unwrap();
    let st = db.load_alert_states().unwrap();
    assert_eq!(st[0].state, "firing");
    st[0].summary.clone()
}

#[tokio::test]
async fn display_with_no_value_never_shows_the_rule_value() {
    let s = display_summary("r153-empty", serde_json::json!([])).await;
    assert!(!s.contains("1.0 days") && !s.contains("1 days"), "{s}");
    assert_eq!(s, "web1 certificate expires in n/a");
    let s = display_summary(
        "r153-value",
        serde_json::json!([{ "metric": { "instance": "web1:9100" }, "value": [1700000000, "2.6"] }]),
    )
    .await;
    assert_eq!(s, "web1 certificate expires in 2.6 days");
}

#[tokio::test]
async fn display_miss_keeps_the_last_good_value() {
    let dir = tmp_dir("r153-keep");
    let prom = MockServer::start().await;
    let display = |v: Option<&str>| {
        let rows = match v {
            Some(v) => {
                serde_json::json!([{ "metric": { "instance": "web1:9100" }, "value": [1700000000, v] }])
            }
            None => serde_json::json!([]),
        };
        Mock::given(method("GET"))
            .and(path("/api/v1/query"))
            .and(query_param(
                "query",
                "cert_days_left{instance=~\"web1:[0-9]+\"}",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success", "data": { "resultType": "vector", "result": rows }
            })))
    };
    display(Some("2.6")).mount(&prom).await;
    mount_temp_fixtures(&prom, "1").await;
    let mut c = cfg(dir.path(), &prom.uri(), 64);
    c.alerts.default_for = Dur::from_secs(0);
    c.alerts.rules[0].unit = Some("days".into());
    c.alerts.rules[0].display = Some("cert_days_left{instance=~\"{entity}:[0-9]+\"}".into());
    let c = Arc::new(c);
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let p = poller::Poller::new(
        c,
        Arc::clone(&db),
        disc,
        Arc::new(cache::Cache::new()),
        pover,
    );
    p.pass().await.unwrap();
    p.pass().await.unwrap(); // firing at 2.6
    prom.reset().await;
    display(None).mount(&prom).await;
    mount_temp_fixtures(&prom, "1").await;
    p.pass().await.unwrap(); // the display misses
    let st = db.load_alert_states().unwrap();
    assert_eq!(st[0].state, "firing");
    assert_eq!(
        st[0].value,
        Some(2.6),
        "a display miss keeps the last good value"
    );
}

// --- events from timestamp-valued series (ARCH D13) ----------------

async fn mount_event_series(
    server: &MockServer,
    run_at: f64,
    failed_stage: Option<&str>,
    built_at: f64,
) {
    server.reset().await;
    mount_discovery_async(server, &["batch"], &["web1:9100"]).await;
    let ok = |rows: serde_json::Value| {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "success", "data": {"resultType": "vector", "result": rows}}))
    };
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(ok(serde_json::json!([{ "metric": {}, "value": [0, "0"] }])))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "max(batch_last_run_finished_timestamp_seconds{service=\"batch\"})"))
        .respond_with(ok(serde_json::json!([{ "metric": {"service": "batch"}, "value": [0, format!("{run_at}")] }])))
        .mount(server)
        .await;
    let stages = match failed_stage {
        Some(st) => serde_json::json!([
            { "metric": {"service": "batch", "stage": "ingest"}, "value": [0, "0"] },
            { "metric": {"service": "batch", "stage": st}, "value": [0, "2"] }
        ]),
        None => {
            serde_json::json!([{ "metric": {"service": "batch", "stage": "ingest"}, "value": [0, "0"] }])
        }
    };
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "batch_stage_failed{service=\"batch\"}",
        ))
        .respond_with(ok(stages))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "max by (version) (batch_built_at_timestamp_seconds{service=\"batch\"})"))
        .respond_with(ok(serde_json::json!([{ "metric": {"service": "batch", "version": "2.3.1"}, "value": [0, format!("{built_at}")] }])))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
        .mount(server)
        .await;
}

fn event_poller(
    dir: &std::path::Path,
    server: &MockServer,
) -> (poller::Poller, Arc<Db>, Arc<cache::Cache>) {
    let mut c = cfg(dir, &server.uri(), 64);
    c.alerts.rules = vec![];
    c.services = vec![config::ServiceConfig {
        host: None,
        name: "batch".into(),
        ingress: config::Ingress::Scrape,
        produced_at: None,
        alive: None,
        alive_for: None,
        stale_severity: None,
        events: vec![
            config::EventSource {
                class: config::EventClass::Run,
                at: "max(batch_last_run_finished_timestamp_seconds{service=\"{entity}\"})".into(),
                status: Some("batch_stage_failed{service=\"{entity}\"}".into()),
                label: None,
            },
            config::EventSource {
                class: config::EventClass::Deploy,
                at: "max by (version) (batch_built_at_timestamp_seconds{service=\"{entity}\"})"
                    .into(),
                status: None,
                label: None,
            },
        ],
        profile: config::Profile::Requests,
        schedule: None,
        units: None,
        report: None,
        known_logs: vec![],
        jobs: vec![],
    }];
    let c = Arc::new(c);
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let cache = Arc::new(cache::Cache::new());
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    (
        poller::Poller::new(c, Arc::clone(&db), disc, Arc::clone(&cache), pover),
        db,
        cache,
    )
}

#[tokio::test]
async fn run_and_deploy_events_land_at_their_own_moment_once() {
    let dir = tmp_dir("r051-events");
    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp() as f64;
    let (run1, built) = (now - 3.0 * 3600.0, now - 5.0 * 3600.0);
    mount_event_series(&server, run1, None, built).await;
    let (p, db, cache) = event_poller(dir.path(), &server);
    p.pass().await.unwrap();
    p.pass().await.unwrap(); // re-reading the same values adds nothing
    let evs = db.service_events_since(0).unwrap();
    assert_eq!(evs.len(), 2, "{evs:?}");
    let snap = cache.get();
    let run = snap
        .feed
        .iter()
        .find(|f| f.title.contains("run"))
        .expect("run item");
    assert_eq!(run.title, "batch's run finished ok");
    assert_eq!(
        run.at, run1 as i64,
        "placed at the series' value, not at detection"
    );
    assert_eq!(run.sev, "ok");
    let dep = snap
        .feed
        .iter()
        .find(|f| f.title.contains("deployed"))
        .expect("deploy item");
    assert_eq!(dep.title, "batch deployed 2.3.1");
    assert_eq!(dep.at, built as i64);

    // The next run fails at a stage; a restart does not duplicate anything.
    let run2 = now - 600.0;
    mount_event_series(&server, run2, Some("recommend"), built).await;
    let (p2, db2, cache2) = event_poller(dir.path(), &server);
    p2.pass().await.unwrap();
    assert_eq!(db2.service_events_since(0).unwrap().len(), 3);
    let failed = cache2
        .get()
        .feed
        .iter()
        .find(|f| f.at == run2 as i64)
        .cloned()
        .expect("failed run");
    assert_eq!(failed.title, "batch's run failed at stage recommend");
    assert_eq!(failed.sev, "warn");
}

// --- the scheduled profile ------------------------------------------

#[tokio::test]
async fn scheduled_service_reads_its_runs_not_request_panels() {
    let dir = tmp_dir("r039-sched");
    let server = MockServer::start().await;
    mount_discovery_async(&server, &["mi"], &["db1:9100"]).await;
    let now = chrono::Utc::now().timestamp() as f64;
    let ok = |rows: serde_json::Value| {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "success", "data": {"resultType": "vector", "result": rows}}))
    };
    let one =
        |v: f64| serde_json::json!([{ "metric": {"service": "mi"}, "value": [0, format!("{v}")] }]);
    for (q, rows) in [
        (
            "time() - max(timestamp(up))".to_string(),
            serde_json::json!([{ "metric": {}, "value": [0, "0"] }]),
        ),
        (
            "mi_last_run_finished_timestamp_seconds{service=\"mi\",scheduler=\"pipeline\"}".into(),
            one(now - 3600.0),
        ),
        (
            "mi_last_run_duration_seconds{service=\"mi\",scheduler=\"pipeline\"}".into(),
            one(4800.0),
        ),
        (
            "mi_scheduler_next_run_timestamp_seconds{service=\"mi\",scheduler=\"pipeline\"}".into(),
            one(now + 7200.0),
        ),
        ("min(mi_scheduler_armed{service=\"mi\"})".into(), one(1.0)),
        (
            "mi_last_run_stage_status{service=\"mi\",scheduler=\"pipeline\"}".into(),
            serde_json::json!([
            { "metric": {"service": "mi", "stage": "ingest"}, "value": [0, "3"] },
            { "metric": {"service": "mi", "stage": "recommend"}, "value": [0, "0"] }]),
        ),
        (
            "mi_source_last_ok_timestamp_seconds{service=\"mi\"}".into(),
            serde_json::json!([
            { "metric": {"service": "mi", "source": "fred"}, "value": [0, format!("{}", now - 3600.0)] },
            { "metric": {"service": "mi", "source": "edgar"}, "value": [0, format!("{}", now - 50.0 * 3600.0)] }]),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path("/api/v1/query"))
            .and(query_param("query", q))
            .respond_with(ok(rows))
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
        .mount(&server)
        .await;
    let mut c = cfg(dir.path(), &server.uri(), 64);
    c.alerts.rules = vec![];
    c.services = vec![config::ServiceConfig {
        host: None,
        name: "mi".into(),
        ingress: config::Ingress::Scrape,
        produced_at: None,
        alive: None,
        alive_for: None,
        stale_severity: None,
        events: vec![],
        profile: config::Profile::Scheduled,
        schedule: Some(config::ScheduleConfig {
            last_run: "mi_last_run_finished_timestamp_seconds{service=\"{entity}\",scheduler=\"pipeline\"}".into(),
            duration: Some("mi_last_run_duration_seconds{service=\"{entity}\",scheduler=\"pipeline\"}".into()),
            budget: Some(Dur::from_secs(5400)),
            next_run: Some("mi_scheduler_next_run_timestamp_seconds{service=\"{entity}\",scheduler=\"pipeline\"}".into()),
            armed: Some("min(mi_scheduler_armed{service=\"{entity}\"})".into()),
            stages: Some("mi_last_run_stage_status{service=\"{entity}\",scheduler=\"pipeline\"}".into()),
            stage_label: "stage".into(),
            sources: Some("mi_source_last_ok_timestamp_seconds{service=\"{entity}\"}".into()),
            source_label: "source".into(),
            fresh_within: Dur::from_secs(36 * 3600),
        }),
        units: None,
        report: None,
        known_logs: vec![],
        jobs: vec![],
    }];
    let c = Arc::new(c);
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let cache = Arc::new(cache::Cache::new());
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let p = poller::Poller::new(c, Arc::clone(&db), disc, Arc::clone(&cache), pover);
    p.pass().await.unwrap();
    let snap = cache.get();
    let mi = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "mi")
        .unwrap();
    let sv = mi.schedule.as_ref().expect("schedule view");
    assert_eq!(sv.last_run_at, Some((now - 3600.0) as i64));
    assert_eq!(sv.duration_s, Some(4800.0));
    assert_eq!(sv.budget_s, Some(5400.0));
    assert_eq!(sv.armed, Some(true));
    assert_eq!(
        sv.stages,
        vec![
            ("ingest".to_string(), "partial".to_string()),
            ("recommend".to_string(), "ok".to_string())
        ]
    );
    assert_eq!(sv.sources[0].0, "edgar", "stalest first");
    let ids: Vec<&str> = mi.panels.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["sched.duration"],
        "no request panels for a scheduled service"
    );
}

#[test]
fn run_status_prefers_failed_over_partial_and_names_the_stage() {
    let r = |stage: &str, v: f64| {
        let mut m = std::collections::BTreeMap::new();
        m.insert("stage".to_string(), stage.to_string());
        (m, Some(v))
    };
    assert_eq!(
        poller::run_status(&[r("ingest", 3.0), r("recommend", 0.0)]),
        ("partial", "ingest".to_string())
    );
    assert_eq!(
        poller::run_status(&[r("ingest", 3.0), r("fill", 2.0)]),
        ("failed", "fill".to_string())
    );
    assert_eq!(
        poller::run_status(&[r("ingest", 0.0), r("mark", 1.0)]),
        ("ok", String::new())
    );
    assert_eq!(
        poller::run_status(&[]),
        ("unknown", String::new()),
        "nothing to read is not ok"
    );
}

// --- the window SLO ---------------------------------------------------

fn nightly_slo() -> config::SloConfig {
    config::SloConfig {
        id: "mi.nightly".into(),
        entity: "mi".into(),
        objective: "nightly run ok before 07:00".into(),
        deadline: "07:00".into(),
        tz: "Europe/London".into(),
        days: "weekdays".into(),
        window_days: 30,
        allowed_bad: 1,
        severity: Severity::Warn,
        verdict: None,
        note: None,
    }
}

fn run(at: i64, status: &str) -> (String, String, i64, String, String) {
    ("mi".into(), "run".into(), at, status.into(), String::new())
}

#[test]
fn window_slo_counts_on_time_ok_days_since_history_began() {
    // All times Europe/London. Wed 30 Sep 09:00 is past the deadline, so
    // today counts.
    let now = 1_790_755_200; // Wed 30 Sep 09:00
    let events = vec![
        run(1_790_218_800, "ok"), // Thu 24 04:00 — first run: history starts here
        run(1_790_320_200, "ok"), // Fri 25 08:10 — ok but after 07:00: late = bad
        run(1_790_565_540, "ok"), // Mon 28 04:19 — good (Sat/Sun skipped)
        run(1_790_651_940, "partial"), // Tue 29 04:19 — partial = bad
        run(1_790_746_200, "ok"), // Wed 30 06:30 — good
    ];
    let v = poller::window_slo(&events, &nightly_slo(), now);
    assert_eq!((v.counted, v.good, v.bad), (5, 3, 2), "{v:?}");
    assert_eq!(
        v.since.as_deref(),
        Some("24 Sep"),
        "fewer days than the window: say since when"
    );
    assert_eq!(v.bad_days, vec!["2026-09-29", "2026-09-25"]);
    // Before today's deadline, today is not judged yet.
    let early = poller::window_slo(&events, &nightly_slo(), 1_790_744_400 - 3600); // Wed 05:00
    assert_eq!(early.counted, 4);
    // A day whose only run has an unreadable status is not counted.
    let mut with_unknown = events.clone();
    with_unknown.push(run(1_790_133_000, "unknown")); // Wed 23 04:10
    assert_eq!(
        poller::window_slo(&with_unknown, &nightly_slo(), now).counted,
        5
    );
    // No run history at all: nothing counted, nothing bad.
    assert_eq!(poller::window_slo(&[], &nightly_slo(), now).bad, 0);
}

#[tokio::test]
async fn slo_out_of_budget_fires_its_built_in_rule() {
    let dir = tmp_dir("r047-slo");
    let server = MockServer::start().await;
    mount_discovery_async(&server, &["mi"], &["db1:9100"]).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "success", "data": {"resultType": "vector", "result": [{"metric": {}, "value": [0, "0"]}]}})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
        .mount(&server)
        .await;
    let mut c = cfg(dir.path(), &server.uri(), 64);
    c.alerts.rules = vec![];
    c.slos = vec![config::SloConfig {
        days: "all".into(),
        ..nightly_slo()
    }];
    c.add_service_rules();
    let c = Arc::new(c);
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    // Three failed runs in the last three days: 3 bad days > 1 allowed.
    let now = chrono::Utc::now().timestamp();
    for d in 1..=3 {
        db.insert_service_event("mi", "run", now - d * 86_400, "failed", "ingest")
            .unwrap();
    }
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let cache = Arc::new(cache::Cache::new());
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let p = poller::Poller::new(c, Arc::clone(&db), disc, Arc::clone(&cache), pover);
    p.pass().await.unwrap(); // pending
    p.pass().await.unwrap(); // firing
    let st = db.load_alert_states().unwrap();
    let slo = st
        .iter()
        .find(|s| s.rule_id == "curlew.slo.mi.nightly")
        .expect("slo rule state");
    assert_eq!(slo.state, "firing");
    assert_eq!(
        slo.summary,
        "mi is out of its error budget: nightly run ok before 07:00"
    );
    let snap = cache.get();
    let mi = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "mi")
        .unwrap();
    assert!(mi.slos[0].bad >= 3, "{:?}", mi.slos);
}

// built-in host change events — reboot, kernel
// change, reboot required — from three fleet-wide instant queries.

/// The queries every pass in these tests makes anyway: the freshness
/// probe, the (false) temp rule, and panel series.
async fn mount_host_base(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }
            }))
        )
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "max by (instance) (node_cpu_temp_celsius{instance=~\"web1:[0-9]+\"}) - 68"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": { "instance": "web1:9100" }, "value": [1700000000, "-13"] }] }
            }))
        )
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
        .mount(server)
        .await;
}

/// The three fleet-wide host metrics on the web1 instance. `None` = the
/// backend does not export the metric (no mock mounted for it).
async fn mount_host_metrics(
    server: &MockServer,
    boot: Option<i64>,
    release: Option<&str>,
    reboot_required: Option<i64>,
) {
    let now = chrono::Utc::now().timestamp() as f64;
    if let Some(b) = boot {
        Mock::given(method("GET"))
            .and(path("/api/v1/query"))
            .and(query_param("query", "node_boot_time_seconds"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "status": "success",
                    "data": { "resultType": "vector", "result": [{ "metric": { "instance": "web1:9100" }, "value": [now, b.to_string()] }] }
                }))
            )
            .mount(server)
            .await;
    }
    if let Some(rel) = release {
        Mock::given(method("GET"))
            .and(path("/api/v1/query"))
            .and(query_param("query", "node_uname_info"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "status": "success",
                    "data": { "resultType": "vector", "result": [{ "metric": { "instance": "web1:9100", "nodename": "web1", "release": rel }, "value": [now, "1"] }] }
                }))
            )
            .mount(server)
            .await;
    }
    if let Some(rr) = reboot_required {
        Mock::given(method("GET"))
            .and(path("/api/v1/query"))
            .and(query_param("query", "node_reboot_required"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "status": "success",
                    "data": { "resultType": "vector", "result": [{ "metric": { "instance": "web1:9100" }, "value": [now, rr.to_string()] }] }
                }))
            )
            .mount(server)
            .await;
    }
}

/// A fresh world for one pass: discovery, the base queries and the host
/// metrics at the given values. (wiremock serves the first matching mock,
/// so a changed value needs a reset, as the relay tests do.)
async fn mount_phase(
    server: &MockServer,
    boot: Option<i64>,
    release: Option<&str>,
    reboot_required: Option<i64>,
) {
    server.reset().await;
    mount_discovery_async(server, &["web"], &["web1:9100"]).await;
    mount_host_base(server).await;
    mount_host_metrics(server, boot, release, reboot_required).await;
}

#[tokio::test]
async fn host_change_first_pass_records_state_without_events() {
    let dir = tmp_dir("host-first");
    let server = MockServer::start().await;
    mount_host_base(&server).await;
    let boot = chrono::Utc::now().timestamp() - 86_400;
    mount_host_metrics(&server, Some(boot), Some("6.8.0-31"), Some(0)).await;
    let (poller, db, _cache) = build_poller(dir.path(), &server, 64).await;

    poller.pass().await.unwrap();
    assert!(
        db.service_events_since(0).unwrap().is_empty(),
        "first sighting records state only, no events"
    );
    let (b, k, r, _) = db
        .get_host_state("web1")
        .unwrap()
        .expect("host state recorded");
    assert_eq!((b, k, r), (Some(boot), Some("6.8.0-31".into()), false));

    // A second identical pass changes nothing.
    poller.pass().await.unwrap();
    assert!(
        db.service_events_since(0).unwrap().is_empty(),
        "steady state emits no events"
    );
}

#[tokio::test]
async fn host_boot_time_change_emits_one_reboot_event() {
    let dir = tmp_dir("host-reboot");
    let server = MockServer::start().await;
    let b0 = chrono::Utc::now().timestamp() - 200_000;
    let (poller, db, _cache) = build_poller(dir.path(), &server, 64).await;
    mount_phase(&server, Some(b0), Some("6.8.0-31"), Some(0)).await;
    poller.pass().await.unwrap();
    assert!(
        db.service_events_since(0).unwrap().is_empty(),
        "first pass records only"
    );

    // The host comes back with a newer boot time.
    let b1 = chrono::Utc::now().timestamp() - 720;
    mount_phase(&server, Some(b1), Some("6.8.0-31"), Some(0)).await;
    poller.pass().await.unwrap();
    let evs = db.service_events_since(0).unwrap();
    assert_eq!(evs.len(), 1, "exactly one reboot event: {evs:?}");
    assert_eq!(
        (
            evs[0].0.as_str(),
            evs[0].1.as_str(),
            evs[0].2,
            evs[0].4.as_str()
        ),
        ("web1", "reboot", b1, "")
    );

    // Same boot time again: no second event.
    poller.pass().await.unwrap();
    assert_eq!(
        db.service_events_since(0).unwrap().len(),
        1,
        "no repeat while the boot time stands"
    );
}

#[tokio::test]
async fn host_kernel_change_emits_one_event_with_note() {
    let dir = tmp_dir("host-kernel");
    let server = MockServer::start().await;
    let boot = chrono::Utc::now().timestamp() - 200_000;
    let (poller, db, _cache) = build_poller(dir.path(), &server, 64).await;
    mount_phase(&server, Some(boot), Some("7.0.0-33"), None).await;
    poller.pass().await.unwrap();
    assert!(
        db.service_events_since(0).unwrap().is_empty(),
        "first pass records only"
    );

    mount_phase(&server, Some(boot), Some("7.0.0-34"), None).await;
    poller.pass().await.unwrap();
    let evs = db.service_events_since(0).unwrap();
    assert_eq!(evs.len(), 1, "exactly one kernel event: {evs:?}");
    assert_eq!(evs[0].0, "web1");
    assert_eq!(evs[0].1, "kernel");
    assert_eq!(evs[0].4, "7.0.0-34 (was 7.0.0-33)");

    poller.pass().await.unwrap();
    assert_eq!(
        db.service_events_since(0).unwrap().len(),
        1,
        "no repeat while the release stands"
    );
}

#[tokio::test]
async fn host_reboot_required_flips_once() {
    let dir = tmp_dir("host-rr");
    let server = MockServer::start().await;
    let boot = chrono::Utc::now().timestamp() - 200_000;
    let (poller, db, _cache) = build_poller(dir.path(), &server, 64).await;
    mount_phase(&server, Some(boot), Some("6.8.0-31"), Some(0)).await;
    poller.pass().await.unwrap();
    assert!(
        db.service_events_since(0).unwrap().is_empty(),
        "0 records state only"
    );

    mount_phase(&server, Some(boot), Some("6.8.0-31"), Some(1)).await;
    poller.pass().await.unwrap();
    let evs = db.service_events_since(0).unwrap();
    assert_eq!(evs.len(), 1, "exactly one reboot_required event: {evs:?}");
    assert_eq!(evs[0].1, "reboot_required");

    // Still 1 on the next pass: no new event.
    poller.pass().await.unwrap();
    assert_eq!(
        db.service_events_since(0).unwrap().len(),
        1,
        "1 -> 1 is not an event"
    );
}

/// a host missing from the answer while it reboots
/// keeps its flag, so the stale "1" its textfile serves just after boot is
/// not a new event; the reboot closes the row.
#[tokio::test]
async fn host_reboot_required_holds_through_the_reboot_gap() {
    let dir = tmp_dir("host-rr-gap");
    let server = MockServer::start().await;
    let boot = chrono::Utc::now().timestamp() - 200_000;
    let (poller, db, _cache) = build_poller(dir.path(), &server, 64).await;
    mount_phase(&server, Some(boot), Some("6.8.0-31"), Some(0)).await;
    poller.pass().await.unwrap();
    mount_phase(&server, Some(boot), Some("6.8.0-31"), Some(1)).await;
    poller.pass().await.unwrap();

    // Rebooting: the host is missing from the answer.
    mount_phase(&server, Some(boot), Some("6.8.0-31"), None).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "node_reboot_required"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success", "data": { "resultType": "vector", "result": [] }
        })))
        .mount(&server)
        .await;
    poller.pass().await.unwrap();

    // Up again, the textfile still says 1, then 0.
    let new_boot = chrono::Utc::now().timestamp() + 5;
    mount_phase(&server, Some(new_boot), Some("6.8.0-31"), Some(1)).await;
    poller.pass().await.unwrap();
    mount_phase(&server, Some(new_boot), Some("6.8.0-31"), Some(0)).await;
    poller.pass().await.unwrap();

    let evs: Vec<(String, String)> = db
        .service_events_since(0)
        .unwrap()
        .into_iter()
        .map(|e| (e.1, e.3))
        .collect();
    assert_eq!(
        evs,
        vec![
            ("reboot_required".into(), "ok".into()),
            ("reboot".into(), "ok".into())
        ],
        "one flag, then the reboot; no second flag, nothing to clear"
    );
}

/// a flag that goes back to 0 without a reboot is cleared once.
#[tokio::test]
async fn host_reboot_required_clears_when_the_flag_drops() {
    let dir = tmp_dir("host-rr-clear");
    let server = MockServer::start().await;
    let boot = chrono::Utc::now().timestamp() - 200_000;
    let (poller, db, _cache) = build_poller(dir.path(), &server, 64).await;
    mount_phase(&server, Some(boot), Some("6.8.0-31"), Some(0)).await;
    poller.pass().await.unwrap();
    mount_phase(&server, Some(boot), Some("6.8.0-31"), Some(1)).await;
    poller.pass().await.unwrap();
    // Events are keyed by the second.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    mount_phase(&server, Some(boot), Some("6.8.0-31"), Some(0)).await;
    poller.pass().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    poller.pass().await.unwrap();

    let evs: Vec<String> = db
        .service_events_since(0)
        .unwrap()
        .into_iter()
        .map(|e| e.3)
        .collect();
    assert_eq!(evs, vec!["ok", "cleared"], "raised, then cleared once");
}

#[tokio::test]
async fn host_change_query_failure_changes_nothing() {
    let dir = tmp_dir("host-fail");
    let server = MockServer::start().await;
    let boot = chrono::Utc::now().timestamp() - 200_000;
    let (poller, db, _cache) = build_poller(dir.path(), &server, 64).await;
    mount_phase(&server, Some(boot), Some("6.8.0-31"), Some(0)).await;
    poller.pass().await.unwrap();
    assert!(db.service_events_since(0).unwrap().is_empty());

    // The boot-time query now fails; the others answer unchanged.
    mount_phase(&server, None, Some("6.8.0-31"), Some(0)).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "node_boot_time_seconds"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    poller.pass().await.unwrap();
    assert!(
        db.service_events_since(0).unwrap().is_empty(),
        "a failed query emits no events"
    );
    let (b, k, r, _) = db
        .get_host_state("web1")
        .unwrap()
        .expect("state survives the failure");
    assert_eq!(
        (b, k, r),
        (Some(boot), Some("6.8.0-31".into()), false),
        "a failure never clears state"
    );
}

#[tokio::test]
async fn host_change_events_narrate_in_the_feed() {
    let dir = tmp_dir("host-feed");
    let server = MockServer::start().await;
    let b0 = chrono::Utc::now().timestamp() - 200_000;
    let (poller, _db, cache) = build_poller(dir.path(), &server, 64).await;
    mount_phase(&server, Some(b0), Some("7.0.0-33"), Some(0)).await;
    poller.pass().await.unwrap();
    assert!(cache.get().feed.is_empty(), "first pass narrates nothing");

    // Reboot 12 min ago, kernel update, reboot required — all at once.
    let b1 = chrono::Utc::now().timestamp() - 720;
    mount_phase(&server, Some(b1), Some("7.0.0-34"), Some(1)).await;
    poller.pass().await.unwrap();

    let titles: Vec<String> = cache.get().feed.iter().map(|f| f.title.clone()).collect();
    assert!(
        titles
            .iter()
            .any(|t| t.starts_with("web1 rebooted at ") && t.contains("(up 12 min)")),
        "reboot sentence missing: {titles:?}"
    );
    assert!(
        titles
            .iter()
            .any(|t| t == "web1 is now on kernel 7.0.0-34 (was 7.0.0-33)"),
        "kernel sentence missing: {titles:?}"
    );
    assert!(
        titles.iter().any(|t| t == "web1 needs a reboot"),
        "reboot_required sentence missing: {titles:?}"
    );

    let feed = cache.get().feed.clone();
    assert_eq!(
        feed.iter()
            .find(|f| f.title.starts_with("web1 rebooted at "))
            .unwrap()
            .sev,
        "info"
    );
    assert_eq!(
        feed.iter()
            .find(|f| f.title.starts_with("web1 is now on kernel"))
            .unwrap()
            .sev,
        "info"
    );
    assert_eq!(
        feed.iter()
            .find(|f| f.title.starts_with("web1 needs a reboot"))
            .unwrap()
            .sev,
        "warn"
    );
}

// --- the curlew.host.unit_failed host rule --------

/// The world for the unit-failed rule: one discovered host, a fresh
/// backend, no user rules, and the opt-in flag set by the caller.
async fn unit_failed_world(
    dir: &std::path::Path,
    server: &MockServer,
    on: bool,
) -> (poller::Poller, Arc<Db>) {
    mount_discovery_async(server, &[], &["web1:9100"]).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }
            }))
        )
        .mount(server)
        .await;
    let c = Arc::new({
        let mut c = cfg(dir, &server.uri(), 64);
        c.alerts.rules = vec![];
        c.alerts.default_for = Dur::from_secs(0);
        c.hosts.unit_failed_rule = on;
        c.add_service_rules();
        c
    });
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    (
        poller::Poller::new(
            c,
            Arc::clone(&db),
            disc,
            Arc::new(cache::Cache::new()),
            pover,
        ),
        db,
    )
}

/// The rows the poller's one fleet-wide failed-unit query gets for web1.
async fn mount_failed_units(server: &MockServer, names: &[&str]) {
    let now = chrono::Utc::now().timestamp();
    let rows: Vec<serde_json::Value> = names
        .iter()
        .map(|n| {
            serde_json::json!({
                "metric": { "job": "node", "instance": "web1:9100", "name": n, "state": "failed" },
                "value": [now, "1"]
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "node_systemd_unit_state{state=\"failed\"} == 1",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": rows }
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn unit_failed_rule_fires_with_a_sentence_when_on() {
    let dir = tmp_dir("r115-fail-on");
    let server = MockServer::start().await;
    mount_failed_units(&server, &["mi-backup.service"]).await;
    let (poller, db) = unit_failed_world(dir.path(), &server, true).await;

    poller.pass().await.unwrap();
    let st = db
        .load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == "curlew.host.unit_failed")
        .expect("the rule is evaluated");
    assert_eq!(st.state, "pending", "first pass opens pending");

    // for=0: the second pass fires, with the sentence naming the unit.
    poller.pass().await.unwrap();
    let st = db
        .load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == "curlew.host.unit_failed")
        .expect("the rule is still evaluated");
    assert_eq!(st.state, "firing");
    assert!(
        st.summary
            .contains("web1 has 1 failed unit (mi-backup.service)"),
        "the sentence names the unit: {}",
        st.summary
    );
}

#[tokio::test]
async fn unit_failed_rule_never_fires_without_failed_units() {
    let dir = tmp_dir("r115-fail-none");
    let server = MockServer::start().await;
    mount_failed_units(&server, &[]).await;
    let (poller, db) = unit_failed_world(dir.path(), &server, true).await;

    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    let states = db.load_alert_states().unwrap();
    assert!(
        states
            .iter()
            .all(|s| s.rule_id != "curlew.host.unit_failed"),
        "nothing failed: no alert state at all: {states:?}"
    );
}

#[tokio::test]
async fn unit_failed_rule_absent_when_off() {
    // The unit still fails on the host, but the rule is off: no query,
    // no state, no reinterpretation of the data.
    let dir = tmp_dir("r115-fail-off");
    let server = MockServer::start().await;
    mount_failed_units(&server, &["mi-backup.service"]).await;
    let (poller, db) = unit_failed_world(dir.path(), &server, false).await;

    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    let states = db.load_alert_states().unwrap();
    assert!(
        states
            .iter()
            .all(|s| s.rule_id != "curlew.host.unit_failed"),
        "the flag is off: no unit-failed state: {states:?}"
    );
}

// --- the per-service curlew.units.<service> rule -------------------

/// One service (shop) on one host (web1) that declares its units;
/// freshness answered, no user rules.
async fn units_world(
    dir: &std::path::Path,
    server: &MockServer,
    units: config::UnitsConfig,
) -> (poller::Poller, Arc<Db>, Arc<cache::Cache>) {
    units_world_on(dir, server, units, &["web1:9100"]).await
}

/// the same world with several hosts; shop's series are on
/// the first.
async fn units_world_on(
    dir: &std::path::Path,
    server: &MockServer,
    units: config::UnitsConfig,
    instances: &[&str],
) -> (poller::Poller, Arc<Db>, Arc<cache::Cache>) {
    mount_discovery_async(server, &["shop"], instances).await;
    mount_host_up(server, Some(1.0), 10).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }
        })))
        .mount(server)
        .await;
    let c = Arc::new({
        let mut c = cfg(dir, &server.uri(), 64);
        c.alerts.rules = vec![];
        c.alerts.default_for = Dur::from_secs(0);
        c.services = vec![config::ServiceConfig {
            host: None,
            name: "shop".into(),
            ingress: config::Ingress::Scrape,
            produced_at: None,
            alive: None,
            alive_for: None,
            stale_severity: None,
            events: vec![],
            profile: config::Profile::Requests,
            schedule: None,
            units: Some(units),
            report: None,
            known_logs: vec![],
            jobs: vec![],
        }];
        c.add_service_rules();
        c
    });
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let cache = Arc::new(cache::Cache::new());
    (
        poller::Poller::new(
            Arc::clone(&c),
            Arc::clone(&db),
            disc,
            Arc::clone(&cache),
            pover,
        ),
        db,
        cache,
    )
}

/// The expected timers' last triggers on web1, as node_exporter exports them.
async fn mount_timer_triggers(server: &MockServer, query: &str, rows: &[(&str, i64)]) {
    let now = chrono::Utc::now().timestamp();
    let rows: Vec<serde_json::Value> = rows
        .iter()
        .map(|(n, ts)| {
            serde_json::json!({
                "metric": { "job": "node", "instance": "web1:9100", "name": n },
                "value": [now, ts.to_string()]
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", query))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": rows }
        })))
        .mount(server)
        .await;
}

/// the pass's one `up` query over the host jobs, for web1: `Some(v)`
/// answers one row, `None` answers no row (web1 is not scraped at all).
/// The worlds mount `up` = 1 at priority 10; a test overrides it with a
/// lower number.
async fn mount_host_up(server: &MockServer, v: Option<f64>, priority: u8) {
    let now = chrono::Utc::now().timestamp();
    let rows: Vec<serde_json::Value> = v
        .into_iter()
        .map(|v| serde_json::json!({ "metric": { "job": "node", "instance": "web1:9100" }, "value": [now, v.to_string()] }))
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "up{job=~`node`}"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": rows }
        })))
        .with_priority(priority)
        .mount(server)
        .await;
}

fn units_state(db: &Db, service: &str) -> Option<(String, String)> {
    db.load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == format!("curlew.units.{service}"))
        .map(|s| (s.state, s.summary))
}

#[tokio::test]
async fn units_rule_names_the_failed_unit_of_the_service_only() {
    let dir = tmp_dir("r121-failed");
    let server = MockServer::start().await;
    // Two failed units on web1; only one is shop's.
    mount_failed_units(&server, &["mi-publish-site.service", "swap.img.swap"]).await;
    let units = config::UnitsConfig {
        r#match: vec!["mi-*.service".into()],
        expect: Default::default(),
        alert: true,
    };
    let (poller, db, _cache) = units_world(dir.path(), &server, units).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    let (state, summary) = units_state(&db, "shop").expect("the rule is evaluated");
    assert_eq!(state, "firing");
    assert_eq!(summary, "shop: mi-publish-site.service failed");
}

#[tokio::test]
async fn units_rule_fires_on_an_overdue_timer_not_a_late_one() {
    let dir = tmp_dir("r121-timer");
    let server = MockServer::start().await;
    mount_failed_units(&server, &[]).await;
    let now = chrono::Utc::now().timestamp();
    // Expected every 24 h (grace 1 h): 26 h ago is overdue, 24.5 h is not.
    mount_timer_triggers(
        &server,
        "node_systemd_timer_last_trigger_seconds{name=~`mi-backup\\.timer|mi-sync\\.timer`} or node_boot_time_seconds",
        &[
            ("mi-backup.timer", now - 26 * 3600),
            ("mi-sync.timer", now - 24 * 3600 - 1800),
        ],
    )
    .await;
    let units = config::UnitsConfig {
        r#match: vec!["mi-*".into()],
        expect: [
            ("mi-backup.timer".to_string(), Dur::from_secs(86_400)),
            ("mi-sync.timer".to_string(), Dur::from_secs(86_400)),
        ]
        .into_iter()
        .collect(),
        alert: true,
    };
    let (poller, db, _cache) = units_world(dir.path(), &server, units).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    let (state, summary) = units_state(&db, "shop").expect("the rule is evaluated");
    assert_eq!(state, "firing");
    assert_eq!(
        summary,
        "shop: mi-backup.timer last fired 26 h ago (expected every 24 h)"
    );
}

#[tokio::test]
async fn units_rule_holds_when_the_timer_query_fails() {
    // A failed unit is there, but the trigger query errors: the rule's data
    // is incomplete, so it is a gap — no state is opened (nor cleared).
    let dir = tmp_dir("r121-gap");
    let server = MockServer::start().await;
    mount_failed_units(&server, &["mi-publish-site.service"]).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "node_systemd_timer_last_trigger_seconds{name=~`mi-backup\\.timer`} or node_boot_time_seconds",
        ))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let units = config::UnitsConfig {
        r#match: vec!["mi-*.service".into()],
        expect: std::iter::once(("mi-backup.timer".to_string(), Dur::from_secs(86_400))).collect(),
        alert: true,
    };
    let (poller, db, _cache) = units_world(dir.path(), &server, units).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(
        units_state(&db, "shop"),
        None,
        "a gap never opens or clears the rule"
    );
}

#[tokio::test]
async fn units_rule_absent_when_alert_is_false() {
    let dir = tmp_dir("r121-off");
    let server = MockServer::start().await;
    mount_failed_units(&server, &["mi-publish-site.service"]).await;
    let units = config::UnitsConfig {
        r#match: vec!["mi-*.service".into()],
        expect: Default::default(),
        alert: false,
    };
    let (poller, db, _cache) = units_world(dir.path(), &server, units).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(units_state(&db, "shop"), None);
}

// --- the entity page's Units card (DESIGN §5 "Operational cards") --

#[tokio::test]
async fn units_view_shows_the_failed_unit_of_the_service() {
    // Two failed units on web1; only one is shop's. The service's
    // card rows match the rule's data (its own problem only); the host's
    // card shows every failed unit on it.
    let dir = tmp_dir("r130-svc-failed");
    let server = MockServer::start().await;
    mount_failed_units(&server, &["mi-publish-site.service", "swap.img.swap"]).await;
    let units = config::UnitsConfig {
        r#match: vec!["mi-*.service".into()],
        expect: Default::default(),
        alert: true,
    };
    let (poller, _db, cache) = units_world(dir.path(), &server, units).await;
    poller.pass().await.unwrap();
    let snap = cache.get();
    let es = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "shop")
        .expect("the service is in the snapshot");
    let u = es
        .units
        .as_ref()
        .expect("the Units card is on the snapshot");
    assert_eq!(u.status, "1 failed");
    assert_eq!(u.tone, "bad");
    assert_eq!(u.rows, vec!["mi-publish-site.service failed".to_string()]);
    let host = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "web1")
        .expect("the host is in the snapshot");
    let hu = host
        .units
        .as_ref()
        .expect("the host's Units card is on the snapshot");
    assert_eq!(hu.status, "2 failed");
    assert_eq!(hu.tone, "bad");
    assert_eq!(
        hu.rows,
        vec![
            "mi-publish-site.service failed".to_string(),
            "swap.img.swap failed".to_string()
        ]
    );
}

#[tokio::test]
async fn units_view_all_well_reads_as_a_sentence() {
    // Nothing failed, the expected timer fresh: the card is the all-well
    // sentence, and a host with nothing failed says so too.
    let dir = tmp_dir("r130-allwell");
    let server = MockServer::start().await;
    mount_failed_units(&server, &[]).await;
    let now = chrono::Utc::now().timestamp();
    mount_timer_triggers(
        &server,
        "node_systemd_timer_last_trigger_seconds{name=~`mi-backup\\.timer`} or node_boot_time_seconds",
        &[("mi-backup.timer", now - 3600)],
    )
    .await;
    let units = config::UnitsConfig {
        r#match: vec!["mi-*".into()],
        expect: std::iter::once(("mi-backup.timer".to_string(), Dur::from_secs(86_400))).collect(),
        alert: true,
    };
    let (poller, _db, cache) = units_world(dir.path(), &server, units).await;
    poller.pass().await.unwrap();
    let snap = cache.get();
    let es = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "shop")
        .expect("the service is in the snapshot");
    let u = es
        .units
        .as_ref()
        .expect("the Units card is on the snapshot");
    assert_eq!(u.status, "all running");
    assert_eq!(u.tone, "good");
    assert!(u.rows.is_empty());
    assert_eq!(
        u.summary,
        "shop's units are running and its timers are on time"
    );
    let host = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "web1")
        .expect("the host is in the snapshot");
    let hu = host
        .units
        .as_ref()
        .expect("the host's Units card is on the snapshot");
    assert_eq!(hu.status, "all running");
    assert_eq!(hu.tone, "good");
    assert_eq!(hu.summary, "No failed units");
}

#[tokio::test]
async fn units_view_is_absent_when_the_trigger_query_fails() {
    // A failed unit is there, but the timer query errors: the service's
    // unit data is incomplete, so its card is absent — never "all running"
    // on missing data. The host's data is complete, so its card stays.
    let dir = tmp_dir("r130-gap");
    let server = MockServer::start().await;
    mount_failed_units(&server, &["mi-publish-site.service"]).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "node_systemd_timer_last_trigger_seconds{name=~`mi-backup\\.timer`} or node_boot_time_seconds",
        ))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let units = config::UnitsConfig {
        r#match: vec!["mi-*.service".into()],
        expect: std::iter::once(("mi-backup.timer".to_string(), Dur::from_secs(86_400))).collect(),
        alert: true,
    };
    let (poller, _db, cache) = units_world(dir.path(), &server, units).await;
    poller.pass().await.unwrap();
    let snap = cache.get();
    let es = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "shop")
        .expect("the service is in the snapshot");
    assert!(es.units.is_none(), "a gap in the timer data hides the card");
    let host = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "web1")
        .expect("the host is in the snapshot");
    let hu = host
        .units
        .as_ref()
        .expect("the host's Units card is on the snapshot");
    assert_eq!(hu.rows, vec!["mi-publish-site.service failed".to_string()]);
}

// --- the per-job curlew.job.<service>.<name> rule -------

/// One service (shop) on one host (web1) that declares jobs;
/// freshness answered, no user rules.
async fn jobs_world(
    dir: &std::path::Path,
    server: &MockServer,
    jobs: Vec<config::JobConfig>,
) -> (poller::Poller, Arc<Db>, Arc<cache::Cache>) {
    mount_discovery_async(server, &["shop"], &["web1:9100"]).await;
    mount_host_up(server, Some(1.0), 10).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }
        })))
        .mount(server)
        .await;
    let c = Arc::new({
        let mut c = cfg(dir, &server.uri(), 64);
        c.alerts.rules = vec![];
        c.alerts.default_for = Dur::from_secs(0);
        c.services = vec![config::ServiceConfig {
            host: None,
            name: "shop".into(),
            ingress: config::Ingress::Scrape,
            produced_at: None,
            alive: None,
            alive_for: None,
            stale_severity: None,
            events: vec![],
            profile: config::Profile::Requests,
            schedule: None,
            units: None,
            report: None,
            known_logs: vec![],
            jobs,
        }];
        c.add_service_rules();
        c
    });
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let cache = Arc::new(cache::Cache::new());
    (
        poller::Poller::new(
            Arc::clone(&c),
            Arc::clone(&db),
            disc,
            Arc::clone(&cache),
            pover,
        ),
        db,
        cache,
    )
}

/// The rendered last_success query (the entity is shop) returning
/// one sample at `ts` — the unix time of the job's last success.
async fn mount_job_success(server: &MockServer, ts: i64) {
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "mi_mirror_last_success_timestamp_seconds{service=\"shop\"}"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [{ "metric": { "service": "shop" }, "value": [chrono::Utc::now().timestamp() as f64, ts.to_string()] }] }
        })))
        .mount(server)
        .await;
}

/// One optional job expression, rendered for shop.
async fn mount_job_expr(server: &MockServer, expr: &str, v: f64) {
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", expr))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [{ "metric": { "service": "shop" }, "value": [chrono::Utc::now().timestamp() as f64, v.to_string()] }] }
        })))
        .mount(server)
        .await;
}

fn backup_job(overrides: &str) -> config::JobConfig {
    // The fixture's job plus optional fields named by `overrides`.
    let mut j = config::JobConfig {
        name: "nightly backup to web1".into(),
        every: Dur::from_secs(86_400),
        last_success: "mi_mirror_last_success_timestamp_seconds{service=\"{entity}\"}".into(),
        bytes: None,
        items: None,
        verified: None,
        alert: true,
    };
    if overrides.contains("bytes") {
        j.bytes = Some("mi_mirror_bytes{service=\"{entity}\"}".into());
    }
    if overrides.contains("items") {
        j.items = Some("mi_mirror_items{service=\"{entity}\"}".into());
    }
    if overrides.contains("verified") {
        j.verified = Some("mi_mirror_verified{service=\"{entity}\"}".into());
    }
    j
}

fn job_state(db: &Db, service: &str) -> Option<(String, String)> {
    db.load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == format!("curlew.job.{service}.nightly-backup-to-web1"))
        .map(|s| (s.state, s.summary))
}

#[tokio::test]
async fn job_rule_fires_when_overdue_with_a_sentence() {
    let dir = tmp_dir("r132-overdue");
    let server = MockServer::start().await;
    // Last success 31 h ago; expected every 24 h (grace 1 h): overdue.
    let now = chrono::Utc::now().timestamp();
    mount_job_success(&server, now - 31 * 3600).await;
    let (poller, db, cache) = jobs_world(dir.path(), &server, vec![backup_job("")]).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    let (state, summary) = job_state(&db, "shop").expect("the rule is evaluated");
    assert_eq!(state, "firing");
    assert_eq!(
        summary,
        "shop's nightly backup to web1 last succeeded 31 h ago (expected every 24 h)"
    );
    // The card row says how far past `every` the job is, not the whole age.
    let snap = cache.get();
    let es = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "shop")
        .expect("the service is in the snapshot");
    assert_eq!(
        es.jobs,
        vec![cache::JobRow {
            sentence: "nightly backup to web1: overdue by 7 h (expected every 24 h)".into(),
            warn: true,
        }]
    );
}

#[tokio::test]
async fn job_rule_never_fires_when_fresh_and_the_row_says_so() {
    let dir = tmp_dir("r132-fresh");
    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp();
    mount_job_success(&server, now - 6 * 3600).await;
    // 2.1 GB and 3 items, last success verified: the row says all of it.
    mount_job_expr(
        &server,
        "mi_mirror_bytes{service=\"shop\"}",
        2_100_000_000.0,
    )
    .await;
    mount_job_expr(&server, "mi_mirror_items{service=\"shop\"}", 3.0).await;
    mount_job_expr(&server, "mi_mirror_verified{service=\"shop\"}", 1.0).await;
    let (poller, db, cache) = jobs_world(
        dir.path(),
        &server,
        vec![backup_job("bytes items verified")],
    )
    .await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(job_state(&db, "shop"), None, "fresh and verified: no state");
    let snap = cache.get();
    let es = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "shop")
        .expect("the service is in the snapshot");
    assert_eq!(
        es.jobs,
        vec![cache::JobRow {
            sentence: "nightly backup to web1: last good 6 h ago, 2.1 GB, 3 items, verified".into(),
            warn: false,
        }]
    );
}

#[tokio::test]
async fn job_rule_fires_when_the_last_run_was_not_verified() {
    let dir = tmp_dir("r132-unverified");
    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp();
    mount_job_success(&server, now - 3600).await;
    mount_job_expr(&server, "mi_mirror_verified{service=\"shop\"}", 0.0).await;
    let (poller, db, _cache) = jobs_world(dir.path(), &server, vec![backup_job("verified")]).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    let (state, summary) = job_state(&db, "shop").expect("the rule is evaluated");
    assert_eq!(state, "firing");
    assert_eq!(
        summary,
        "shop's nightly backup to web1: last run not verified"
    );
}

#[tokio::test]
async fn job_rule_holds_when_the_last_success_query_fails() {
    // The query errors: the job's data is a gap, so no state is opened
    // (nor cleared) and the card carries no row for it.
    let dir = tmp_dir("r132-gap");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "mi_mirror_last_success_timestamp_seconds{service=\"shop\"}",
        ))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let (poller, db, cache) = jobs_world(dir.path(), &server, vec![backup_job("")]).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(
        job_state(&db, "shop"),
        None,
        "a gap never opens or clears the rule"
    );
    let snap = cache.get();
    let es = snap
        .entities
        .iter()
        .find(|e| e.entity.name == "shop")
        .expect("the service is in the snapshot");
    assert!(
        es.jobs.is_empty(),
        "the gap leaves no row, so no \"on time\": {:?}",
        es.jobs
    );
}

// --- status reports (docs/contracts/status-report-1.md) -----------

/// A logs backend holding `lines` (newest first) as VictoriaLogs NDJSON,
/// answering any LogsQL query on the stream the way the fake does: it
/// returns what it stores, it does not parse Curlew's query.
async fn mount_report_lines(server: &MockServer, lines: &[String]) {
    let body: String = lines
        .iter()
        .map(|m| {
            serde_json::json!({ "_time": chrono::Utc::now().to_rfc3339(), "_msg": m }).to_string()
                + "\n"
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(server)
        .await;
}

async fn report_world(dir: &std::path::Path, server: &MockServer) -> (poller::Poller, Arc<Db>) {
    report_world_with(dir, server, vec![], 20 * 60).await
}

/// the report world with fact alerts and a chosen `max_age`.
async fn report_world_with(
    dir: &std::path::Path,
    server: &MockServer,
    alerts: Vec<config::FactAlert>,
    max_age: i64,
) -> (poller::Poller, Arc<Db>) {
    mount_report_basics(server).await;
    report_poller(dir, server, alerts, max_age)
}

async fn mount_report_basics(server: &MockServer) {
    mount_discovery_async(server, &["shop"], &["web1:9100"]).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }
        })))
        .mount(server)
        .await;
}

fn report_poller(
    dir: &std::path::Path,
    server: &MockServer,
    alerts: Vec<config::FactAlert>,
    max_age: i64,
) -> (poller::Poller, Arc<Db>) {
    let c = Arc::new({
        let mut c = cfg(dir, &server.uri(), 64);
        c.backends.logs = Some(server.uri());
        c.alerts.rules = vec![];
        c.alerts.default_for = Dur::from_secs(0);
        c.services = vec![config::ServiceConfig {
            host: None,
            name: "shop".into(),
            ingress: config::Ingress::Scrape,
            produced_at: None,
            alive: None,
            alive_for: None,
            stale_severity: None,
            events: vec![],
            profile: config::Profile::Requests,
            schedule: None,
            units: None,
            report: Some(config::ReportConfig {
                r#match: r#"_stream:{host.name="db1"} _SYSTEMD_UNIT:="mi-metrics.service""#.into(),
                max_age: Dur::from_secs(max_age),
                contract: vec!["status/1".into()],
                facts: vec!["mi/1".into()],
                alerts,
            }),
            known_logs: vec![],
            jobs: vec![],
        }];
        c.add_service_rules();
        c
    });
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    (
        poller::Poller::new(
            c,
            Arc::clone(&db),
            disc,
            Arc::new(cache::Cache::new()),
            pover,
        ),
        db,
    )
}

fn status_line(
    generated_at: i64,
    run_id: &str,
    version: &str,
    service: &str,
    release: &str,
) -> String {
    let mut build = serde_json::json!({ "version": version, "sha": "abc123" });
    if !release.is_empty() {
        build["release"] = release.into();
    }
    serde_json::json!({
        "curlew": "status/1", "service": service, "generated_at": generated_at,
        "build": build,
        "reporter": { "reachable": true },
        "run": { "id": run_id, "label": "2026-09-29", "scheduled": true,
                 "stages": [{ "name": "ingest", "status": "partial" }],
                 "sources": [{ "name": "edgar_text", "status": "partial", "failed_count": 1, "truncated": false,
                              "items": [{ "item": "P_old", "class": "config" }] }],
                 "verdict": { "status": "partial", "unknown_failures": 0, "known_version": "k1" } },
        "facts": { "v": "mi/1", "waiting_orders": 23 }
    })
    .to_string()
}

fn report_rule(db: &Db) -> Option<(String, String)> {
    db.load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == "curlew.report.shop")
        .map(|s| (s.state, s.summary))
}

#[tokio::test]
async fn report_records_the_run_once_and_a_build_change_is_a_deploy() {
    let dir = tmp_dir("r120-record");
    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp();
    // An ordinary line from the same unit is newer: it must not hide the report.
    mount_report_lines(
        &server,
        &[
            "metrics written".into(),
            status_line(now - 60, "a-1", "0.30.0", "shop", ""),
        ],
    )
    .await;
    let (poller, db) = report_world(dir.path(), &server).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    let runs = db.report_runs_since("shop", 0, 10).unwrap();
    assert_eq!(runs.len(), 1, "recorded once across passes: {runs:?}");
    assert_eq!(
        (runs[0].0.as_str(), runs[0].4.as_deref()),
        ("a-1", Some("partial"))
    );
    assert_eq!(report_rule(&db), None, "a current report opens nothing");
    let st = db.get_report_state("shop").unwrap().unwrap();
    assert_eq!(st.2.as_deref(), Some("0.30.0 abc123"));
    assert!(st.4.unwrap().contains("waiting_orders"));

    // The next night: a new run id and a new build.
    server.reset().await;
    let (poller2, _) = (poller, ());
    mount_report_lines(
        &server,
        &[status_line(now - 30, "a-2", "0.31.0", "shop", "")],
    )
    .await;
    mount_discovery_async(&server, &["shop"], &["web1:9100"]).await;
    poller2.pass().await.unwrap();
    assert_eq!(db.report_runs_since("shop", 0, 10).unwrap().len(), 2);
    let deploys: Vec<_> = db
        .service_events_since(0)
        .unwrap()
        .into_iter()
        .filter(|e| e.0 == "shop" && e.1 == "deploy")
        .collect();
    assert_eq!(
        deploys.len(),
        1,
        "one deploy for the build change, none for the first sighting"
    );
    assert_eq!(deploys[0].4, "0.31.0");
}

#[tokio::test]
async fn report_release_names_the_deploy_and_never_changes_the_build() {
    let dir = tmp_dir("r134-release");
    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp();
    // First sighting: no release field.
    mount_report_lines(
        &server,
        &[status_line(now - 60, "a-1", "32.29.0", "shop", "")],
    )
    .await;
    let (poller, db) = report_world(dir.path(), &server).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert!(
        db.service_events_since(0).unwrap().is_empty(),
        "the first sighting is not a deploy"
    );

    // The same build, with a release: the change-detection key excludes it, so no deploy.
    server.reset().await;
    mount_report_lines(
        &server,
        &[status_line(now - 30, "a-2", "32.29.0", "shop", "v32")],
    )
    .await;
    mount_discovery_async(&server, &["shop"], &["web1:9100"]).await;
    poller.pass().await.unwrap();
    assert!(
        db.service_events_since(0).unwrap().is_empty(),
        "adding release to an unchanged build fires no deploy"
    );
    let st = db.get_report_state("shop").unwrap().unwrap();
    assert_eq!(
        st.2.as_deref(),
        Some("32.29.0 abc123"),
        "the stored build key never includes release"
    );

    // A real build change: the deploy note carries the release name.
    server.reset().await;
    mount_report_lines(
        &server,
        &[status_line(now - 10, "a-3", "32.29.43", "shop", "v32")],
    )
    .await;
    mount_discovery_async(&server, &["shop"], &["web1:9100"]).await;
    poller.pass().await.unwrap();
    let deploys: Vec<_> = db
        .service_events_since(0)
        .unwrap()
        .into_iter()
        .filter(|e| e.0 == "shop" && e.1 == "deploy")
        .collect();
    assert_eq!(deploys.len(), 1, "one deploy for the build change");
    assert_eq!(deploys[0].4, "v32 (32.29.43)");
}

#[tokio::test]
async fn report_rule_names_a_stale_report() {
    let dir = tmp_dir("r120-stale");
    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp();
    mount_report_lines(
        &server,
        &[status_line(now - 35 * 60, "a-1", "0.30.0", "shop", "")],
    )
    .await;
    let (poller, db) = report_world(dir.path(), &server).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    let (state, summary) = report_rule(&db).expect("the rule is evaluated");
    assert_eq!(state, "firing");
    assert_eq!(
        summary,
        "shop: status report is 35 m old (expected within 20 m)"
    );
}

#[tokio::test]
async fn report_rule_says_when_there_is_no_report() {
    let dir = tmp_dir("r120-none");
    let server = MockServer::start().await;
    mount_report_lines(&server, &["metrics written".into()]).await;
    let (poller, db) = report_world(dir.path(), &server).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    let (state, summary) = report_rule(&db).expect("the rule is evaluated");
    assert_eq!(state, "firing");
    assert_eq!(summary, "shop has sent no status report in 24 h");
}

#[tokio::test]
async fn report_naming_another_service_is_not_recorded() {
    let dir = tmp_dir("r120-other");
    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp();
    mount_report_lines(
        &server,
        &[status_line(now - 60, "x-1", "1.0", "other-svc", "")],
    )
    .await;
    let (poller, db) = report_world(dir.path(), &server).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert!(db.report_runs_since("shop", 0, 10).unwrap().is_empty());
    assert_eq!(db.get_report_state("shop").unwrap(), None);
    let (_, summary) = report_rule(&db).expect("the rule is evaluated");
    assert_eq!(
        summary,
        "shop's status report names another service (other-svc)"
    );
}

#[tokio::test]
async fn report_rule_holds_when_the_logs_backend_fails() {
    let dir = tmp_dir("r120-gap");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let (poller, db) = report_world(dir.path(), &server).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(
        report_rule(&db),
        None,
        "a gap never opens or clears the rule"
    );
}

// --- SLO verdict from the status report ---------------------------

#[test]
fn slo_verdict_from_report_counts_only_scheduled_runs_by_their_verdict() {
    let dir = tmp_dir("r119-verdict");
    let db = Db::open(&dir.path().join("curlew.db")).unwrap();
    let now = 1_790_755_200; // Wed 30 Sep 09:00 London
                             // (seen_at, id, scheduled, verdict)
    let runs: [(i64, &str, bool, Option<&str>); 7] = [
        // recorded from the first report (it ran before Curlew was
        // watching): never counted, so history starts on Thu 24.
        (1_790_132_400, "a0", true, Some("partial")), // Wed 23 04:00 backfill
        (1_790_218_800, "a1", true, Some("ok")),      // Thu 24 04:00 good — history starts
        (1_790_305_200, "a2", true, Some("ok_known")), // Fri 25 04:00 good: only known failures
        (1_790_565_540, "a3", true, Some("partial")), // Mon 28 04:19 bad
        (1_790_590_000, "m1", false, Some("ok")),     // Mon 28 11:06 manual: never counts
        (1_790_651_940, "a4", true, None),            // Tue 29 04:19 no verdict: bad
        (1_790_746_200, "a5", true, Some("partial")), // Wed 30 06:30 bad
    ];
    for (seen, id, sched, verdict) in runs {
        db.insert_report_run("mi", id, "", sched, seen, None, verdict, "{}")
            .unwrap();
    }
    let mut slo = nightly_slo();
    slo.verdict = Some(config::SloVerdict {
        from: config::VerdictFrom::Report,
        good: vec![
            "ok".into(),
            "ok_known".into(),
            "nothing_due".into(),
            "skipped".into(),
        ],
    });
    slo.note = Some(config::SloNote {
        when: "partial".into(),
        text: "partial: judged by shop (G1)".into(),
    });
    // The run events are ignored once the SLO reads the verdict.
    let base = vec![run(1_790_565_540, "ok")];
    let (events, note) = poller::slo_events(&db, &slo, &base, now);
    let v = poller::window_slo(&events, &slo, now);
    assert_eq!((v.counted, v.good, v.bad), (5, 2, 3), "{v:?}");
    assert_eq!(v.bad_days, vec!["2026-09-30", "2026-09-29", "2026-09-28"]);
    assert_eq!(
        note.as_deref(),
        Some("partial: judged by shop (G1)"),
        "latest scheduled verdict is partial"
    );
    // Without a verdict source, the run events count as before, no note.
    slo.verdict = None;
    let (events, note) = poller::slo_events(&db, &slo, &base, now);
    assert_eq!(events, base);
    assert_eq!(note, None);
}

// --- date the run by its own finish time -----------------------------

#[test]
fn slo_verdict_dates_runs_by_finished_at() {
    let dir = tmp_dir("r127-finished-at");
    let db = Db::open(&dir.path().join("curlew.db")).unwrap();
    let now = 1_790_760_600; // Wed 30 Sep 10:30 London
                             // (seen_at, id, verdict, run_json)
    let runs: [(i64, &str, Option<&str>, &str); 4] = [
        // The service's first recorded sighting: it finished (Mon 28 04:00)
        // before Curlew first saw a report, so it ran before Curlew was
        // watching: never counted, and history starts on Tue 29.
        (
            1_790_582_400,
            "f1",
            Some("ok"),
            r#"{"finished_at":1790564400}"#,
        ),
        // Seen 8 h after it finished (say Curlew was down): still dated at
        // its finish, Tue 29 04:00, before the deadline: good.
        (
            1_790_679_600,
            "f2",
            Some("ok"),
            r#"{"finished_at":1790650800}"#,
        ),
        // Finished 04:00, seen 09:30 the same day: dated at 04:00, before
        // the deadline: good (dated by the sighting it would be bad).
        (
            1_790_757_000,
            "f3",
            Some("ok"),
            r#"{"finished_at":1790737200}"#,
        ),
        // No finished_at: still dated by the sighting (Tue 29 08:00).
        (1_790_665_200, "f4", Some("ok"), "{}"),
    ];
    for (seen, id, verdict, json) in runs {
        db.insert_report_run("mi", id, "", true, seen, None, verdict, json)
            .unwrap();
    }
    let mut slo = nightly_slo();
    slo.verdict = Some(config::SloVerdict {
        from: config::VerdictFrom::Report,
        good: vec!["ok".into()],
    });
    let base = vec![run(1_790_737_200, "ok")]; // ignored: a verdict source wins
    let (events, note) = poller::slo_events(&db, &slo, &base, now);
    assert_eq!(
        events,
        vec![
            run(1_790_737_200, "ok"), // f3 at its finish, not the 09:30 sighting
            run(1_790_650_800, "ok"), // f2 at its finish, despite the late sighting
            run(1_790_665_200, "ok"), // f4 has no finish time: the sighting
        ],
        "{events:?}"
    );
    assert_eq!(note, None);
    let v = poller::window_slo(&events, &slo, now);
    assert_eq!(
        (v.counted, v.good, v.bad),
        (2, 2, 0),
        "Tue 29 and Wed 30, both on time: {v:?}"
    );
    assert!(v.bad_days.is_empty());
}

/// shared world: discovery, the freshness probe, the temp rule and the
/// panel ranges — everything a pass needs except the pin's which-query, which
/// each test mounts itself.
async fn which_world(
    dir: &std::path::Path,
    server: &MockServer,
    budget: usize,
) -> (poller::Poller, Arc<Db>, Arc<cache::Cache>) {
    let b = build_poller(dir, server, budget).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "time() - max(timestamp(up))"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "5"] }] }
            }))
        )
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "max by (instance) (node_cpu_temp_celsius{instance=~\"web1:[0-9]+\"}) - 68"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": { "instance": "web1:9100" }, "value": [1700000000, "-13"] }] }
            }))
        )
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(matrix_body()))
        .mount(server)
        .await;
    b
}

/// a pinned fs.free panel whose which-query answers with a labelled
/// row is titled "disk used (fullest: /var)".
#[tokio::test]
async fn pinned_which_panel_names_the_deciding_series() {
    let dir = tmp_dir("which");
    let server = MockServer::start().await;
    let (which_expr, label, word) = pins::which_for("fs.free", "").unwrap();
    let rendered = catalog::render(which_expr, "web1");
    let (poller, db, cache) = which_world(dir.path(), &server, 64).await;
    // The which-query answers the way the backend would: one labelled row.
    let mut metric = serde_json::Map::new();
    metric.insert(label.to_string(), serde_json::json!("/var"));
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", rendered))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [{ "metric": metric, "value": [1700000000, "0.12"] }] }
            }))
        )
        .mount(&server)
        .await;
    let s = pins::suggestion("fs.free").unwrap();
    db.add_pin("host", "web1", "fs.free", &s.title, &s.unit, &s.expr, 0)
        .unwrap();
    assert!(poller.pass().await.unwrap());

    let web1 = &cache.get().entities[0];
    let panel = web1
        .panels
        .iter()
        .find(|p| p.id.starts_with("pin."))
        .unwrap();
    assert_eq!(panel.title, format!("disk used ({word}: /var)"));
}

/// 31 Oct (the owner): the disk pin is % used, one line per filesystem, and
/// its headline is the fullest one, not the sum of them.
#[tokio::test]
async fn pinned_disk_panel_has_a_line_per_filesystem_and_headlines_the_fullest() {
    let dir = tmp_dir("disklines");
    let server = MockServer::start().await;
    let s = pins::suggestion("fs.free").unwrap();
    let now = chrono::Utc::now().timestamp() as f64;
    let series = |mount: &str, v: &str| {
        let vals: Vec<serde_json::Value> = (0..288)
            .map(|i| serde_json::json!([now - 86400.0 + i as f64 * 300.0, v]))
            .collect();
        serde_json::json!({ "metric": { "mountpoint": mount }, "values": vals })
    };
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .and(query_param("query", catalog::render(&s.expr, "web1")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "matrix", "result": [series("/", "30"), series("/mnt/wd", "60")] }
        })))
        .with_priority(1)
        .mount(&server)
        .await;
    let (poller, db, cache) = which_world(dir.path(), &server, 64).await;
    db.add_pin("host", "web1", "fs.free", &s.title, &s.unit, &s.expr, 0)
        .unwrap();
    assert!(poller.pass().await.unwrap());

    let web1 = &cache.get().entities[0];
    let panel = web1
        .panels
        .iter()
        .find(|p| p.id.starts_with("pin."))
        .unwrap();
    assert_eq!(panel.current, Some(60.0), "the fullest, not 90");
    let labels: Vec<&str> = panel
        .series
        .lines
        .iter()
        .map(|l| l.label.as_str())
        .collect();
    assert_eq!(labels, ["/mnt/wd", "/"]);
}

/// a failing which-query keeps the plain title — never a guess.
#[tokio::test]
async fn pinned_which_panel_keeps_the_plain_title_when_the_query_fails() {
    let dir = tmp_dir("whichfail");
    let server = MockServer::start().await;
    let (which_expr, _, _) = pins::which_for("fs.free", "").unwrap();
    let (poller, db, cache) = which_world(dir.path(), &server, 64).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", catalog::render(which_expr, "web1")))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let s = pins::suggestion("fs.free").unwrap();
    db.add_pin("host", "web1", "fs.free", &s.title, &s.unit, &s.expr, 0)
        .unwrap();
    assert!(poller.pass().await.unwrap());

    let web1 = &cache.get().entities[0];
    let panel = web1
        .panels
        .iter()
        .find(|p| p.id.starts_with("pin."))
        .unwrap();
    assert_eq!(panel.title, "disk used (fullest filesystem)");
}

/// a rule naming deciding-row labels is per-series by design — not
/// warned — only when the deciding row carries those labels; a typo or a
/// missing label still warns. {{entity}}/{{value}} alone are not labels.
#[test]
fn per_series_by_design_needs_the_named_labels_on_the_row() {
    let row: std::collections::BTreeMap<String, String> =
        [("book".to_string(), "b1".to_string())].into();
    assert!(poller::per_series_by_design(
        "Paper book {{book}} has negative cash ({{value}})",
        "",
        Some(&row)
    ));
    assert!(
        !poller::per_series_by_design("Paper book {{bok}} is short", "", Some(&row)),
        "a typo still warns"
    );
    assert!(
        !poller::per_series_by_design("{{entity}} is hot", "on {{mic}}", Some(&row)),
        "mic is not on the row"
    );
    assert!(!poller::per_series_by_design(
        "{{entity}} is hot ({{value}})",
        "above the line",
        Some(&row)
    ));
    assert!(!poller::per_series_by_design(
        "Paper book {{book}}",
        "",
        None
    ));
}

// --- rules on status-report facts -----------------------------------

fn fact_line(generated_at: i64, facts: serde_json::Value) -> String {
    let mut v: serde_json::Value =
        serde_json::from_str(&status_line(generated_at, "a-1", "0.30.0", "shop", "")).unwrap();
    v["facts"] = facts;
    v.to_string()
}

fn alert(fact: &str, when: &str, severity: config::Severity, summary: &str) -> config::FactAlert {
    config::FactAlert {
        fact: fact.into(),
        when: when.into(),
        severity,
        for_duration: None,
        summary: summary.into(),
        description: String::new(),
    }
}

fn state_of(db: &Db, rule: &str) -> Option<(String, String)> {
    db.load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == rule)
        .map(|s| (s.state, s.summary))
}

const REC: &str = "curlew.fact.shop.reconciliation_ok";

async fn swap_report(server: &MockServer, line: String) {
    server.reset().await;
    mount_report_basics(server).await;
    mount_report_lines(server, &[line]).await;
}

/// false fires (default `for` 0 in this world), true resolves; a
/// numeric comparison fills {{value}}.
#[tokio::test]
async fn fact_rule_fires_on_its_condition_and_resolves() {
    let dir = tmp_dir("r147-fire");
    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp();
    mount_report_lines(
        &server,
        &[fact_line(
            now - 60,
            serde_json::json!({ "v": "mi/1", "reconciliation_ok": false, "stale_fundamentals": 3 }),
        )],
    )
    .await;
    let alerts = vec![
        alert("reconciliation_ok", "false", config::Severity::Page, ""),
        alert(
            "stale_fundamentals",
            "> 0",
            config::Severity::Warn,
            "{{value}} stale fundamentals on {{entity}}",
        ),
    ];
    let (poller, db) = report_world_with(dir.path(), &server, alerts, 20 * 60).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(
        state_of(&db, REC),
        Some(("firing".into(), "shop's reconciliation_ok is false".into()))
    );
    assert_eq!(
        state_of(&db, "curlew.fact.shop.stale_fundamentals"),
        Some(("firing".into(), "3 stale fundamentals on shop".into()))
    );
    assert_eq!(
        state_of(&db, "curlew.report.shop").map(|s| s.0),
        None,
        "the report itself is fine"
    );

    swap_report(
        &server,
        fact_line(
            now - 30,
            serde_json::json!({ "v": "mi/1", "reconciliation_ok": true, "stale_fundamentals": 0 }),
        ),
    )
    .await;
    poller.pass().await.unwrap();
    assert_eq!(state_of(&db, REC), None, "resolved");
    assert_eq!(state_of(&db, "curlew.fact.shop.stale_fundamentals"), None);
}

/// a stale report holds a firing fact rule (a gap never clears an
/// alert) and the report rule fires instead.
#[tokio::test]
async fn stale_report_holds_the_fact_rule_and_fires_the_report_rule() {
    let dir = tmp_dir("r147-stale");
    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp();
    mount_report_lines(
        &server,
        &[fact_line(
            now - 60,
            serde_json::json!({ "v": "mi/1", "reconciliation_ok": false }),
        )],
    )
    .await;
    let alerts = vec![alert(
        "reconciliation_ok",
        "false",
        config::Severity::Page,
        "",
    )];
    let (poller, db) = report_world_with(dir.path(), &server, alerts, 20 * 60).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(state_of(&db, REC).map(|s| s.0), Some("firing".into()));

    // The report goes stale while saying "true": not trusted, so held.
    swap_report(
        &server,
        fact_line(
            now - 35 * 60,
            serde_json::json!({ "v": "mi/1", "reconciliation_ok": true }),
        ),
    )
    .await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(
        state_of(&db, REC).map(|s| s.0),
        Some("firing".into()),
        "held through the stale report"
    );
    let (state, summary) = state_of(&db, "curlew.report.shop").expect("the report rule");
    assert_eq!(state, "firing");
    assert!(summary.contains("status report is 35 m old"), "{summary}");
}

/// a missing or mistyped fact is a gap; the report rule names it.
#[tokio::test]
async fn missing_or_mistyped_fact_holds_and_the_report_rule_names_it() {
    let dir = tmp_dir("r147-missing");
    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp();
    mount_report_lines(
        &server,
        &[fact_line(now - 60, serde_json::json!({ "v": "mi/1" }))],
    )
    .await;
    let alerts = vec![alert(
        "reconciliation_ok",
        "false",
        config::Severity::Page,
        "",
    )];
    let (poller, db) = report_world_with(dir.path(), &server, alerts, 20 * 60).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(state_of(&db, REC), None, "never opened from a gap");
    let (_, summary) = state_of(&db, "curlew.report.shop").expect("the report rule");
    assert_eq!(
        summary,
        "shop: fact reconciliation_ok is missing from the report"
    );

    // A string where a boolean is expected (a fresh world: the summary
    // is kept from the moment the rule fired).
    let dir = tmp_dir("r147-mistyped");
    let server = MockServer::start().await;
    mount_report_lines(
        &server,
        &[fact_line(
            now - 30,
            serde_json::json!({ "v": "mi/1", "reconciliation_ok": "false" }),
        )],
    )
    .await;
    let alerts = vec![alert(
        "reconciliation_ok",
        "false",
        config::Severity::Page,
        "",
    )];
    let (poller, db) = report_world_with(dir.path(), &server, alerts, 20 * 60).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(state_of(&db, REC), None, "a string is not false");
    let (_, summary) = state_of(&db, "curlew.report.shop").expect("the report rule");
    assert_eq!(
        summary,
        r#"shop: fact reconciliation_ok is "false", not a boolean"#
    );
}

/// a logs backend unreadable for longer than max_age fires
/// the report rule instead of staying a silent gap.
#[tokio::test]
async fn unreadable_reports_fire_the_report_rule_after_max_age() {
    let dir = tmp_dir("r147-unread");
    let server = MockServer::start().await;
    mount_report_basics(&server).await;
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let (poller, db) = report_poller(dir.path(), &server, vec![], 1);
    poller.pass().await.unwrap();
    assert_eq!(
        state_of(&db, "curlew.report.shop"),
        None,
        "within max_age: a gap"
    );
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap(); // pending, then firing
    let (state, summary) = state_of(&db, "curlew.report.shop").expect("the report rule");
    assert_eq!(state, "firing");
    assert!(
        summary.starts_with("Curlew cannot read shop's status reports (for "),
        "{summary}"
    );
}

/// an alert whose rule is removed from the config is closed as
/// resolved on the next pass — no notification, the entity no longer
/// degraded — instead of staying active forever.
#[tokio::test]
async fn removed_rule_closes_its_alert_without_notifying() {
    let (p, db, push, dir, prom) = temp_harness("r139", |_| {}).await;
    p.pass().await.unwrap(); // pending
    p.pass().await.unwrap(); // firing, delivered
    assert_eq!(temp_rule_state(&db), "firing");
    let sent = push.received_requests().await.unwrap().len();

    // The same database under a config without the rule (its file removed).
    let mut c = cfg(dir.path(), &prom.uri(), 64);
    c.alerts.rules.retain(|r| r.id != "host.temp.high");
    let c = Arc::new(c);
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let p2 = poller::Poller::new(
        c,
        Arc::clone(&db),
        disc,
        Arc::new(cache::Cache::new()),
        pover,
    );
    p2.pass().await.unwrap();
    p2.pass().await.unwrap();
    assert_eq!(temp_rule_state(&db), "", "no longer active");
    let ev = db.recent_events(5).unwrap();
    assert!(ev.iter().any(|e| e.rule_id == "host.temp.high"
        && e.state == "resolved"
        && e.description == "rule removed from the config"));
    assert_eq!(
        push.received_requests().await.unwrap().len(),
        sent,
        "nothing sent"
    );
    assert_eq!(db.outbox_depth().unwrap(), 0);
    let web1 = db
        .list_entities()
        .unwrap()
        .into_iter()
        .find(|e| e.name == "web1")
        .unwrap();
    assert_ne!(web1.status, "degraded");
}

// --- challenge round 1 fixes ----------------------------------

fn page_cfg(dir: &std::path::Path) -> Config {
    let mut c = cfg(dir, "http://127.0.0.1:9", 64);
    c.alerts.rules = vec![Rule {
        severity: Severity::Page,
        ..temp_rule()
    }];
    c
}

/// A flapping page is ONE resolved row (its newest resolve, "N×"), dated by
/// the resolve and linking its firing; other events still make the feed.
#[test]
fn flapping_page_is_one_resolved_row() {
    let dir = tmp_dir("rv1-flap");
    let db = Db::open(&dir.path().join("curlew.db")).unwrap();
    let c = page_cfg(dir.path());
    let now = 1_800_000_000;
    for i in 0..30 {
        let t = now - 20 * 3600 + i * 1200;
        db.insert_alert_event(
            t,
            "host.temp.high",
            "web1",
            "firing",
            "web1 is hot",
            "above",
            None,
            None,
        )
        .unwrap();
        db.insert_alert_event(
            t + 600,
            "host.temp.high",
            "web1",
            "resolved",
            "web1 is hot",
            "above",
            None,
            None,
        )
        .unwrap();
    }
    db.insert_service_event("web", "deploy", now - 3600, "", "v2")
        .unwrap();
    let deploys = poller::deploys_between(&db, dir.path(), now - 86_400, now);
    let events = poller::feed_events(&db, &c, vec![], &deploys, now - 86_400, now).unwrap();
    let feed = narrate::compose_feed(events, now);
    let rows: Vec<_> = feed
        .iter()
        .filter(|f| f.id.starts_with("resolved:web1:"))
        .collect();
    assert_eq!(rows.len(), 1, "{feed:?}");
    let last_fire = now - 20 * 3600 + 29 * 1200;
    assert_eq!(rows[0].at, last_fire + 600, "dated by its newest resolve");
    assert_eq!(
        rows[0].link,
        format!("/entity/web1?at={last_fire}"),
        "links its firing"
    );
    assert!(
        rows[0].support.ends_with("resolved 30× in 24 h"),
        "{}",
        rows[0].support
    );
    assert!(
        feed.iter().any(|f| f.id.starts_with("deploy:web:")),
        "the deploy survives"
    );
}

/// feed_at: an acked alert keeps the rule's description, not the ack note.
#[test]
fn feed_at_keeps_the_rule_description_through_an_ack() {
    let dir = tmp_dir("rv1-ack");
    let db = Db::open(&dir.path().join("curlew.db")).unwrap();
    let c = page_cfg(dir.path());
    let now = 1_800_000_000;
    db.insert_alert_event(
        now - 3600,
        "host.temp.high",
        "web1",
        "firing",
        "web1 is hot",
        "above the comfort line",
        None,
        None,
    )
    .unwrap();
    db.insert_alert_event(
        now - 1800,
        "host.temp.high",
        "web1",
        "acked",
        "web1 is hot",
        "acked via web",
        None,
        None,
    )
    .unwrap();
    let feed = poller::feed_at(&db, &c, now - 600).unwrap();
    let item = feed
        .iter()
        .find(|f| f.entity == "web1" && f.needs)
        .expect("active at the cursor");
    assert!(item.acked);
    assert_eq!(item.support, "above the comfort line");
    assert_eq!(item.at, now - 3600, "dated by its firing");
    // Before it fired: not there.
    assert!(poller::feed_at(&db, &c, now - 7200)
        .unwrap()
        .iter()
        .all(|f| !f.needs));
}

/// A partial run with no stage name reads "partial", never "ok".
#[test]
fn partial_run_without_a_stage_is_not_ok() {
    let dir = tmp_dir("rv1-partial");
    let db = Db::open(&dir.path().join("curlew.db")).unwrap();
    let c = page_cfg(dir.path());
    let now = 1_800_000_000;
    db.insert_service_event("mi", "run", now - 600, "partial", "")
        .unwrap();
    let feed = narrate::compose_feed(
        poller::feed_events(&db, &c, vec![], &[], now - 86_400, now).unwrap(),
        now,
    );
    let run = feed.iter().find(|f| f.id.starts_with("run:mi:")).unwrap();
    assert_eq!(run.title, "mi's run finished partial");
    assert_eq!(run.sev, "warn");
    assert!(run.needs);
}

/// One deploy reported by both sources within 10 min counts once — the
/// status report's "release (version)" note matches CI's version — but two
/// deploys from one source are two (a redeploy).
#[test]
fn deploys_reported_twice_count_once() {
    let dir = tmp_dir("rv1-deploys");
    let db = Db::open(&dir.path().join("curlew.db")).unwrap();
    let now = 1_800_000_000;
    db.insert_service_event("mi", "deploy", now - 3600, "", "v31 (0.31.0)")
        .unwrap();
    std::fs::write(
        dir.path().join("events.jsonl"),
        format!("{}\n{}\n{}\n",
            serde_json::json!({ "kind": "deploy", "at": now - 3500, "entity": "mi", "note": "0.31.0" }),
            serde_json::json!({ "kind": "deploy", "at": now - 600, "entity": "web" }),
            serde_json::json!({ "kind": "deploy", "at": now - 400, "entity": "web" })),
    )
    .unwrap();
    let d = poller::deploys_between(&db, dir.path(), now - 86_400, now);
    assert_eq!(
        d.iter().filter(|d| d.entity == "mi").count(),
        1,
        "one deploy, two sources"
    );
    assert_eq!(
        d.iter().filter(|d| d.entity == "web").count(),
        2,
        "a redeploy from one source is two"
    );
}

/// a service deploy just before `from` and its JSONL line just after
/// pair across the edge and count once (in the earlier window), not twice.
#[test]
fn deploy_pair_straddling_from_counts_once() {
    let dir = tmp_dir("r152-edge");
    let db = Db::open(&dir.path().join("curlew.db")).unwrap();
    let now = 1_800_000_000;
    let from = now - 86_400;
    db.insert_service_event("mi", "deploy", from - 100, "", "0.31.0")
        .unwrap();
    std::fs::write(
        dir.path().join("events.jsonl"),
        format!("{}\n", serde_json::json!({ "kind": "deploy", "at": from + 100, "entity": "mi", "note": "0.31.0" })),
    )
    .unwrap();
    let later = poller::deploys_between(&db, dir.path(), from, now);
    let earlier = poller::deploys_between(&db, dir.path(), from - 86_400, from);
    assert_eq!(
        later.len() + earlier.len(),
        1,
        "one deploy across both windows"
    );
}

/// the match is one-to-one (a service deploy absorbs at most one
/// `curlew event deploy` line) and compares version tokens, not substrings.
#[test]
fn deploy_dedupe_is_one_to_one_by_version_token() {
    let dir = tmp_dir("r149-deploys");
    let db = Db::open(&dir.path().join("curlew.db")).unwrap();
    let now = 1_800_000_000;
    db.insert_service_event("mi", "deploy", now - 3600, "", "")
        .unwrap();
    db.insert_service_event("web", "deploy", now - 3600, "", "1.2")
        .unwrap();
    db.insert_service_event("api", "deploy", now - 3600, "", "v31 (0.31.0)")
        .unwrap();
    db.insert_service_event("web1", "deploy", now - 3600, "", "1.2.3")
        .unwrap();
    db.insert_service_event("sha", "deploy", now - 3600, "", "abc1234def5678")
        .unwrap();
    // A versioned match is taken before an empty-note one.
    db.insert_service_event("cmp", "deploy", now - 3600, "", "")
        .unwrap();
    db.insert_service_event("cmp", "deploy", now - 3300, "", "1.2.3")
        .unwrap();
    // Noteless redeploys pair off in order, not with the nearest.
    db.insert_service_event("seq", "deploy", now - 3600, "", "")
        .unwrap();
    db.insert_service_event("seq", "deploy", now - 3200, "", "")
        .unwrap();
    std::fs::write(
        dir.path().join("events.jsonl"),
        format!("{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
            serde_json::json!({ "kind": "deploy", "at": now - 3390, "entity": "seq" }),
            serde_json::json!({ "kind": "deploy", "at": now - 2900, "entity": "seq" }),
            serde_json::json!({ "kind": "deploy", "at": now - 3540, "entity": "web1", "note": "v1.2.3" }),
            serde_json::json!({ "kind": "deploy", "at": now - 3540, "entity": "sha", "note": "abc1234" }),
            serde_json::json!({ "kind": "deploy", "at": now - 3500, "entity": "cmp", "note": "1.2.3" }),
            serde_json::json!({ "kind": "deploy", "at": now - 3400, "entity": "cmp", "note": "1.2.4" }),
            serde_json::json!({ "kind": "deploy", "at": now - 3500, "entity": "mi" }),
            serde_json::json!({ "kind": "deploy", "at": now - 3140, "entity": "mi" }),
            serde_json::json!({ "kind": "deploy", "at": now - 3500, "entity": "web", "note": "1.2.3" }),
            serde_json::json!({ "kind": "deploy", "at": now - 3500, "entity": "api", "note": "v31 (0.31.1)" })),
    )
    .unwrap();
    let d = poller::deploys_between(&db, dir.path(), now - 86_400, now);
    let n = |e: &str| d.iter().filter(|d| d.entity == e).count();
    assert_eq!(
        n("mi"),
        2,
        "two jsonl deploys 6 min apart: the service deploy absorbs one"
    );
    assert_eq!(n("web"), 2, "\"1.2\" is not \"1.2.3\"");
    assert_eq!(n("api"), 2, "a shared name is not the same version");
    assert_eq!(n("web1"), 1, "\"v1.2.3\" is \"1.2.3\"");
    assert_eq!(n("sha"), 1, "a short sha names its full sha");
    assert_eq!(
        n("cmp"),
        2,
        "1.2.3 takes the versioned deploy, 1.2.4 the empty one"
    );
    assert_eq!(
        n("seq"),
        2,
        "two noteless redeploys from both sources are two"
    );
}

/// separators beyond spaces, an empty-note line pairs only
/// after the versioned lines, and an all-digit id is not a sha prefix.
#[test]
fn deploy_dedupe_tokens_and_empty_lines_last() {
    let dir = tmp_dir("r149-deploys-2");
    let db = Db::open(&dir.path().join("curlew.db")).unwrap();
    let now = 1_800_000_000;
    for (e, n) in [
        ("gd", "1.2.3"),
        ("at", "1.2.3"),
        ("sl", "1.2.3"),
        ("dot", "1.2.3"),
        ("num", "12345678"),
        ("st", "1.2.3"),
        ("sv", "0.31.0+abc1234"),
        ("us", "1.2.3"),
    ] {
        db.insert_service_event(e, "deploy", now - 3600, "", n)
            .unwrap();
    }
    // Reachable from the empty line (570 s) but not from the 1.2.3 one (650 s).
    db.insert_service_event("st", "deploy", now - 3850, "", "")
        .unwrap();
    let line = |e: &str, at: i64, n: &str| {
        serde_json::json!({ "kind": "deploy", "at": at, "entity": e, "note": n }).to_string()
    };
    let lines = [
        line("gd", now - 3500, "v1.2.3-4-gabc1234"),
        line("at", now - 3500, "web@1.2.3"),
        line("sl", now - 3500, "release/1.2.3"),
        line("dot", now - 3500, "deployed 1.2.3."),
        line("num", now - 3500, "1234567"),
        line("sv", now - 3500, "0.31.0"),
        line("us", now - 3500, "release_1.2.3"),
        // The empty line comes first in time but must not steal 1.2.3's
        // partner (it would leave 1.2.3 unpaired: 3 deploys, not 2).
        line("st", now - 3280, ""),
        line("st", now - 3200, "1.2.3"),
    ];
    std::fs::write(dir.path().join("events.jsonl"), lines.join("\n") + "\n").unwrap();
    let d = poller::deploys_between(&db, dir.path(), now - 86_400, now);
    let n = |e: &str| d.iter().filter(|d| d.entity == e).count();
    assert_eq!(n("gd"), 1, "git describe names its version");
    assert_eq!(n("at"), 1, "name@version");
    assert_eq!(n("sl"), 1, "release/version");
    assert_eq!(n("dot"), 1, "a trailing full stop");
    assert_eq!(n("num"), 2, "digits only are not a sha prefix");
    assert_eq!(n("sv"), 1, "semver build metadata");
    assert_eq!(n("us"), 1, "name_version");
    assert_eq!(n("st"), 2, "each line pairs: the versioned one first");
}

/// a removed rule's pending alert is closed without a "resolved"
/// event (it never fired).
#[test]
fn removed_pending_alert_closes_without_a_resolve() {
    let dir = tmp_dir("rv1-pending");
    let db = Db::open(&dir.path().join("curlew.db")).unwrap();
    db.set_alert_state(
        "gone",
        "web1",
        "pending",
        100,
        60,
        Some(100),
        None,
        "s",
        "d",
        None,
    )
    .unwrap();
    db.set_alert_state(
        "gone2", "web1", "firing", 100, 60, None, None, "s", "d", None,
    )
    .unwrap();
    let known: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let closed = db.close_orphan_states(&known, 200).unwrap();
    assert_eq!(closed.len(), 2);
    let ev = db.recent_events(10).unwrap();
    assert!(
        !ev.iter().any(|e| e.rule_id == "gone"),
        "pending: no resolve"
    );
    assert!(ev
        .iter()
        .any(|e| e.rule_id == "gone2" && e.state == "resolved"));
}

/// A report dated in the future is not current: fact rules hold.
#[tokio::test]
async fn future_dated_report_is_not_current() {
    let dir = tmp_dir("rv1-future");
    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp();
    mount_report_lines(
        &server,
        &[fact_line(
            now + 86_400,
            serde_json::json!({ "v": "mi/1", "reconciliation_ok": false }),
        )],
    )
    .await;
    let alerts = vec![alert(
        "reconciliation_ok",
        "false",
        config::Severity::Page,
        "",
    )];
    let (poller, db) = report_world_with(dir.path(), &server, alerts, 20 * 60).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(state_of(&db, REC), None, "never fires from a future report");
    let (_, summary) = state_of(&db, "curlew.report.shop").expect("the report rule");
    assert!(
        summary.contains("dated 1 d in the future") || summary.contains("in the future"),
        "{summary}"
    );
}

// --- rule_row / named_labels -------------------------------------------

#[test]
fn rule_row_returns_the_labels_of_the_max_matching_row() {
    let rows = vec![
        row(&[("service", "mi"), ("stage", "ingest")], Some(0.0)),
        row(&[("service", "mi"), ("stage", "fill")], Some(f64::NAN)),
        row(&[("service", "mi"), ("stage", "recommend")], Some(2.0)),
        row(&[("service", "other"), ("stage", "x")], Some(9.0)),
    ];
    let l = poller::rule_row(&rows, "mi", "service").unwrap();
    assert_eq!(
        l.get("stage").unwrap(),
        "recommend",
        "the deciding row is the max finite value over the entity's rows"
    );
}

#[test]
fn rule_row_single_unlabelled_row_and_all_nan() {
    assert_eq!(
        poller::rule_row(&[row(&[], Some(1.0))], "web1", "service")
            .unwrap()
            .len(),
        0
    );
    let rows = vec![
        row(&[("instance", "web1:9100")], Some(f64::NAN)),
        row(&[("instance", "web1:9101")], Some(f64::NAN)),
    ];
    assert!(poller::rule_row(&rows, "web1", "service").is_none());
    // An unlabelled row does not fall back when labelled rows exist.
    let rows = vec![row(&[("service", "web-1")], Some(1.0)), row(&[], Some(5.0))];
    assert!(poller::rule_row(&rows, "web1", "service").is_none());
}

#[test]
fn named_labels_dedupes_and_skips_entity_and_value() {
    assert_eq!(
        poller::named_labels(
            "{{entity}} is hot ({{mountpoint}})",
            "{{mountpoint}} shows {{reason}} at {{value}}"
        ),
        vec!["mountpoint".to_string(), "reason".to_string()]
    );
    assert!(poller::named_labels("{{entity}} at {{value}}", "").is_empty());
}

// --- window SLO edges ---------------------------------------------------

#[test]
fn window_slo_all_days_counts_weekends_and_full_window_has_no_since() {
    let mut slo = nightly_slo();
    slo.days = "all".into();
    slo.tz = "UTC".into();
    slo.window_days = 4;
    let events = vec![
        run(1_790_395_200, "ok"),      // Sat 26 04:00 — good
        run(1_790_409_600, "ok"),      // Sat 26 08:00 — same day, late
        run(1_790_485_200, "ok"),      // Sun 27 05:00 — good
        run(1_790_568_000, "partial"), // Mon 28 04:00 — bad
    ];
    let v = poller::window_slo(&events, &slo, 1_790_672_400); // Tue 29 09:00, no run
    assert_eq!((v.counted, v.good, v.bad), (4, 2, 2), "{v:?}");
    assert_eq!(v.bad_days, vec!["2026-09-29", "2026-09-28"]);
    assert!(v.since.is_none(), "the whole window was counted");
}

#[test]
fn window_slo_bad_timezone_and_deadline_use_the_defaults() {
    let mut slo = nightly_slo();
    slo.tz = "Mars/Olympus".into();
    slo.deadline = "noon".into();
    slo.days = "all".into();
    slo.window_days = 1;
    // The defaults (UTC, 07:00) put the run on Mon 28 before the deadline.
    let events = vec![run(1_790_569_800, "ok")]; // Mon 28 06:30
    let v = poller::window_slo(&events, &slo, 1_790_586_000); // Mon 28 09:00
    assert_eq!((v.counted, v.good, v.bad), (1, 1, 0), "{v:?}");
}

#[test]
fn append_deploy_appends_one_json_line_per_call() {
    let dir = tmp_dir("append-deploy");
    let p1 = poller::append_deploy(dir.path(), "web1", "v1.0").unwrap();
    let p2 = poller::append_deploy(dir.path(), "web-1", "v2").unwrap();
    assert_eq!(p1, p2);
    let text = std::fs::read_to_string(&p1).unwrap();
    let lines = text.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 2);
    let a: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(a["entity"], "web1");
    assert_eq!(a["kind"], "deploy");
    assert_eq!(a["note"], "v1.0");
    assert!(a["at"].is_i64());
    let b: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(b["entity"], "web-1");
}

// a shipping host's beat. Over an hour old fires with the age; a
// store that doesn't answer holds the alert, never resolves it.
#[tokio::test]
async fn logs_beat_fires_when_a_hosts_lines_stop_and_holds_through_a_gap() {
    let dir = tmp_dir("r247-beat");
    let server = MockServer::start().await;
    mount_report_basics(&server).await;
    let now = chrono::Utc::now().timestamp();
    let beat = |age: i64| {
        let t = chrono::DateTime::from_timestamp(now - age, 0)
            .unwrap()
            .to_rfc3339();
        serde_json::json!({ "_time": t, "_msg": "beat", "host.name": "mon1",
            "systemd.unit": "curlew-logs-beat.service" })
        .to_string()
    };
    let c = Arc::new({
        let mut c = cfg(dir.path(), &server.uri(), 64);
        c.alerts.rules = vec![];
        c.alerts.default_for = Dur::from_secs(0);
        c.backends.logs_store = vec![config::LogsStore {
            url: server.uri(),
            hosts: vec!["mon1".into()],
        }];
        c.add_service_rules();
        c
    });
    let db = Arc::new(Db::open(&dir.path().join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    let poller = poller::Poller::new(
        c,
        Arc::clone(&db),
        disc,
        Arc::new(cache::Cache::new()),
        pover,
    );
    let rule = |db: &Db| {
        db.load_alert_states()
            .unwrap()
            .into_iter()
            .find(|s| s.rule_id == "curlew.logs_beat.mon1")
            .map(|s| (s.state, s.summary))
    };
    let logs = |body: String, status: u16| {
        Mock::given(method("GET"))
            .and(path("/select/logsql/query"))
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
    };

    let remount = |body: String, status: u16| {
        let server = &server;
        async move {
            server.reset().await;
            mount_report_basics(server).await;
            logs(body, status).mount(server).await;
        }
    };
    logs(beat(5 * 60), 200).mount(&server).await;
    poller.pass().await.unwrap();
    assert_eq!(rule(&db), None, "a 5-minute-old beat opens nothing");

    remount(beat(74 * 60), 200).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    let want = Some((
        "firing".to_string(),
        "no log lines from mon1 for 74 minutes".to_string(),
    ));
    assert_eq!(rule(&db), want);

    remount(String::new(), 503).await;
    poller.pass().await.unwrap();
    assert_eq!(
        rule(&db),
        want,
        "a store that didn't answer holds the alert"
    );

    remount(beat(5 * 60), 200).await;
    poller.pass().await.unwrap();
    assert!(
        rule(&db).is_none_or(|(st, _)| st == "resolved"),
        "a fresh beat resolves it: {:?}",
        rule(&db)
    );

    remount(String::new(), 200).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(
        rule(&db),
        Some((
            "firing".to_string(),
            "no log lines from mon1 for over 24 hours".to_string()
        )),
        "no beat in the day"
    );
}

/// DESIGN §4: a repeat sent through a data gap keeps the last good sentence and number, never "n/a".
#[tokio::test]
async fn a_repeat_through_a_gap_keeps_the_last_number() {
    let (p, _db, push, _dir, prom) = temp_harness("gap-repeat", |_| {}).await;
    p.pass().await.unwrap(); // pending
    p.pass().await.unwrap(); // firing: queued + delivered
    prom.reset().await;
    mount_temp_rows(&prom, serde_json::json!([])).await; // the rule's series is gone: a gap
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    p.pass().await.unwrap(); // the repeat is due, the alert holds
    p.pass().await.unwrap(); // deliver it
    let bodies: Vec<String> = push
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect();
    assert!(
        bodies.len() >= 2,
        "a repeat went out through the gap: {bodies:?}"
    );
    let last = bodies.last().unwrap();
    assert!(!last.contains("n%2Fa") && !last.contains("n/a"), "{last}");
    assert!(last.contains("13"), "the last good number stays: {last}");
}
