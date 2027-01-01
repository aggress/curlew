// the units and job rules hold through a
// host's scrape gap, and find a service's timers and failed units on every host.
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

fn units_state(db: &Db, service: &str) -> Option<(String, String)> {
    db.load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == format!("curlew.units.{service}"))
        .map(|s| (s.state, s.summary))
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

/// the expected timers' rows are absent because web1 is not being
/// scraped (`up` 0, or no `up` row at all): a gap, so the rule is held,
/// not fired as "has not fired".
#[tokio::test]
async fn units_rule_holds_while_the_host_is_not_scraped() {
    for (tag, up) in [("r191-up0", Some(0.0)), ("r191-noup", None)] {
        let dir = tmp_dir(tag);
        let server = MockServer::start().await;
        mount_failed_units(&server, &[]).await;
        mount_timer_triggers(
            &server,
            "node_systemd_timer_last_trigger_seconds{name=~`mi-backup\\.timer`} or node_boot_time_seconds",
            &[],
        )
        .await;
        mount_host_up(&server, up, 1).await;
        let units = config::UnitsConfig {
            r#match: vec!["mi-*".into()],
            expect: std::iter::once(("mi-backup.timer".to_string(), Dur::from_secs(86_400)))
                .collect(),
            alert: true,
        };
        let (poller, db, _cache) = units_world(dir.path(), &server, units).await;
        poller.pass().await.unwrap();
        poller.pass().await.unwrap();
        assert_eq!(
            units_state(&db, "shop"),
            None,
            "{tag}: a gap never opens the rule"
        );
    }
}

/// with web1 scraped (`up` 1), a missing expected timer is real:
/// it was never installed or never fired.
#[tokio::test]
async fn units_rule_fires_for_a_missing_timer_while_the_host_is_up() {
    let dir = tmp_dir("r191-missing");
    let server = MockServer::start().await;
    mount_failed_units(&server, &[]).await;
    mount_timer_triggers(
        &server,
        "node_systemd_timer_last_trigger_seconds{name=~`mi-backup\\.timer`} or node_boot_time_seconds",
        &[],
    )
    .await;
    let units = config::UnitsConfig {
        r#match: vec!["mi-*".into()],
        expect: std::iter::once(("mi-backup.timer".to_string(), Dur::from_secs(86_400))).collect(),
        alert: true,
    };
    let (poller, db, _cache) = units_world(dir.path(), &server, units).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(
        units_state(&db, "shop"),
        Some((
            "firing".into(),
            "shop: mi-backup.timer has not fired".into()
        ))
    );
}

/// Critique 7 Nov: systemd reports a never-fired timer's last trigger as
/// 0; the sentence says it has not fired, never "last fired 20763 d ago".
#[tokio::test]
async fn units_rule_reads_a_zero_trigger_as_not_fired() {
    let dir = tmp_dir("units-zero");
    let server = MockServer::start().await;
    mount_failed_units(&server, &[]).await;
    mount_timer_triggers(
        &server,
        "node_systemd_timer_last_trigger_seconds{name=~`mi-backup\\.timer`} or node_boot_time_seconds",
        &[("mi-backup.timer", 0)],
    )
    .await;
    let units = config::UnitsConfig {
        r#match: vec!["mi-*".into()],
        expect: std::iter::once(("mi-backup.timer".to_string(), Dur::from_secs(86_400))).collect(),
        alert: true,
    };
    let (poller, db, _cache) = units_world(dir.path(), &server, units).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(
        units_state(&db, "shop"),
        Some((
            "firing".into(),
            "shop: mi-backup.timer has not fired".into()
        ))
    );
}

/// after a boot a timer reads 0 until it first fires. While web1
/// has been up less than one interval plus grace that isn't "has not
/// fired"; once it has been up longer, it is.
#[tokio::test]
async fn units_rule_waits_for_a_timer_after_a_boot() {
    for (tag, up_for, want) in [
        ("r289-fresh", 99, None),
        (
            "r289-late",
            3 * 86_400,
            Some((
                "firing".to_string(),
                "shop: mi-backup.timer has not fired".to_string(),
            )),
        ),
    ] {
        let dir = tmp_dir(tag);
        let server = MockServer::start().await;
        mount_failed_units(&server, &[]).await;
        let now = chrono::Utc::now().timestamp();
        Mock::given(method("GET"))
            .and(path("/api/v1/query"))
            .and(query_param(
                "query",
                "node_systemd_timer_last_trigger_seconds{name=~`mi-backup\\.timer`} or node_boot_time_seconds",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "success",
                "data": { "resultType": "vector", "result": [
                    { "metric": { "__name__": "node_systemd_timer_last_trigger_seconds", "job": "node", "instance": "web1:9100", "name": "mi-backup.timer" }, "value": [now, "0"] },
                    { "metric": { "__name__": "node_boot_time_seconds", "job": "node", "instance": "web1:9100" }, "value": [now, (now - up_for).to_string()] }
                ] }
            })))
            .mount(&server)
            .await;
        let units = config::UnitsConfig {
            r#match: vec!["mi-*".into()],
            expect: std::iter::once(("mi-backup.timer".to_string(), Dur::from_secs(86_400)))
                .collect(),
            alert: true,
        };
        let (poller, db, _cache) = units_world(dir.path(), &server, units).await;
        poller.pass().await.unwrap();
        poller.pass().await.unwrap();
        assert_eq!(units_state(&db, "shop"), want, "{tag}");
    }
}

