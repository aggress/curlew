// the ratio SLO's card line —
// budget left / exhausted in / bad requests last 1 h — on the entity
// page, from the readings the poller's ratio_slo_eval already makes.
// A gap leaves the numbers None and the tone neutral.
#[path = "mods/agents.rs"]
mod agents;
#[path = "mods/alert.rs"]
mod alert;
#[path = "mods/burn.rs"]
mod burn;
#[path = "mods/cache.rs"]
mod cache;
#[path = "mods/capture.rs"]
mod capture;
#[path = "mods/catalog.rs"]
mod catalog;
#[path = "mods/chart.rs"]
mod chart;
#[path = "mods/config.rs"]
mod config;
#[path = "mods/db.rs"]
mod db;
#[path = "mods/discover.rs"]
mod discover;
#[path = "mods/doctor.rs"]
mod doctor;
#[path = "mods/logs.rs"]
mod logs;
#[path = "mods/mcp.rs"]
mod mcp;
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
#[path = "mods/theme.rs"]
mod theme;
#[path = "common/tmp.rs"]
#[allow(dead_code)]
mod tmp;
#[path = "mods/web.rs"]
mod web;

use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use config::{Config, Dur, Severity};
use db::Db;
use tower::ServiceExt;
use web::AppState;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const NOW: i64 = 1_760_000_000;

// --- poller side (harness: tests/ratio_slo_poller.rs) --------------------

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
    c
}

async fn mount_discovery_async(server: &MockServer, services: &[&str], instances: &[&str]) {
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

fn auth_ratio_slo() -> config::RatioSloConfig {
    config::RatioSloConfig {
        id: "auth.availability".into(),
        entity: "auth".into(),
        objective: "99.5% of requests succeed over 30 days".into(),
        target: 0.995,
        window_days: 30,
        errors: "sum(rate(e{service=\"{entity}\"}[{window}]))".into(),
        total: "sum(rate(t{service=\"{entity}\"}[{window}]))".into(),
        severity: Severity::Page,
    }
}

fn ratio_q(w: &str) -> String {
    format!("(sum(rate(e{{service=\"auth\"}}[{w}]))) / (sum(rate(t{{service=\"auth\"}}[{w}])))")
}

const RATIO_WINDOWS: [&str; 7] = ["5m", "30m", "1h", "2h", "6h", "1d", "3d"];

async fn mount_scalar(
    server: &MockServer,
    query: &str,
    v: Option<f64>,
    priority: u8,
    times: Option<u64>,
) {
    let resp = match v {
        Some(v) => ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [{ "metric": { "service": "auth" }, "value": [NOW as f64, v.to_string()] }] }
        })),
        None => ResponseTemplate::new(500),
    };
    let m = Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", query))
        .respond_with(resp)
        .with_priority(priority);
    match times {
        Some(n) => m.up_to_n_times(n).mount(server).await,
        None => m.mount(server).await,
    }
}

async fn mount_ratio(
    server: &MockServer,
    ratio: impl Fn(&str) -> Option<f64>,
    total_1h: Option<f64>,
    budget: Option<f64>,
    priority: u8,
    times: Option<u64>,
) {
    for w in RATIO_WINDOWS {
        mount_scalar(server, &ratio_q(w), ratio(w), priority, times).await;
    }
    mount_scalar(
        server,
        "sum(rate(t{service=\"auth\"}[1h]))",
        total_1h,
        priority,
        times,
    )
    .await;
    mount_scalar(server, &ratio_q("30d"), budget, priority, times).await;
}

