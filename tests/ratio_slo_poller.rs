// part 2 (given tests for Pi): ratio SLOs evaluated by the poller from
// multiwindow burn rates (docs/SLO_RATIO.md §3), against a wiremock Prometheus.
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
#[allow(dead_code)]
mod tmp;

use std::sync::Arc;

use config::{Config, Dur, Severity};
use db::Db;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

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

fn tmp_dir(tag: &str) -> tmp::TmpDir {
    tmp::TmpDir::new(&format!("poller-{}", tag))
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

/// The ratio SLO under test: 99.5 % over 30 days for auth.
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

/// The query Curlew sends for one window: errors over total, rendered.
fn ratio_q(w: &str) -> String {
    format!("(sum(rate(e{{service=\"auth\"}}[{w}]))) / (sum(rate(t{{service=\"auth\"}}[{w}])))")
}

const RATIO_WINDOWS: [&str; 7] = ["5m", "30m", "1h", "2h", "6h", "1d", "3d"];

/// One instant query answering one sample `v`, or a 500 for `None`.
async fn mount_scalar(
    server: &MockServer,
    query: &str,
    v: Option<f64>,
    priority: u8,
    times: Option<u64>,
) {
    let now = chrono::Utc::now().timestamp();
    let resp = match v {
        Some(v) => ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [{ "metric": { "service": "auth" }, "value": [now, v.to_string()] }] }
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

/// Every window at `ratio(w)`, the 1 h total at `total_1h` requests/s and
/// the 30 d budget window at `budget`.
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

async fn ratio_world(dir: &std::path::Path, server: &MockServer) -> (poller::Poller, Arc<Db>) {
    mount_discovery_async(server, &["auth"], &["web1:9100"]).await;
    let c = Arc::new({
        let mut c = cfg(dir, &server.uri(), 64);
        c.alerts.rules = vec![];
        c.alerts.default_for = Dur::from_secs(0);
        c.ratio_slos = vec![auth_ratio_slo()];
        c.add_service_rules();
        c
    });
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let disc = Arc::new(discover::Discovery::new(&c, Arc::clone(&db)));
    let pover = Arc::new(pushover::Pushover::new(Arc::clone(&c), Arc::clone(&db)));
    (
        poller::Poller::new(
            Arc::clone(&c),
            Arc::clone(&db),
            disc,
            Arc::new(cache::Cache::new()),
            pover,
        ),
        db,
    )
}

fn ratio_state(db: &Db) -> Option<(String, String, String)> {
    db.load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == "curlew.slo.auth.availability")
        .map(|s| (s.state, s.summary, s.entity))
}

const FAST_BURN: &str =
    "auth is burning its error budget 16× too fast (1 h and 5 m); at this rate it runs out in 27 h";

/// 8 % errors everywhere (burn 16 at 0.995) breaches the fastest pair; the
/// 30 d budget ratio 0.002 leaves 60 %, gone in 0.6 × 30 d / 16 = 27 h.
#[tokio::test]
async fn ratio_slo_fires_on_a_fast_burn_with_a_sentence() {
    let dir = tmp_dir("r024-fast");
    let server = MockServer::start().await;
    mount_ratio(&server, |_| Some(0.08), Some(10.0), Some(0.002), 5, None).await;
    let (poller, db) = ratio_world(dir.path(), &server).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(
        ratio_state(&db),
        Some(("firing".into(), FAST_BURN.into(), "auth".into()))
    );
}

/// The fake backend's steady 0.4 % (burn 0.8) never opens the rule.
#[tokio::test]
async fn ratio_slo_quiet_at_a_steady_burn() {
    let dir = tmp_dir("r024-steady");
    let server = MockServer::start().await;
    mount_ratio(&server, |_| Some(0.004), Some(10.0), Some(0.004), 5, None).await;
    let (poller, db) = ratio_world(dir.path(), &server).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(ratio_state(&db), None);
}

/// The invariant's ratio-SLO sibling: firing, then the 5 m window fails
/// while the rest recover: no readable pair breaches, but a window is
/// missing, so the alert holds, sentence and all.
#[tokio::test]
async fn ratio_slo_firing_holds_through_a_data_gap() {
    let dir = tmp_dir("r024-gap");
    let server = MockServer::start().await;
    mount_ratio(&server, |_| Some(0.08), Some(10.0), Some(0.002), 1, Some(2)).await;
    mount_ratio(
        &server,
        |w| (w != "5m").then_some(0.001),
        Some(10.0),
        Some(0.002),
        5,
        None,
    )
    .await;
    let (poller, db) = ratio_world(dir.path(), &server).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    let firing = ratio_state(&db).expect("the rule fired");
    assert_eq!(firing.1, FAST_BURN);
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(ratio_state(&db), Some(firing), "a gap never clears it");
}

/// Every window readable and below its threshold resolves it.
#[tokio::test]
async fn ratio_slo_resolves_when_every_window_recovers() {
    let dir = tmp_dir("r024-recover");
    let server = MockServer::start().await;
    mount_ratio(&server, |_| Some(0.08), Some(10.0), Some(0.002), 1, Some(2)).await;
    mount_ratio(&server, |_| Some(0.001), Some(10.0), Some(0.002), 5, None).await;
    let (poller, db) = ratio_world(dir.path(), &server).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(ratio_state(&db).map(|s| s.0), Some("firing".into()));
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_ne!(ratio_state(&db).map(|s| s.0), Some("firing".into()));
}

/// 0.001 requests/s over the last hour is 3.6 requests, under
/// `min_samples` (20): too few to open the rule, however bad the ratio.
#[tokio::test]
async fn ratio_slo_does_not_open_below_min_samples() {
    let dir = tmp_dir("r024-samples");
    let server = MockServer::start().await;
    mount_ratio(&server, |_| Some(0.08), Some(0.001), Some(0.002), 5, None).await;
    let (poller, db) = ratio_world(dir.path(), &server).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(ratio_state(&db), None);
}

/// The budget window failing drops only the sentence's "runs out" clause.
#[tokio::test]
async fn ratio_slo_sentence_without_the_budget_when_it_is_unreadable() {
    let dir = tmp_dir("r024-nobudget");
    let server = MockServer::start().await;
    mount_ratio(&server, |_| Some(0.08), Some(10.0), None, 5, None).await;
    let (poller, db) = ratio_world(dir.path(), &server).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(
        ratio_state(&db).map(|s| s.1),
        Some("auth is burning its error budget 16× too fast (1 h and 5 m)".into())
    );
}
