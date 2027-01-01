// doctor counts the ratio SLO's nine
// queries in the budget line and runs them once, each expecting exactly
// one sample — a bad query warns, never fails.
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
#[path = "mods/doctor.rs"]
mod doctor;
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

use config::Config;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn query_ok(rows: Vec<serde_json::Value>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(
        serde_json::json!({"status": "success", "data": {"resultType": "vector", "result": rows}}),
    )
}

fn series_ok(data: Vec<serde_json::Value>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "success", "data": data}))
}

/// The same world as tests/doctor_test.rs's mount(): 1 freshness probe +
/// 3 host-change fixed queries, the scorer service, host web1.
async fn mount(server: &MockServer) {
    let probe = poller::FRESHNESS_PROBE.to_string();
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "vector(1)"))
        .respond_with(query_ok(vec![
            serde_json::json!({"metric": {}, "value": [0, "1"]}),
        ]))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", &probe))
        .respond_with(query_ok(vec![
            serde_json::json!({"metric": {}, "value": [0, "45.0"]}),
        ]))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "node_uname_info{instance=~\"10.0.0.4:[0-9]+\"}",
        ))
        .respond_with(query_ok(vec![serde_json::json!({"metric": {"instance": "10.0.0.4:9100", "nodename": "web1"}, "value": [0, "1"]})]))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(query_ok(vec![
            serde_json::json!({"metric": {"instance": "10.0.0.4:9100"}, "value": [0, "1"]}),
        ]))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{service=~\".+\"}"))
        .respond_with(series_ok(vec![serde_json::json!({"__name__": "http_server_request_duration_seconds_count", "service": "scorer", "instance": "10.0.0.4:8080"})]))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{job=\"node\"}"))
        .respond_with(series_ok(vec![
            serde_json::json!({"__name__": "up", "job": "node", "instance": "10.0.0.4:9100"}),
            serde_json::json!({"__name__": "up", "job": "node", "instance": "web1:9100"}),
        ]))
        .mount(server)
        .await;
}

fn ratio_slo() -> config::RatioSloConfig {
    config::RatioSloConfig {
        id: "scorer.availability".into(),
        entity: "scorer".into(),
        objective: "99.5% of requests succeed over 30 days".into(),
        target: 0.995,
        window_days: 30,
        errors: "sum(rate(e{service=\"{entity}\"}[{window}]))".into(),
        total: "sum(rate(t{service=\"{entity}\"}[{window}]))".into(),
        severity: config::Severity::Warn,
    }
}

/// The query doctor (and the poller) sends for one window.
fn ratio_q(w: &str) -> String {
    format!("(sum(rate(e{{service=\"scorer\"}}[{w}]))) / (sum(rate(t{{service=\"scorer\"}}[{w}])))")
}

/// One ratio SLO query answered with the given rows. Mount before
/// mount() so it wins over the catch-all.
async fn mount_ratio_query(server: &MockServer, query: &str, rows: Vec<serde_json::Value>) {
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", query))
        .respond_with(query_ok(rows))
        .mount(server)
        .await;
}

async fn world(_tag: &str) -> (MockServer, Config) {
    let server = MockServer::start().await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    cfg.ratio_slos = vec![ratio_slo()];
    (server, cfg)
}

fn sample(metric: &str) -> serde_json::Value {
    serde_json::json!({"metric": { "service": metric }, "value": [0, "1"]})
}

/// No rules and one ratio SLO: 4 fixed + 9 = 13 of the default cap of 64,
/// and all nine queries answering one sample passes as one line.
#[tokio::test]
async fn budget_counts_the_nine_queries_and_all_nine_pass() {
    let (server, cfg) = world("budget").await;
    mount(&server).await;
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(report.ok(), "{out}");
    assert!(
        out.contains("query budget: rules need 13 of 64 queries per pass"),
        "{out}"
    );
    assert!(
        out.contains("ratio SLO scorer.availability: its 9 queries each return one sample"),
        "{out}"
    );
}

/// The same nine queries, answered explicitly one sample each, pass with
/// no other line for the SLO.
#[tokio::test]
async fn nine_queries_each_one_sample_passes() {
    let (server, cfg) = world("pass").await;
    for w in ["5m", "30m", "1h", "2h", "6h", "1d", "3d"] {
        mount_ratio_query(&server, &ratio_q(w), vec![sample("scorer")]).await;
    }
    mount_ratio_query(
        &server,
        "sum(rate(t{service=\"scorer\"}[1h]))",
        vec![sample("scorer")],
    )
    .await;
    mount_ratio_query(&server, &ratio_q("30d"), vec![sample("scorer")]).await;
    mount(&server).await;
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(
        out.contains("ratio SLO scorer.availability: its 9 queries each return one sample"),
        "{out}"
    );
    assert!(!out.contains("returns no sample"), "{out}");
    assert!(!out.contains("wrap it in sum()"), "{out}");
}

/// Each kind of bad query is its own warn, and warns never fail the
/// pre-check: no sample, several samples, and a failed query.
#[tokio::test]
async fn each_bad_query_is_a_warn_never_a_fail() {
    let (server, cfg) = world("bad").await;
    mount_ratio_query(&server, &ratio_q("6h"), vec![]).await;
    mount_ratio_query(
        &server,
        "sum(rate(t{service=\"scorer\"}[1h]))",
        vec![sample("scorer"), sample("scorer")],
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", ratio_q("30d")))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    mount(&server).await;
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(report.ok(), "warns never fail the pre-check:\n{out}");
    assert!(
        out.contains("warn: ratio SLO scorer.availability: the 6h window returns no sample"),
        "{out}"
    );
    assert!(
        out.contains(
            "warn: ratio SLO scorer.availability: the 1h total returns 2 samples; wrap it in sum()"
        ),
        "{out}"
    );
    assert!(
        out.contains("warn: ratio SLO scorer.availability: the 30d budget window query failed"),
        "{out}"
    );
    assert!(
        !out.contains("its 9 queries each return one sample"),
        "{out}"
    );
}

/// A failed window and a failed budget window warn per window; the line
/// still names the SLO's id.
#[tokio::test]
async fn failed_windows_warn_per_window() {
    let (server, cfg) = world("failwin").await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", ratio_q("5m")))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    mount(&server).await;
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(
        out.contains("warn: ratio SLO scorer.availability: the 5m window query failed"),
        "{out}"
    );
    assert!(report.ok(), "{out}");
}