async fn ratio_world(
    dir: &std::path::Path,
    server: &MockServer,
    budget: usize,
) -> (poller::Poller, Arc<Db>, Arc<cache::Cache>) {
    mount_discovery_async(server, &["auth"], &["web1:9100"]).await;
    let c = Arc::new({
        let mut c = cfg(dir, &server.uri(), budget);
        c.alerts.rules = vec![];
        c.alerts.default_for = Dur::from_secs(0);
        c.ratio_slos = vec![auth_ratio_slo()];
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

fn ratio_view(cache: &cache::Cache) -> Option<cache::RatioSloView> {
    cache
        .get()
        .entities
        .iter()
        .find(|e| e.entity.name == "auth")
        .and_then(|e| e.ratio_slos.iter().find(|v| v.id == "auth.availability"))
        .cloned()
}

fn assert_close(got: Option<f64>, want: f64, what: &str) {
    let g = got.unwrap_or_else(|| panic!("{what} is None"));
    assert!((g - want).abs() < 1e-6, "{what}: {g}, want {want}");
}

/// 8 % errors everywhere (burn 16 at 0.995): the card reads bad, with the
/// budget window's 60 % left, gone in 0.6 × 30 d / 16 = 27 h, and the 1 h
/// bad-request count 0.08 × 10 r/s × 3600 = 2880.
#[tokio::test]
async fn card_view_on_a_fast_burn() {
    let dir = tmp::TmpDir::new("ratio-card-fast");
    let server = MockServer::start().await;
    mount_ratio(&server, |_| Some(0.08), Some(10.0), Some(0.002), 5, None).await;
    let (poller, _db, cache) = ratio_world(dir.path(), &server, 64).await;
    poller.pass().await.unwrap();
    let v = ratio_view(&cache).expect("the card view on the entity's snapshot");
    assert_eq!(v.objective, "99.5% of requests succeed over 30 days");
    assert_eq!(v.tone, "bad");
    assert_close(v.budget_left, 0.6, "budget_left");
    assert_close(v.exhausted_in, 97_200.0, "exhausted_in");
    assert_close(v.bad_1h, 2_880.0, "bad_1h");
}

/// Every window readable and below its thresholds: good, budget left
/// 1 − 0.8 = 0.2; the 1 h burn is 0.8 (≤ 1), so no exhaustion.
#[tokio::test]
async fn card_view_good_when_it_clears() {
    let dir = tmp::TmpDir::new("ratio-card-good");
    let server = MockServer::start().await;
    mount_ratio(&server, |_| Some(0.004), Some(10.0), Some(0.004), 5, None).await;
    let (poller, _db, cache) = ratio_world(dir.path(), &server, 64).await;
    poller.pass().await.unwrap();
    let v = ratio_view(&cache).expect("the card view");
    assert_eq!(v.tone, "good");
    assert_close(v.budget_left, 0.2, "budget_left");
    assert_eq!(v.exhausted_in, None);
    assert_close(v.bad_1h, 144.0, "bad_1h");
}

/// Only the 5 m window unreadable: the rule's gap makes the tone neutral
/// (never "good"), while the budget window and the 1 h readings still
/// show their numbers.
#[tokio::test]
async fn card_view_neutral_on_a_data_gap() {
    let dir = tmp::TmpDir::new("ratio-card-gap");
    let server = MockServer::start().await;
    mount_ratio(
        &server,
        |w| (w != "5m").then_some(0.001),
        Some(10.0),
        Some(0.002),
        5,
        None,
    )
    .await;
    let (poller, _db, cache) = ratio_world(dir.path(), &server, 64).await;
    poller.pass().await.unwrap();
    let v = ratio_view(&cache).expect("the card view");
    assert_eq!(v.tone, "");
    assert_close(v.budget_left, 0.6, "budget_left");
    assert_eq!(v.exhausted_in, None);
    assert_close(v.bad_1h, 36.0, "bad_1h");
}

/// Every window clears but the 1 h total is unreadable: the rule holds, so
/// the card is neutral, not good, and the bad-request count is unknown.
#[tokio::test]
async fn card_view_neutral_without_the_1h_total() {
    let dir = tmp::TmpDir::new("ratio-card-no-total");
    let server = MockServer::start().await;
    mount_ratio(&server, |_| Some(0.004), None, Some(0.004), 5, None).await;
    let (poller, _db, cache) = ratio_world(dir.path(), &server, 64).await;
    poller.pass().await.unwrap();
    let v = ratio_view(&cache).expect("the card view");
    assert_eq!(v.tone, "");
    assert_eq!(v.bad_1h, None);
}

/// No pair breaches, but the 1 h burn is 1.2 (above 1): the budget,
/// 60 % left, runs out in 0.6 × 30 d / 1.2 = 15 days — reported while
/// the tone is still good.
#[tokio::test]
async fn card_view_exhaustion_while_still_good() {
    let dir = tmp::TmpDir::new("ratio-card-exhaust");
    let server = MockServer::start().await;
    mount_ratio(
        &server,
        |w| if w == "1h" { Some(0.006) } else { Some(0.001) },
        Some(10.0),
        Some(0.002),
        5,
        None,
    )
    .await;
    let (poller, _db, cache) = ratio_world(dir.path(), &server, 64).await;
    poller.pass().await.unwrap();
    let v = ratio_view(&cache).expect("the card view");
    assert_eq!(v.tone, "good");
    assert_close(v.budget_left, 0.6, "budget_left");
    assert_close(v.exhausted_in, 1_296_000.0, "exhausted_in");
    assert_close(v.bad_1h, 216.0, "bad_1h");
}

/// The query budget spent: the view keeps the id and the objective, the
/// tone is neutral and every number is None — a skip is not a reading.
#[tokio::test]
async fn card_view_on_a_budget_skip() {
    let dir = tmp::TmpDir::new("ratio-card-skip");
    let server = MockServer::start().await;
    let (poller, _db, cache) = ratio_world(dir.path(), &server, 5).await;
    poller.pass().await.unwrap();
    let v = ratio_view(&cache).expect("the card view");
    assert_eq!(v.id, "auth.availability");
    assert_eq!(v.objective, "99.5% of requests succeed over 30 days");
    assert_eq!(v.tone, "");
    assert_eq!(v.budget_left, None);
    assert_eq!(v.exhausted_in, None);
    assert_eq!(v.bad_1h, None);
}

// --- page side (harness: tests/web_test.rs) -------------------------------

fn page_harness() -> (axum::Router, Arc<cache::Cache>, tmp::TmpDir) {
    let dir = tmp::TmpDir::new("ratio-card-page");
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let cache = Arc::new(cache::Cache::new());
    let pushover = Arc::new(pushover::Pushover::new(
        Arc::new(config::Config::default()),
        Arc::clone(&db),
    ));
    let app = AppState::new(
        Arc::new(config::Config::default()),
        Arc::clone(&db),
        Arc::clone(&cache),
        pushover,
    )
    .app();
    (app, cache, dir)
}

fn publish_ratio_entity(
    cache: &cache::Cache,
    ratio: cache::RatioSloView,
    panels: Vec<cache::Panel>,
) {
    let snap = cache::Snapshot {
        generated_at: NOW,
        entities: vec![cache::EntitySnapshot {
            entity: db::Entity {
                name: "auth".into(),
                kind: "service".into(),
                host: Some("web1".into()),
                desc: "".into(),
                first_seen: 0,
                last_seen: NOW,
                status: "ok".into(),
            },
            panels,
            track: vec![],
            stale: false,
            produced_at: None,
            schedule: None,
            slos: vec![],
            ratio_slos: vec![ratio],
            units: None,
            jobs: vec![],
        }],
        backends: vec![cache::BackendHealth {
            name: "metrics".into(),
            url: "http://127.0.0.1:9090".into(),
            status: cache::BackendStatus::Ok,
            sample_age_secs: Some(3),
            last_check: NOW,
            error: None,
        }],
        ..Default::default()
    };
    cache.publish(snap);
}

async fn get_entity_page(app: &axum::Router) -> (axum::http::StatusCode, String) {
    let req = Request::builder()
        .uri("/entity/auth")
        .header("host", "localhost")
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

fn panels() -> Vec<cache::Panel> {
    vec![cache::Panel {
        left_out: false,
        id: "svc.err".into(),
        title: "error rate".into(),
        unit: "%".into(),
        current: Some(0.5),
        tone: "".into(),
        series: cache::PanelSeries {
            points: vec![
                cache::Sample { ts: 1.0, v: 1.0 },
                cache::Sample { ts: 2.0, v: 0.5 },
            ],
            threshold: Some(1.0),
            threshold_label: Some("objective".into()),
            deploys: vec![],
            ghost: vec![],
            lines: vec![],
        },
    }]
}

/// The fast-burn view renders as one line of the card's SLO list: the
/// objective, 62 % left gone in 27 h, 2880 bad requests last hour, bad.
#[tokio::test]
async fn page_line_on_a_fast_burn() {
    let (app, cache, _dir) = page_harness();
    publish_ratio_entity(
        &cache,
        cache::RatioSloView {
            id: "auth.availability".into(),
            objective: "99.5% of requests succeed over 30 days".into(),
            tone: "bad".into(),
            budget_left: Some(0.62),
            exhausted_in: Some(97_200.0),
            bad_1h: Some(2_880.4),
        },
        panels(),
    );
    let (status, body) = get_entity_page(&app).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    let start = body
        .find("<div class=\"slo bad\">")
        .expect("the ratio SLO line, bad:");
    let line = &body[start..body[start..].find("</div>").unwrap() + start + 6];
    assert!(
        line.contains("99.5% of requests succeed over 30 days"),
        "objective: {line}"
    );
    assert!(
        line.contains("62% of the budget left, gone in 27 h"),
        "count: {line}"
    );
    assert!(
        line.contains("2880 bad requests in the last hour"),
        "budget: {line}"
    );
}

/// Every number unreadable: the line says so in a sentence, neutral tone.
#[tokio::test]
async fn page_line_on_a_data_gap() {
    let (app, cache, _dir) = page_harness();
    publish_ratio_entity(
        &cache,
        cache::RatioSloView {
            id: "auth.availability".into(),
            objective: "99.5% of requests succeed over 30 days".into(),
            tone: String::new(),
            budget_left: None,
            exhausted_in: None,
            bad_1h: None,
        },
        panels(),
    );
    let (status, body) = get_entity_page(&app).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    let start = body
        .find("99.5% of requests succeed over 30 days")
        .expect("the ratio SLO line");
    let line = &body[start..body[start..].find("</div>").unwrap() + start + 6];
    assert!(line.contains("budget not readable"), "{line}");
    assert!(line.contains("bad requests not readable"), "{line}");
    assert!(!line.contains("slo bad"), "a gap is never bad: {line}");
    assert!(!line.contains("slo good"), "a gap is never good: {line}");
}

/// Overspent: 12 % over budget, and one bad request in the singular.
#[tokio::test]
async fn page_line_when_over_budget() {
    let (app, cache, _dir) = page_harness();
    publish_ratio_entity(
        &cache,
        cache::RatioSloView {
            id: "auth.availability".into(),
            objective: "99.5% of requests succeed over 30 days".into(),
            tone: "bad".into(),
            budget_left: Some(-0.123),
            exhausted_in: None,
            bad_1h: Some(1.0),
        },
        panels(),
    );
    let (status, body) = get_entity_page(&app).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    let start = body.find("99.5% of requests succeed over 30 days").unwrap();
    let line = &body[start..body[start..].find("</div>").unwrap() + start + 6];
    assert!(line.contains("over budget by 12%"), "{line}");
    assert!(line.contains("1 bad request in the last hour"), "{line}");
}