/// a firing units rule stays firing, with its sentence, through a
/// pass where web1 is not scraped and the timer rows vanish.
#[tokio::test]
async fn units_rule_firing_holds_while_the_host_is_not_scraped() {
    let dir = tmp_dir("r191-hold");
    let server = MockServer::start().await;
    mount_failed_units(&server, &[]).await;
    let now = chrono::Utc::now().timestamp();
    let q = "node_systemd_timer_last_trigger_seconds{name=~`mi-backup\\.timer`} or node_boot_time_seconds";
    // Two passes see the timer 26 h old (overdue) with web1 up; then web1
    // stops being scraped: no `up` row and no timer rows.
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", q))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [{
                "metric": { "job": "node", "instance": "web1:9100", "name": "mi-backup.timer" },
                "value": [now, (now - 26 * 3600).to_string()] }] }
        })))
        .up_to_n_times(2)
        .with_priority(1)
        .mount(&server)
        .await;
    mount_timer_triggers(&server, q, &[]).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "up{job=~`node`}"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [{ "metric": { "job": "node", "instance": "web1:9100" }, "value": [now, "1"] }] }
        })))
        .up_to_n_times(2)
        .with_priority(1)
        .mount(&server)
        .await;
    mount_host_up(&server, None, 2).await;
    let units = config::UnitsConfig {
        r#match: vec!["mi-*".into()],
        expect: std::iter::once(("mi-backup.timer".to_string(), Dur::from_secs(86_400))).collect(),
        alert: true,
    };
    let (poller, db, _cache) = units_world(dir.path(), &server, units).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    let firing = units_state(&db, "shop").expect("the rule fired");
    assert_eq!(firing.0, "firing");
    poller.pass().await.unwrap();
    assert_eq!(
        units_state(&db, "shop"),
        Some(firing),
        "a gap never clears or rewrites it"
    );
}

/// last_success answers no sample because web1 is not being
/// scraped: a gap, so the rule is held rather than "succeeded 20751 d ago".
#[tokio::test]
async fn job_rule_holds_while_the_host_is_not_scraped() {
    for (tag, up) in [("r191-job-up0", Some(0.0)), ("r191-job-noup", None)] {
        let dir = tmp_dir(tag);
        let server = MockServer::start().await;
        mount_job_expr_rows(
            &server,
            "mi_mirror_last_success_timestamp_seconds{service=\"shop\"}",
        )
        .await;
        mount_host_up(&server, up, 1).await;
        let (poller, db, _cache) = jobs_world(dir.path(), &server, vec![backup_job("")]).await;
        poller.pass().await.unwrap();
        poller.pass().await.unwrap();
        assert_eq!(
            job_state(&db, "shop"),
            None,
            "{tag}: a gap never opens the rule"
        );
    }
}

/// with web1 scraped, no last_success sample still means the job
/// never succeeded, so it reads overdue.
#[tokio::test]
async fn job_rule_fires_for_a_job_that_never_succeeded_while_the_host_is_up() {
    let dir = tmp_dir("r191-job-never");
    let server = MockServer::start().await;
    mount_job_expr_rows(
        &server,
        "mi_mirror_last_success_timestamp_seconds{service=\"shop\"}",
    )
    .await;
    let (poller, db, _cache) = jobs_world(dir.path(), &server, vec![backup_job("")]).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    assert_eq!(job_state(&db, "shop").map(|s| s.0), Some("firing".into()));
}

/// An instant query answering no rows.
async fn mount_job_expr_rows(server: &MockServer, expr: &str) {
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", expr))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [] }
        })))
        .mount(server)
        .await;
}

/// rows of one instant query, each `(instance, name, value)`.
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

/// shop's series are on web1, but it also runs on build1.
/// Both hosts are up; the failed-unit query answers `failed` and the
/// trigger query for mi-backup.timer answers `timers`.
async fn two_host_units(
    tag: &str,
    failed: &[(&str, &str, f64)],
    timers: &[(&str, &str, f64)],
) -> Option<(String, String)> {
    units_state(&two_host_world(tag, failed, timers).await.0, "shop")
}

