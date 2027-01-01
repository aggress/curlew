// Review fixes: a host with several `up` rows is down when any
// row is down; the Units card holds through a timer gap like the rule does;
// a service with no host reads the fleet-wide maps like the card does.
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

use config::{Config, Dur};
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
    tmp::TmpDir::new(&format!("gapfix-{}", tag))
}

const TRIGGER_Q: &str =
    "node_systemd_timer_last_trigger_seconds{name=~`mi-backup\\.timer`} or node_boot_time_seconds";

fn units() -> config::UnitsConfig {
    config::UnitsConfig {
        r#match: vec!["mi-*".into()],
        expect: std::iter::once(("mi-backup.timer".to_string(), Dur::from_secs(86_400))).collect(),
        alert: true,
    }
}

/// One service (shop) that declares its units; hosts come from
/// `instances`. Discovery reads /api/v1/series.
async fn units_world(
    dir: &std::path::Path,
    server: &MockServer,
    services: Vec<serde_json::Value>,
    instances: &[&str],
) -> (poller::Poller, Arc<Db>, Arc<cache::Cache>) {
    let host_sets: Vec<serde_json::Value> = instances
        .iter()
        .map(|i| serde_json::json!({"__name__": "up", "job": "node", "instance": i}))
        .collect();
    let svc = services.clone();
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{service=~\".+\"}"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"status": "success", "data": svc})),
        )
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{job=\"node\"}"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"status": "success", "data": host_sets})),
        )
        .mount(server)
        .await;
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
            units: Some(units()),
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

/// One instant query's rows, each `(instance, name, value)`.
async fn mount_rows(server: &MockServer, query: &str, rows: &[(&str, &str, f64)], priority: u8) {
    let now = chrono::Utc::now().timestamp();
    let rows: Vec<serde_json::Value> = rows
        .iter()
        .map(|(i, n, v)| {
            let mut m = serde_json::json!({ "job": "node", "instance": i });
            if !n.is_empty() {
                m["name"] = serde_json::json!(n);
                if query.contains("failed") {
                    m["state"] = serde_json::json!("failed");
                }
            }
            serde_json::json!({ "metric": m, "value": [now, v.to_string()] })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", query))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": rows }
        })))
        .with_priority(priority)
        .mount(server)
        .await;
}

fn units_state(db: &Db) -> Option<(String, String)> {
    db.load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == "curlew.units.shop")
        .map(|s| (s.state, s.summary))
}

fn units_card(cache: &cache::Cache) -> Option<cache::UnitsView> {
    cache
        .get()
        .entities
        .iter()
        .find(|e| e.entity.name == "shop")
        .and_then(|e| e.units.clone())
}

/// A host with two `up` rows — the down one first, the up one last — is
/// down: the minimum of the rows decides, so the missing expected timer is
/// a gap and the rule holds.
#[tokio::test]
async fn host_up_reads_a_host_down_when_any_row_is_down() {
    let dir = tmp_dir("min");
    let server = MockServer::start().await;
    mount_rows(
        &server,
        "up{job=~`node`}",
        &[("web1:9100", "", 0.0), ("web1:9101", "", 1.0)],
        1,
    )
    .await;
    mount_rows(
        &server,
        "node_systemd_unit_state{state=\"failed\"} == 1",
        &[],
        5,
    )
    .await;
    mount_rows(&server, TRIGGER_Q, &[], 5).await;
    let (poller, db, _cache) = units_world(
        dir.path(),
        &server,
        vec![serde_json::json!({
            "__name__": "http_server_request_duration_seconds_count",
            "service": "shop",
            "instance": "web1:9100"
        })],
        &["web1:9100", "web1:9101"],
    )
    .await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(
        units_state(&db),
        None,
        "a host down on any of its rows is not scraped: a gap"
    );
}

/// web1 is not scraped and the expected timer has no trigger: the Units card
/// is a gap (None), never a list of problems and never "all running".
#[tokio::test]
async fn units_card_is_a_gap_while_the_host_is_not_scraped() {
    let dir = tmp_dir("card");
    let server = MockServer::start().await;
    mount_rows(&server, "up{job=~`node`}", &[("web1:9100", "", 0.0)], 1).await;
    mount_rows(
        &server,
        "node_systemd_unit_state{state=\"failed\"} == 1",
        &[],
        5,
    )
    .await;
    mount_rows(&server, TRIGGER_Q, &[], 5).await;
    let (poller, _db, cache) = units_world(
        dir.path(),
        &server,
        vec![serde_json::json!({
            "__name__": "http_server_request_duration_seconds_count",
            "service": "shop",
            "instance": "web1:9100"
        })],
        &["web1:9100"],
    )
    .await;
    poller.pass().await.unwrap();
    assert_eq!(
        units_card(&cache),
        None,
        "the card holds the same gap the rule holds"
    );
}

/// A service with no host (its row's host is NULL): its units rule reads
/// the fleet-wide failed-unit and trigger maps, like the card already did
/// — an overdue timer on web1 (web1 up) fires the rule and the card shows
/// the same problem.
#[tokio::test]
async fn units_rule_without_a_host_reads_the_fleet() {
    let dir = tmp_dir("nohost");
    let server = MockServer::start().await;
    let now = chrono::Utc::now().timestamp();
    mount_rows(&server, "up{job=~`node`}", &[("web1:9100", "", 1.0)], 1).await;
    mount_rows(
        &server,
        "node_systemd_unit_state{state=\"failed\"} == 1",
        &[],
        5,
    )
    .await;
    mount_rows(
        &server,
        TRIGGER_Q,
        &[("web1:9100", "mi-backup.timer", now as f64 - 26.0 * 3600.0)],
        5,
    )
    .await;
    // Discovery serves no service series: shop is a row of its own
    // with no host.
    let (poller, db, cache) = units_world(dir.path(), &server, vec![], &["web1:9100"]).await;
    db.upsert_entity("shop", "service", None, "", now).unwrap();
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert!(
        db.get_entity("shop").unwrap().unwrap().host.is_none(),
        "the test entity has no host"
    );
    let sentence = "mi-backup.timer last fired 26 h ago (expected every 24 h)";
    assert_eq!(
        units_state(&db),
        Some(("firing".into(), format!("shop: {sentence}"))),
        "the rule needs no host of its own"
    );
    let card = units_card(&cache).expect("the card shows the same problem");
    assert_eq!(card.rows, vec![sentence.to_string()], "rule and card agree");
}