async fn two_host_world(
    tag: &str,
    failed: &[(&str, &str, f64)],
    timers: &[(&str, &str, f64)],
) -> (Arc<Db>, Arc<cache::Cache>) {
    let dir = tmp_dir(tag);
    let server = MockServer::start().await;
    mount_rows(
        &server,
        "up{job=~`node`}",
        &[("web1:9100", "", 1.0), ("build1:9100", "", 1.0)],
        1,
    )
    .await;
    mount_rows(
        &server,
        "node_systemd_unit_state{state=\"failed\"} == 1",
        failed,
        5,
    )
    .await;
    mount_rows(
        &server,
        "node_systemd_timer_last_trigger_seconds{name=~`mi-backup\\.timer`} or node_boot_time_seconds",
        timers,
        5,
    )
    .await;
    let units = config::UnitsConfig {
        r#match: vec!["mi-*".into()],
        expect: std::iter::once(("mi-backup.timer".to_string(), Dur::from_secs(86_400))).collect(),
        alert: true,
    };
    let (poller, db, cache) =
        units_world_on(dir.path(), &server, units, &["web1:9100", "build1:9100"]).await;
    poller.pass().await.unwrap();
    poller.pass().await.unwrap();
    (db, cache)
}

/// an expected timer is looked up on whichever host exports it,
/// not only on the service's own host.
#[tokio::test]
async fn units_rule_finds_a_timer_on_another_host() {
    let now = chrono::Utc::now().timestamp() as f64;
    let on_time = two_host_units(
        "r193-other",
        &[],
        &[("build1:9100", "mi-backup.timer", now - 3600.0)],
    )
    .await;
    assert_eq!(on_time, None, "on time on build1: no state");
    let overdue = two_host_units(
        "r193-other-late",
        &[],
        &[("build1:9100", "mi-backup.timer", now - 26.0 * 3600.0)],
    )
    .await;
    assert_eq!(
        overdue,
        Some((
            "firing".into(),
            "shop: mi-backup.timer last fired 26 h ago (expected every 24 h)".into()
        ))
    );
}

/// a timer exported by two hosts (a moved service whose old copy
/// is disabled but still listed) is judged by its newest trigger.
#[tokio::test]
async fn units_rule_reads_the_newest_trigger_across_hosts() {
    let now = chrono::Utc::now().timestamp() as f64;
    let st = two_host_units(
        "r193-newest",
        &[],
        &[
            ("web1:9100", "mi-backup.timer", now - 26.0 * 3600.0),
            ("build1:9100", "mi-backup.timer", now - 3600.0),
        ],
    )
    .await;
    assert_eq!(st, None, "the newest trigger is 1 h old");
}

/// a matched unit that failed on another host is the service's;
/// the line names that host.
#[tokio::test]
async fn units_rule_names_a_failed_unit_on_another_host() {
    let now = chrono::Utc::now().timestamp() as f64;
    let st = two_host_units(
        "r193-failed",
        &[("build1:9100", "mi-publish-site.service", 1.0)],
        &[("web1:9100", "mi-backup.timer", now - 3600.0)],
    )
    .await;
    assert_eq!(
        st,
        Some((
            "firing".into(),
            "shop: mi-publish-site.service failed on build1".into()
        ))
    );
}

/// the same unit failed on both hosts is two problems, and only the
/// one away from the service's host (web1) names its host.
#[tokio::test]
async fn units_rule_names_the_host_of_each_failed_copy() {
    let now = chrono::Utc::now().timestamp() as f64;
    let st = two_host_units(
        "r231-both",
        &[
            ("build1:9100", "mi-tests.service", 1.0),
            ("web1:9100", "mi-tests.service", 1.0),
        ],
        &[("web1:9100", "mi-backup.timer", now - 3600.0)],
    )
    .await;
    assert_eq!(
        st,
        Some((
            "firing".into(),
            "shop: mi-tests.service failed; mi-tests.service failed on build1".into()
        ))
    );
}

/// the Units card counts a unit once per host it failed on, and its
/// row names a host that isn't the service's.
#[tokio::test]
async fn units_card_counts_each_host_a_unit_failed_on() {
    let now = chrono::Utc::now().timestamp() as f64;
    let (_db, cache) = two_host_world(
        "r231-card",
        &[
            ("build1:9100", "mi-tests.service", 1.0),
            ("web1:9100", "mi-tests.service", 1.0),
        ],
        &[("web1:9100", "mi-backup.timer", now - 3600.0)],
    )
    .await;
    let card = cache
        .get()
        .entities
        .iter()
        .find(|e| e.entity.name == "shop")
        .and_then(|e| e.units.clone())
        .expect("the Units card");
    assert_eq!(card.status, "2 failed", "{card:?}");
    assert_eq!(
        card.rows,
        vec![
            "mi-tests.service failed",
            "mi-tests.service failed on build1"
        ],
        "{card:?}"
    );
}
