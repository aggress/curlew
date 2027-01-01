// Integration tests for `curlew doctor` as the deploy pre-check:
// sample-age probe, host identity mapping (instance head -> short hostname
// via node_uname_info) and catalog coverage per entity.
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
#[path = "common/tmp.rs"]
mod tmp;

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

/// Mount the mocks doctor issues: health/freshness + node_uname_info on
/// /api/v1/query, service and host-job label sets on /api/v1/series.
async fn mount(server: &MockServer, fresh_age: f64) {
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
            serde_json::json!({"metric": {}, "value": [0, fresh_age.to_string()]}),
        ]))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "node_uname_info{instance=~\"10.0.0.4:[0-9]+\"}"))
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

async fn setup(_tag: &str) -> (MockServer, Config) {
    let server = MockServer::start().await;
    mount(&server, 45.0).await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    (server, cfg)
}

#[tokio::test]
async fn doctor_pass_reports_age_identity_and_coverage() {
    let (_server, cfg) = setup("pass").await;
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(report.ok(), "expected pass, got:\n{out}");
    assert!(out.contains("sample age 45s"), "missing sample age:\n{out}");
    // IP instance resolved through node_uname_info.
    assert!(
        out.contains("host identity: 10.0.0.4 -> web1 (node_uname_info)"),
        "{out}"
    );
    // Non-IP hostnames map as-is.
    assert!(out.contains("host identity: web1 -> web1 (as-is)"), "{out}");
    assert!(out.contains(" services: scorer"), "{out}");
    // Coverage lines per entity, host + service.
    assert!(out.contains("catalog coverage web1 (host):"), "{out}");
    assert!(out.contains("catalog coverage scorer (service):"), "{out}");
}

#[tokio::test]
async fn doctor_warns_when_panels_return_no_data() {
    let server = MockServer::start().await;
    // Health + probe only; every catalog query falls through to 404, so
    // coverage must warn, not fail.
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "vector(1)"))
        .respond_with(query_ok(vec![
            serde_json::json!({"metric": {}, "value": [0, "1"]}),
        ]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            poller::FRESHNESS_PROBE.to_string().as_str(),
        ))
        .respond_with(query_ok(vec![
            serde_json::json!({"metric": {}, "value": [0, "30"]}),
        ]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{service=~\".+\"}"))
        .respond_with(series_ok(vec![serde_json::json!({"__name__": "http_server_request_duration_seconds_count", "service": "scorer", "instance": "10.0.0.4:8080"})]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{job=\"node\"}"))
        .respond_with(series_ok(vec![]))
        .mount(&server)
        .await;

    // scorer is scraped directly (the relay-contract check would otherwise fail it).
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "count(up{job=\"scorer\"}) or count(up{service=\"scorer\"})",
        ))
        .respond_with(query_ok(vec![
            serde_json::json!({"metric": {}, "value": [0, "1"]}),
        ]))
        .mount(&server)
        .await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(report.ok(), "warnings must not fail doctor:\n{out}");
    assert!(
        out.contains("no data for"),
        "expected a coverage warning:\n{out}"
    );
    assert!(out.contains("no instances from host job node"), "{out}");
}

#[tokio::test]
async fn doctor_fails_when_backend_unreachable() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(!report.ok(), "{out}");
    assert!(out.contains("metrics backend not reachable"), "{out}");
}

// --- rule lint (ARCH §4.1 one-sample contract) --------------------

#[tokio::test]
async fn doctor_lints_rules_for_one_sample_per_entity() {
    let server = MockServer::start().await;
    // Specific rule mocks first: wiremock matches in mount order.
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "empty_rule"))
        .respond_with(query_ok(vec![]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "multi_rule"))
        .respond_with(query_ok(vec![
            serde_json::json!({"metric": {"service": "scorer", "stage": "a"}, "value": [0, "0"]}),
            serde_json::json!({"metric": {"service": "scorer", "stage": "b"}, "value": [0, "1"]}),
        ]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "good_rule"))
        .respond_with(query_ok(vec![
            serde_json::json!({"metric": {"service": "scorer"}, "value": [0, "0"]}),
        ]))
        .mount(&server)
        .await;
    mount(&server, 45.0).await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    let rule = |id: &str, expr: &str| config::Rule {
        id: id.into(),
        summary: "s".into(),
        description: "d".into(),
        expr: expr.into(),
        entity: "scorer".into(),
        severity: config::Severity::Warn,
        for_duration: None,
        samples_expr: None,
        display: None,
        silence: Default::default(),
        renotify: None,
        gap: None,
        owner: None,
        unit: None,
    };
    // the same empty result on a rule marked gap = "hold" is a warning.
    let mut held = rule("h", "empty_rule");
    held.gap = Some(config::GapPolicy::Hold);
    cfg.alerts.rules = vec![
        rule("e", "empty_rule"),
        rule("m", "multi_rule"),
        rule("g", "good_rule"),
        held,
    ];
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(!report.ok(), "{out}");
    assert!(
        out.contains("  FAIL: rule e on scorer: returned no sample"),
        "{out}"
    );
    assert!(
        out.contains("  warn: rule h on scorer: returned no sample, held by design (gap = \"hold\"); its input is absent now: empty_rule"),
        "{out}"
    );
    // several rows are reported (the worst decides), not failed.
    assert!(
        out.contains("rule m on scorer: 2 rows, the worst decides (1)"),
        "{out}"
    );
    assert!(out.contains("rule g on scorer: one sample (0)"), "{out}");
}

// --- query budget must fit the rules -------------------------------

/// A rule instance that lints clean (one sample, labelled for the service),
/// so the budget line — not the lint — is what the assertions target.
fn clean_rule(id: &str) -> config::Rule {
    config::Rule {
        id: id.into(),
        summary: "s".into(),
        description: "d".into(),
        expr: "budget_rule".into(),
        entity: "scorer".into(),
        severity: config::Severity::Warn,
        for_duration: None,
        samples_expr: None,
        display: None,
        silence: Default::default(),
        renotify: None,
        gap: None,
        owner: None,
        unit: None,
    }
}

/// Mount the one clean rule query before the catch-alls in mount().
async fn mount_clean_rule(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "budget_rule"))
        .respond_with(query_ok(vec![
            serde_json::json!({"metric": {"service": "scorer"}, "value": [0, "0"]}),
        ]))
        .mount(server)
        .await;
}

#[tokio::test]
async fn doctor_fails_when_rule_reserve_exceeds_query_budget() {
    let server = MockServer::start().await;
    mount_clean_rule(&server).await;
    mount(&server, 45.0).await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    // 70 rule instances: 70 rule queries + 4 fixed (1 freshness probe + 3
    // host change) = 74 > the default cap of 64, so the budget line
    // must fail and name the cap that fits everything (74 + 11 panels = 85:
    // 2 hosts x 4 + 1 service x 3).
    cfg.alerts.rules = (0..70).map(|i| clean_rule(&format!("r{i}"))).collect();
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(!report.ok(), "{out}");
    assert!(
        out.contains("query budget too small: rules need 74 queries per pass"),
        "{out}"
    );
    assert!(out.contains("max_queries_per_pass is 64"), "{out}");
    assert!(out.contains("at least 85"), "{out}");
}

#[tokio::test]
async fn doctor_passes_when_query_budget_fits() {
    let server = MockServer::start().await;
    mount_clean_rule(&server).await;
    mount(&server, 45.0).await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    // 5 rules: 5 + 4 fixed = 9 of 64; 9 + 11 panels = 20 <= 64, so it passes.
    cfg.alerts.rules = (0..5).map(|i| clean_rule(&format!("r{i}"))).collect();
    cfg.agents.owners.insert("r3".into(), "auth".into());
    cfg.agents.owners.insert("r4@scorer".into(), "auth".into());
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(report.ok(), "{out}");
    // each rule's owner, curlew's when nothing says otherwise.
    assert!(
        out.contains("rules owned by auth: r3, r4@scorer\n"),
        "{out}"
    );
    assert!(out.contains("rules owned by curlew: r0, r1, r2\n"), "{out}");
    assert!(
        out.contains("query budget: rules need 9 of 64 queries per pass"),
        "{out}"
    );
    assert!(out.contains("the 11 panels fit"), "{out}");
}

// a `__host__` rule's "rule@host" key is listed under its owner, and
// a "rule@entity" key that matches nothing warns rather than changing nothing
// quietly.
#[tokio::test]
async fn doctor_lists_owners_by_entity_and_warns_on_a_stray_key() {
    let server = MockServer::start().await;
    mount_clean_rule(&server).await;
    mount(&server, 45.0).await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    cfg.alerts.rules = vec![
        clean_rule("r0"),
        config::Rule {
            entity: "__host__".into(),
            ..clean_rule("h0")
        },
    ];
    cfg.agents.owners.insert("h0@build1".into(), "auth".into());
    cfg.agents.owners.insert("r0@scorerr".into(), "auth".into());
    let out = doctor::run(&cfg).await.unwrap().render();
    assert!(out.contains("rules owned by auth: h0@build1\n"), "{out}");
    assert!(out.contains("rules owned by curlew: r0, h0\n"), "{out}");
    assert!(
        out.contains(
            "warn: [agents.owners] \"r0@scorerr\" matches no rule \"r0\" on entity \"scorerr\""
        ),
        "{out}"
    );
}

// a job's last_success (and each declared optional
// expression) is counted in the budget, and checked like a panel: one
// sample ok, none or several a warn.
#[tokio::test]
async fn doctor_counts_the_job_queries_and_checks_their_shape() {
    let server = MockServer::start().await;
    // Mounted before the catch-all in mount() (wiremock prefers the
    // earliest match): two samples for the first job's last_success —
    // warn, wrap with max. The second job's last_success returns none —
    // warn. The first job's declared bytes expression is answered by the
    // catch-all (one sample).
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "job_last_success{service=\"scorer\"}"))
        .respond_with(query_ok(vec![
            serde_json::json!({"metric": {"service": "scorer"}, "value": [0, "1"]}),
            serde_json::json!({"metric": {"service": "scorer"}, "value": [0, "2"]}),
        ]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "mirror_last_success{service=\"scorer\"}",
        ))
        .respond_with(query_ok(vec![]))
        .mount(&server)
        .await;
    mount(&server, 45.0).await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    cfg.services = vec![config::ServiceConfig {
        host: None,
        name: "scorer".into(),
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
        jobs: vec![
            config::JobConfig {
                name: "backup".into(),
                every: config::Dur::from_secs(86_400),
                last_success: "job_last_success{service=\"{entity}\"}".into(),
                bytes: Some("job_bytes{service=\"{entity}\"}".into()),
                items: None,
                verified: None,
                alert: true,
            },
            config::JobConfig {
                name: "mirror".into(),
                every: config::Dur::from_secs(86_400),
                last_success: "mirror_last_success{service=\"{entity}\"}".into(),
                bytes: None,
                items: None,
                verified: None,
                alert: false,
            },
            config::JobConfig {
                name: "fresh".into(),
                every: config::Dur::from_secs(3600),
                last_success: "fresh_last_success{service=\"{entity}\"}".into(),
                bytes: None,
                items: None,
                verified: None,
                alert: false,
            },
        ],
    }];
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    // 1 freshness probe + 3 host change + 3 last_success + 1 bytes = 8 of 64.
    assert!(
        out.contains("query budget: rules need 8 of 64 queries per pass"),
        "{out}"
    );
    // Exactly one sample (the catch-all): ok. Two: warn. None: warn. A
    // warn does not fail the deploy pre-check, but the lines must be warns.
    assert!(
        out.contains("  ok: service scorer: job \"fresh\" last_success returns one sample"),
        "{out}"
    );
    assert!(
        out.contains("  warn: service scorer: job \"mirror\" last_success returned no sample"),
        "{out}"
    );
    assert!(
        out.contains("  warn: service scorer: job \"backup\" last_success returned 2 samples"),
        "{out}"
    );
    assert!(report.ok(), "warns do not fail doctor");
}

// --- relay contract per service ------------------------------------

/// Answers the produced-at query from the request's `time`: the relay last
/// wrote at `frozen_at` when set, else it writes every `period` s, `offset` s
/// into each period.
struct ProducedAt {
    frozen_at: Option<f64>,
    period: f64,
    offset: f64,
}

impl wiremock::Respond for ProducedAt {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let t: f64 = req
            .url
            .query_pairs()
            .find(|(k, _)| k == "time")
            .and_then(|(_, v)| v.parse().ok())
            .unwrap_or(0.0);
        let v = self
            .frozen_at
            .unwrap_or(((t - self.offset) / self.period).floor() * self.period + self.offset);
        query_ok(vec![
            serde_json::json!({"metric": {"service": "scorer"}, "value": [t, v.to_string()]}),
        ])
    }
}

async fn relay_doctor(frozen_at: Option<f64>, declare: bool) -> String {
    relay_doctor_every(frozen_at, 60.0, 0.0, declare).await
}

async fn relay_doctor_every(
    frozen_at: Option<f64>,
    period: f64,
    offset: f64,
    declare: bool,
) -> String {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "max(gen_ts{service=\"scorer\"})"))
        .respond_with(ProducedAt {
            frozen_at,
            period,
            offset,
        })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param(
            "query",
            "count(up{job=\"scorer\"}) or count(up{service=\"scorer\"})",
        ))
        .respond_with(query_ok(vec![]))
        .mount(&server)
        .await;
    mount(&server, 5.0).await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    if declare {
        cfg.services = vec![config::ServiceConfig {
            host: None,
            name: "scorer".into(),
            ingress: config::Ingress::Relay,
            produced_at: Some("max(gen_ts{service=\"{entity}\"})".into()),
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
    }
    doctor::run(&cfg).await.unwrap().render()
}

#[tokio::test]
async fn doctor_fails_a_relayed_service_declared_as_scrape() {
    let out = relay_doctor(None, false).await;
    assert!(
        out.contains("service scorer: no scrape target of its own"),
        "{out}"
    );
    assert!(out.contains("a stuck relay would look live"), "{out}");
}

#[tokio::test]
async fn doctor_passes_an_advancing_relay_and_fails_a_stuck_one() {
    let out = relay_doctor(None, true).await;
    assert!(
        out.contains("service scorer: relay ingress, produced"),
        "{out}"
    );
    assert!(out.contains("and advancing"), "{out}");
    let now = chrono::Utc::now().timestamp() as f64;
    let out = relay_doctor(Some(now - 3600.0), true).await;
    assert!(out.contains("did not advance in 600 s"), "{out}");
    assert!(out.contains("the relay is stuck"), "{out}");
}

// a producer on a 5-min timer (like the wiki's) advances within
// stale_grace whatever phase of its cycle doctor lands in.
#[tokio::test]
async fn doctor_passes_a_five_minute_relay_at_every_phase() {
    for offset in (0..300).step_by(20) {
        let out = relay_doctor_every(None, 300.0, offset as f64, true).await;
        assert!(out.contains("and advancing"), "offset {offset}: {out}");
        assert!(!out.contains("did not advance"), "offset {offset}: {out}");
    }
}

// a scheduled service is checked on its schedule series, not the
// request panels it does not have.
#[tokio::test]
async fn doctor_checks_schedule_series_for_a_scheduled_service() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "last_run_ts{service=\"scorer\"}"))
        .respond_with(query_ok(vec![
            serde_json::json!({"metric": {"service": "scorer"}, "value": [0, "1790000000"]}),
        ]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "stage_codes{service=\"scorer\"}"))
        .respond_with(query_ok(vec![]))
        .mount(&server)
        .await;
    mount(&server, 5.0).await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    cfg.services = vec![config::ServiceConfig {
        host: None,
        name: "scorer".into(),
        ingress: config::Ingress::Scrape,
        produced_at: None,
        alive: None,
        alive_for: None,
        stale_severity: None,
        events: vec![],
        profile: config::Profile::Scheduled,
        schedule: Some(config::ScheduleConfig {
            last_run: "last_run_ts{service=\"{entity}\"}".into(),
            duration: None,
            budget: None,
            next_run: None,
            armed: None,
            stages: Some("stage_codes{service=\"{entity}\"}".into()),
            stage_label: "stage".into(),
            sources: None,
            source_label: "source".into(),
            fresh_within: config::Dur::from_secs(3600),
        }),
        units: None,
        report: None,
        known_logs: vec![],
        jobs: vec![],
    }];
    let out = doctor::run(&cfg).await.unwrap().render();
    assert!(
        out.contains("schedule coverage scorer (scheduled): no data for stages"),
        "{out}"
    );
    assert!(
        !out.contains("catalog coverage scorer"),
        "no request-panel check: {out}"
    );
}

// --- catalog type cross-check ----------------------------------------

/// The backend's metadata in the real shape: base names, a histogram under
/// its base name (its series are the _bucket/_sum/_count suffixed names).
fn full_metadata() -> serde_json::Value {
    serde_json::json!({
        "node_cpu_seconds_total": [{"type": "counter", "help": "Seconds the CPUs spent."}],
        "node_disk_written_bytes_total": [{"type": "counter", "help": "Bytes written."}],
        "node_hwmon_temp_celsius": [{"type": "gauge", "help": "Hardware temperature."}],
        "http_server_request_duration_seconds": [{"type": "histogram", "help": "Request duration."}],
    })
}

#[tokio::test]
async fn doctor_passes_the_catalog_type_cross_check_when_all_match() {
    let (server, cfg) = setup("types-ok").await;
    Mock::given(method("GET"))
        .and(path("/api/v1/metadata"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"status": "success", "data": full_metadata()})),
        )
        .mount(&server)
        .await;
    let out = doctor::run(&cfg).await.unwrap().render();
    assert!(
        out.contains("panel types: 6 of 6 declared metric types match"),
        "{out}"
    );
}

#[tokio::test]
async fn doctor_warns_naming_the_panel_on_a_catalog_type_mismatch() {
    let (server, cfg) = setup("types-mismatch").await;
    let mut meta = full_metadata();
    let entry = meta["node_cpu_seconds_total"][0].as_object_mut().unwrap();
    entry.insert("type".into(), serde_json::json!("gauge"));
    Mock::given(method("GET"))
        .and(path("/api/v1/metadata"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"status": "success", "data": meta})),
        )
        .mount(&server)
        .await;
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    // A mismatch is a warning (the poller degrades the panel), never a fail.
    assert!(report.ok(), "expected a warning, not a fail:\n{out}");
    assert!(
        out.contains("panel host.cpu: metric node_cpu_seconds_total is gauge in the backend, the catalog declares counter"),
        "{out}"
    );
    assert!(
        !out.contains("panel types:"),
        "no pass line while a type mismatches:\n{out}"
    );
}

#[tokio::test]
async fn doctor_says_one_line_when_metadata_is_unavailable() {
    // setup() mounts no /api/v1/metadata (a 404): one warn line, no
    // per-panel noise, and never a fail.
    let (_server, cfg) = setup("types-unavailable").await;
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(report.ok(), "missing metadata is a warning:\n{out}");
    assert!(out.contains("panel type cross-check skipped"), "{out}");
    assert!(!out.contains("panel types:"), "{out}");
}

// --- identity contract for logs (ARCH §2.1, §6) -------------------

fn logs_ok(values: &[(&str, u64)]) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "values": values.iter()
            .map(|(v, h)| serde_json::json!({"value": v, "hits": h}))
            .collect::<Vec<_>>(),
    }))
}

/// A VictoriaLogs mock answering the two field_values calls (matched on the
/// `field` query param): the service.name values and, for the queried
/// service, its host.name values.
async fn mount_logs(server: &MockServer, services: &[(&str, u64)], hosts: &[(&str, u64)]) {
    Mock::given(method("GET"))
        .and(path("/select/logsql/field_values"))
        .and(query_param("field", "service.name"))
        .respond_with(logs_ok(services))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/select/logsql/field_values"))
        .and(query_param("field", "host.name"))
        .respond_with(logs_ok(hosts))
        .mount(server)
        .await;
}

/// Shadow the shared service series: scorer's instance names its host
/// (bare host web1). Mounted before mount() so wiremock matches it first.
async fn mount_scorer_on(server: &MockServer, host: &str) {
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{service=~\".+\"}"))
        .respond_with(series_ok(vec![serde_json::json!({"__name__": "http_server_request_duration_seconds_count", "service": "scorer", "instance": format!("{host}:8080")})]))
        .mount(server)
        .await;
}

#[tokio::test]
async fn logs_identity_passes_when_names_and_hosts_match() {
    let server = MockServer::start().await;
    mount_scorer_on(&server, "web1").await;
    mount(&server, 45.0).await;
    mount_logs(&server, &[("scorer", 61)], &[("web1", 61)]).await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    cfg.backends.logs = Some(server.uri());
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(report.ok(), "{out}");
    assert!(
        out.contains("logs identity: scorer in metrics and logs (host web1, 61 lines in 24 h)"),
        "{out}"
    );
    // A configured logs backend runs the check; the traces half stays deferred.
    assert!(!out.contains("logs backend not configured"), "{out}");
    assert!(
        out.contains("traces backend not configured; identity-contract check for traces deferred"),
        "{out}"
    );
}

// A collector may report a service before its module arrives. Preflight reports the mismatch without blocking.
#[tokio::test]
async fn preflight_ignores_logs_without_metrics() {
    let (server, mut cfg) = setup("logs-orphan-preflight").await;
    mount_logs(&server, &[("orphan", 7)], &[]).await;
    cfg.backends.logs = Some(server.uri());
    let opts = doctor::Options {
        preflight: true,
        ..Default::default()
    };
    let report = doctor::run_with(&cfg, &opts).await.unwrap();
    let out = report.render();
    assert!(report.ok(), "{out}");
    assert!(
        out.contains("ignored: logs identity: orphan has logs but no metrics — the names must match (ARCH §2.1) (preflight: the fleet's data, not the release)"),
        "{out}"
    );
}

// An unreachable log store fails the ordinary check but does not block preflight.
async fn logs_store_unreachable(sock: &std::path::Path) {
    let (server, mut cfg) = setup("logs-store-unreachable").await;
    mount_logs(&server, &[("scorer", 9)], &[("web1", 9)]).await;
    cfg.backends.logs = Some(server.uri());
    let url = format!("unix:{}", sock.display());
    cfg.backends.logs_store = vec![config::LogsStore {
        url: url.clone(),
        hosts: vec!["db1".into()],
    }];
    let opts = doctor::Options {
        preflight: true,
        ..Default::default()
    };
    let report = doctor::run_with(&cfg, &opts).await.unwrap();
    let out = report.render();
    assert!(report.ok(), "{out}");
    assert!(
        out.contains(&format!("ignored: logs backend {url}: ")),
        "{out}"
    );
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(!report.ok(), "{out}");
    assert!(
        out.contains(&format!("FAIL: logs backend {url}: ")),
        "{out}"
    );
}

// a fresh folder for one test's socket (removed by the test)
fn sock_dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("curlew-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[tokio::test]
async fn preflight_ignores_an_absent_logs_socket() {
    let dir = sock_dir("absent-sock");
    logs_store_unreachable(&dir.join("vl.sock")).await;
    std::fs::remove_dir_all(&dir).unwrap();
}

// A socket this account may not open is by design (the unit holds the group, an operator's shell doesn't): a warning
// in every doctor, not a FAIL, so a plain doctor run outside the unit still passes.
async fn logs_store_denied(sock: &std::path::Path) {
    let (server, mut cfg) = setup("logs-store-denied").await;
    mount_logs(&server, &[("scorer", 9)], &[("web1", 9)]).await;
    cfg.backends.logs = Some(server.uri());
    let url = format!("unix:{}", sock.display());
    cfg.backends.logs_store = vec![config::LogsStore {
        url: url.clone(),
        hosts: vec!["db1".into()],
    }];
    let line =
        format!("warn: logs backend {url}: not checked: this account may not read the logs store");
    for preflight in [true, false] {
        let opts = doctor::Options {
            preflight,
            ..Default::default()
        };
        let report = doctor::run_with(&cfg, &opts).await.unwrap();
        let out = report.render();
        assert!(report.ok(), "preflight {preflight}: {out}");
        assert!(out.contains(&line), "preflight {preflight}: {out}");
    }
}

#[tokio::test]
async fn doctor_warns_on_a_logs_socket_it_may_not_open() {
    use std::os::unix::fs::PermissionsExt;
    let dir = sock_dir("closed-sock");
    let sock = dir.join("vl.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
        eprintln!("skipped: running as root, so a 0000 socket still opens");
    } else {
        logs_store_denied(&sock).await;
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

// what the release can break still gates the preflight: here an unreachable metrics backend.
#[tokio::test]
async fn preflight_still_fails_when_the_backend_is_unreachable() {
    let mut cfg = Config::default();
    cfg.backends.metrics = "http://127.0.0.1:9".into();
    let opts = doctor::Options {
        preflight: true,
        ..Default::default()
    };
    let report = doctor::run_with(&cfg, &opts).await.unwrap();
    let out = report.render();
    assert!(!report.ok(), "{out}");
    assert!(out.contains("FAIL: metrics backend not reachable"), "{out}");
}

#[tokio::test]
async fn logs_identity_warns_when_a_service_has_no_logs() {
    let (server, mut cfg) = setup("logs-none").await;
    mount_logs(&server, &[], &[]).await;
    cfg.backends.logs = Some(server.uri());
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(
        report.ok(),
        "a service with no log lines is a warning, not a fail:\n{out}"
    );
    assert!(
        out.contains("logs identity: scorer has metrics but no log lines in 24 h"),
        "{out}"
    );
}

#[tokio::test]
async fn logs_identity_fails_on_logs_without_metrics() {
    let (server, mut cfg) = setup("logs-orphan").await;
    mount_logs(&server, &[("orphan", 7)], &[]).await;
    cfg.backends.logs = Some(server.uri());
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(!report.ok(), "{out}");
    assert!(
        out.contains(
            "logs identity: orphan has logs but no metrics — the names must match (ARCH §2.1)"
        ),
        "{out}"
    );
    assert!(
        out.contains("logs identity: scorer has metrics but no log lines in 24 h"),
        "{out}"
    );
}

// a units-only service's lines are known by its module, which has no series to name it
// (deployment 180, refused on gateway's lines, 14 Dec). Its host is still checked.
#[tokio::test]
async fn logs_identity_knows_a_units_only_service_by_its_module() {
    for (log_host, ok) in [("db1", true), ("web1", false)] {
        let (server, mut cfg) = setup("logs-units-only").await;
        mount_logs(&server, &[("scorer", 9), ("fetcher", 7)], &[(log_host, 16)]).await;
        cfg.backends.logs = Some(server.uri());
        cfg.services = vec![config::ServiceConfig {
            host: Some("db1".into()),
            ..serde_json::from_value(serde_json::json!({
                "name": "fetcher",
                "units": {"match": ["fetcher.service"]}
            }))
            .unwrap()
        }];
        let report = doctor::run(&cfg).await.unwrap();
        let out = report.render();
        assert!(!out.contains("fetcher has logs but no metrics"), "{out}");
        assert_eq!(
            out.contains("logs identity: fetcher in metrics and logs (host db1, 7 lines in 24 h)"),
            ok,
            "{out}"
        );
        assert_eq!(
            out.contains("logs identity: fetcher logs come from host web1, metrics from db1"),
            !ok,
            "{out}"
        );
    }
}

// a host with a store of its own logs there, not in the default store, and
// doctor said "no log lines" for every service on it while the logs tool read them.
#[tokio::test]
async fn logs_identity_reads_a_host_store() {
    let (server, mut cfg) = setup("logs-host-store").await;
    mount_logs(&server, &[("scorer", 9)], &[("web1", 9)]).await;
    let db1 = MockServer::start().await;
    mount_logs(&db1, &[("fetcher", 7)], &[("db1", 7)]).await;
    cfg.backends.logs = Some(server.uri());
    cfg.backends.logs_store = vec![config::LogsStore {
        url: db1.uri(),
        hosts: vec!["db1".into()],
    }];
    cfg.services = vec![config::ServiceConfig {
        host: Some("db1".into()),
        ..serde_json::from_value(serde_json::json!({
            "name": "fetcher",
            "units": {"match": ["fetcher.service"]}
        }))
        .unwrap()
    }];
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(
        out.contains("logs identity: fetcher in metrics and logs (host db1, 7 lines in 24 h)"),
        "{out}"
    );
    assert!(
        !out.contains("fetcher has metrics but no log lines"),
        "{out}"
    );
}

#[tokio::test]
async fn logs_identity_fails_on_host_mismatch() {
    let server = MockServer::start().await;
    mount_scorer_on(&server, "web1").await;
    mount(&server, 45.0).await;
    mount_logs(&server, &[("scorer", 61)], &[("db1", 61)]).await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    cfg.backends.logs = Some(server.uri());
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(!report.ok(), "{out}");
    assert!(
        out.contains("logs identity: scorer logs come from host db1, metrics from web1"),
        "{out}"
    );
}

#[tokio::test]
async fn logs_backend_unreachable_fails() {
    // The metrics backend must answer (doctor checks it first); only the
    // logs URL is closed — port 9 on loopback refuses fast.
    let (_server, mut cfg) = setup("logs-unreachable").await;
    cfg.backends.logs = Some("http://127.0.0.1:9".to_string());
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(!report.ok(), "{out}");
    assert!(out.contains("logs backend http://127.0.0.1:9:"), "{out}");
}

#[tokio::test]
async fn doctor_warns_when_the_logs_backend_is_not_configured() {
    let (_server, cfg) = setup("logs-unconfigured").await;
    let out = doctor::run(&cfg).await.unwrap().render();
    assert!(
        out.contains("logs backend not configured; identity-contract check for logs skipped"),
        "{out}"
    );
    assert!(
        out.contains("traces backend not configured; identity-contract check for traces deferred"),
        "{out}"
    );
    assert!(!out.contains("logs identity:"), "{out}");
}

// --- first-paint timing over the mesh route (DESIGN §7) ----------

/// Wiremock stands in for curlew's own web server on the mesh route.
// with require_token on, doctor's unauthenticated page GETs would be refused; it skips them and says why.
#[tokio::test]
async fn page_timing_is_skipped_when_tokens_are_required() {
    let (server, mut cfg) = setup("page-token").await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    cfg.public_url = server.uri();
    cfg.agents.require_token = true;
    let out = doctor::run(&cfg).await.unwrap().render();
    assert!(
        out.contains("page timing skipped: require_token is on and doctor sends no agent bearer"),
        "{out}"
    );
    assert!(!out.contains("page timing: /"), "{out}");
}

#[tokio::test]
async fn page_timing_passes_for_fast_pages() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>home</html>"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/entity/scorer"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>scorer</html>"))
        .mount(&server)
        .await;
    let mut report = doctor::Report::new();
    doctor::page_timing(&mut report, &server.uri(), Some("scorer")).await;
    let out = report.render();
    assert!(report.ok(), "{out}");
    assert!(
        out.contains("page timing: / ") && out.contains("(budget 300 ms)"),
        "{out}"
    );
    assert!(
        out.contains("page timing: /entity/scorer ") && out.contains("(budget 300 ms)"),
        "{out}"
    );
}

#[tokio::test]
async fn page_timing_warns_over_the_300ms_budget() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("<html>home</html>")
                .set_delay(std::time::Duration::from_millis(400)),
        )
        .mount(&server)
        .await;
    let mut report = doctor::Report::new();
    doctor::page_timing(&mut report, &server.uri(), None).await;
    let out = report.render();
    assert!(report.ok(), "over budget is a warning, not a fail:\n{out}");
    assert!(
        out.contains("page timing: / ") && out.contains("over the 300 ms budget"),
        "{out}"
    );
}

#[tokio::test]
async fn page_timing_warns_unreachable_but_stays_ok() {
    // Port 9 on loopback refuses fast: doctor often runs while the
    // service is stopped, so this is never a fail.
    let mut report = doctor::Report::new();
    doctor::page_timing(&mut report, "http://127.0.0.1:9", Some("scorer")).await;
    let out = report.render();
    assert!(
        report.ok(),
        "unreachable pages must not fail doctor:\n{out}"
    );
    assert!(
        out.contains("page timing: / unreachable at http://127.0.0.1:9"),
        "{out}"
    );
    assert!(out.contains("(is curlew running?)"), "{out}");
    assert!(
        out.contains("page timing: /entity/scorer unreachable at http://127.0.0.1:9"),
        "{out}"
    );
}

#[tokio::test]
async fn page_timing_skips_without_public_url() {
    let mut report = doctor::Report::new();
    doctor::page_timing(&mut report, "", None).await;
    let out = report.render();
    assert!(report.ok(), "{out}");
    assert!(
        out.contains("public_url not set; page timing from the mesh skipped"),
        "{out}"
    );
}

#[tokio::test]
async fn run_skips_page_timing_without_public_url() {
    // setup() leaves public_url empty: run() must emit the skip line, not
    // attempt any mesh scrape.
    let (_server, cfg) = setup("page-timing-skip").await;
    let out = doctor::run(&cfg).await.unwrap().render();
    assert!(
        out.contains("public_url not set; page timing from the mesh skipped"),
        "{out}"
    );
}

// BTF presence on the host doctor runs on — pass when the
// file exists, warn (never fail) when it doesn't.
#[test]
fn btf_check_passes_when_present() {
    let dir = tmp::TmpDir::new("doctor-btf");
    let p = dir.join("vmlinux");
    std::fs::write(&p, b"fake btf").unwrap();
    let mut report = doctor::Report::new();
    doctor::btf_check(&mut report, &p);
    let out = report.render();
    assert!(report.ok());
    assert!(
        out.contains("this host: BTF present (eBPF tooling can run)"),
        "{out}"
    );
}

#[test]
fn btf_check_warns_but_never_fails_when_absent() {
    // A path inside a real dir but that itself does not exist.
    let dir = tmp::TmpDir::new("doctor-btf-missing");
    let p = dir.join("no-such-file");
    let mut report = doctor::Report::new();
    doctor::btf_check(&mut report, &p);
    let out = report.render();
    assert!(report.ok(), "missing BTF must not fail the report:\n{out}");
    assert!(out.contains("no BTF at"), "{out}");
}

// host-level log lines have no service.name; VictoriaLogs
// reports them under an empty value. That is not "logs without metrics".
#[tokio::test]
async fn logs_identity_ignores_host_lines_with_no_service_name() {
    let server = MockServer::start().await;
    mount_scorer_on(&server, "web1").await;
    mount(&server, 45.0).await;
    mount_logs(&server, &[("scorer", 61), ("", 31)], &[("web1", 61)]).await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    cfg.backends.logs = Some(server.uri());
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(report.ok(), "{out}");
    assert!(!out.contains("has logs but no metrics"), "{out}");
    assert!(
        out.contains("logs identity: scorer in metrics and logs"),
        "{out}"
    );
}

#[tokio::test]
async fn doctor_reports_one_line_per_loaded_module() {
    // one line per module; its expressions
    // are then checked by the usual checks, which see the merged config.
    let dir = tmp::TmpDir::new("doctor-modules");
    let mdir = dir.path().join("modules.d");
    std::fs::create_dir_all(&mdir).unwrap();
    std::fs::write(
        mdir.join("shop.toml"),
        r#"[module]
service = "shop"
version = "v30-1"
prefix = "mi"

[service]
ingress = "scrape"

[[slos]]
id = "mi.nightly"
entity = "shop"
objective = "nightly ok before 07:00"
deadline = "07:00"
tz = "UTC"
"#,
    )
    .unwrap();
    let server = MockServer::start().await;
    mount(&server, 45.0).await;
    let p = dir.path().join("c.toml");
    std::fs::write(
        &p,
        format!(
            "modules_dir = \"{}\"\n\n[backends]\nmetrics = \"{}\"\n",
            mdir.display(),
            server.uri()
        ),
    )
    .unwrap();
    let cfg = Config::load(&p).unwrap();
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(report.ok(), "expected pass, got:\n{out}");
    assert!(
        out.contains("module shop (file shop.toml): 1 service, 1 slo, 0 rules"),
        "{out}"
    );
}

/// doctor fails a fact alert whose fact is not in the newest
/// status report, or is of another type than its `when` reads.
#[tokio::test]
async fn doctor_checks_report_alert_facts() {
    let (server, mut cfg) = setup("fact").await;
    mount_logs(&server, &[], &[]).await;
    let now = chrono::Utc::now().timestamp();
    let line = serde_json::json!({
        "curlew": "status/1", "service": "scorer", "generated_at": now - 60,
        "facts": { "v": "mi/1", "reconciliation_ok": true, "stale_fundamentals": "3" }
    })
    .to_string();
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(
                serde_json::json!({ "_time": chrono::Utc::now().to_rfc3339(), "_msg": line })
                    .to_string()
                    + "\n",
            ),
        )
        .mount(&server)
        .await;
    cfg.backends.logs = Some(server.uri());
    let alert = |fact: &str, when: &str| config::FactAlert {
        fact: fact.into(),
        when: when.into(),
        severity: config::Severity::Warn,
        for_duration: None,
        summary: String::new(),
        description: String::new(),
    };
    cfg.services = vec![config::ServiceConfig {
        host: None,
        name: "scorer".into(),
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
            r#match: "_SYSTEMD_UNIT:=x".into(),
            max_age: config::Dur::from_secs(1200),
            contract: vec!["status/1".into()],
            facts: vec![],
            alerts: vec![
                alert("reconciliation_ok", "false"),
                alert("stale_fundamentals", "> 0"),
                alert("kill_switch", "true"),
            ],
        }),
        known_logs: vec![],
        jobs: vec![],
    }];
    let report = doctor::run(&cfg).await.unwrap();
    let out = report.render();
    assert!(!report.ok(), "{out}");
    assert!(
        out.contains("alert fact reconciliation_ok = true (alerts when false)"),
        "{out}"
    );
    assert!(
        out.contains(
            r#"alert fact "stale_fundamentals" is "3", but `when = "> 0"` reads a number"#
        ),
        "{out}"
    );
    assert!(
        out.contains(r#"alert fact "kill_switch" is not in the newest report"#),
        "{out}"
    );
}

// --only-module. Modules are given as the load leaves them: each
// rule's (id, entity as declared) recorded per module.
fn loaded(service: &str, keys: &[(&str, &str)]) -> config::LoadedModule {
    config::LoadedModule {
        service: service.into(),
        file: format!("{service}.toml"),
        prefix: service.into(),
        services: 0,
        slos: 0,
        rules: keys.len(),
        rule_keys: keys
            .iter()
            .map(|(i, e)| (i.to_string(), e.to_string()))
            .collect(),
    }
}

fn rule_on(id: &str, entity: &str, expr: &str) -> config::Rule {
    let mut r = clean_rule(id);
    r.entity = entity.into();
    r.expr = expr.into();
    r
}

/// Module a's rules are clean; module b's fail ("bad_rule" answers empty). Both modules use the rule id `shared`, on
/// different entities, and b has a `__host__` rule.
async fn two_modules(a_extra: Option<config::Rule>) -> (MockServer, Config) {
    let server = MockServer::start().await;
    mount_clean_rule(&server).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "bad_rule"))
        .respond_with(query_ok(vec![]))
        .mount(&server)
        .await;
    mount(&server, 45.0).await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    let mut a_keys = vec![("shared", "scorer")];
    cfg.alerts.rules = vec![
        rule_on("shared", "scorer", "budget_rule"),
        rule_on("shared", "elsewhere", "bad_rule"),
        rule_on("hb", "__host__", "bad_rule"),
    ];
    if let Some(r) = &a_extra {
        a_keys.push((r.id.as_str(), r.entity.as_str()));
        cfg.alerts.rules.push(r.clone());
    }
    cfg.modules = vec![
        loaded("a", &a_keys),
        loaded("b", &[("shared", "elsewhere"), ("hb", "__host__")]),
    ];
    (server, cfg)
}

fn only(m: &str) -> doctor::Options {
    doctor::Options {
        only_module: Some(m.into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn only_module_ignores_another_modules_fail() {
    let (_server, cfg) = two_modules(None).await;
    let whole = doctor::run(&cfg).await.unwrap();
    assert!(
        !whole.ok(),
        "b's rule must fail the whole config:\n{}",
        whole.render()
    );
    let report = doctor::run_with(&cfg, &only("a")).await.unwrap();
    let out = report.render();
    assert!(report.ok(), "{out}");
    assert!(
        out.contains("  ignored: rule shared on elsewhere:"),
        "{out}"
    );
    assert!(!out.contains("FAIL"), "{out}");
    // Same id in a: its line is a's and stays a pass.
    assert!(out.contains("  ok: rule shared on scorer:"), "{out}");
}

#[tokio::test]
async fn only_module_counts_its_own_and_unknown_and_backend_fails() {
    let (_server, cfg) = two_modules(None).await;
    let report = doctor::run_with(&cfg, &only("nope")).await.unwrap();
    assert!(!report.ok(), "a typo must not pass:\n{}", report.render());
    assert!(
        report
            .render()
            .contains("only-module nope: no loaded module"),
        "{}",
        report.render()
    );

    let (_server, cfg) = two_modules(Some(rule_on("ra", "elsewhere", "bad_rule"))).await;
    let report = doctor::run_with(&cfg, &only("a")).await.unwrap();
    assert!(
        !report.ok(),
        "a's own rule FAIL counts:\n{}",
        report.render()
    );
    assert!(
        report.render().contains("  FAIL: rule ra on elsewhere:"),
        "{}",
        report.render()
    );

    // No backend at all: a global FAIL counts whatever the module.
    let mut cfg = Config::default();
    cfg.backends.metrics = "http://127.0.0.1:9".into();
    cfg.modules = vec![loaded("a", &[])];
    let report = doctor::run_with(&cfg, &only("a")).await.unwrap();
    assert!(!report.ok(), "{}", report.render());
    let fails: Vec<_> = report
        .items()
        .iter()
        .filter(|i| i.level == doctor::Level::Fail)
        .collect();
    assert!(
        fails
            .iter()
            .any(|i| i.key == "backend metrics" && i.module.is_none()),
        "{fails:?}"
    );
}

#[tokio::test]
async fn only_module_counts_its_services_own_line() {
    // A stuck relay: "service scorer: produced_at did not advance" FAILs.
    let now = chrono::Utc::now().timestamp() as f64;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "max(gen_ts{service=\"scorer\"})"))
        .respond_with(ProducedAt {
            frozen_at: Some(now - 3600.0),
            period: 60.0,
            offset: 0.0,
        })
        .mount(&server)
        .await;
    mount(&server, 5.0).await;
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    cfg.services = vec![config::ServiceConfig {
        host: None,
        name: "scorer".into(),
        ingress: config::Ingress::Relay,
        produced_at: Some("max(gen_ts{service=\"{entity}\"})".into()),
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
    cfg.modules = vec![loaded("scorer", &[]), loaded("b", &[])];
    let mine = doctor::run_with(&cfg, &only("scorer")).await.unwrap();
    assert!(!mine.ok(), "{}", mine.render());
    assert!(
        mine.render()
            .contains("  FAIL: service scorer: produced_at did not advance"),
        "{}",
        mine.render()
    );
    let other = doctor::run_with(&cfg, &only("b")).await.unwrap();
    assert!(
        other
            .render()
            .contains("  ignored: service scorer: produced_at did not advance"),
        "{}",
        other.render()
    );
}

#[tokio::test]
async fn doctor_json_carries_level_key_module_and_text() {
    let (_server, cfg) = two_modules(None).await;
    let report = doctor::run_with(&cfg, &only("a")).await.unwrap();
    let v: serde_json::Value = serde_json::from_str(&report.to_json().to_string()).unwrap();
    assert_eq!(v["ok"], true);
    let lines = v["lines"].as_array().unwrap();
    let ign = lines
        .iter()
        .find(|l| l["key"] == "rule shared on elsewhere")
        .unwrap_or_else(|| panic!("{v}"));
    assert_eq!(ign["level"], "ignored");
    assert_eq!(ign["module"], "b");
    assert!(
        ign["text"]
            .as_str()
            .unwrap()
            .starts_with("rule shared on elsewhere: "),
        "{ign}"
    );
    let mine = lines
        .iter()
        .find(|l| l["key"] == "rule shared on scorer")
        .unwrap();
    assert_eq!(
        (mine["level"].as_str(), mine["module"].as_str()),
        (Some("ok"), Some("a"))
    );
    assert!(lines
        .iter()
        .all(|l| l["level"].is_string() && l["key"].is_string() && l["text"].is_string()));
}

// --- secrets from files --------------------------------------------

#[test]
fn doctor_warns_on_a_secret_file_others_can_read() {
    // the check reads the process env, so set and remove in sequence.
    // Other tests here that run doctor or load a config see at most an extra
    // warn line or an unused secret; none asserts either.
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp::TmpDir::new("doctor-secrets");
    let private = dir.path().join("private");
    std::fs::write(&private, "dummy-secret-123\n").unwrap();
    std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o640)).unwrap();
    let world = dir.path().join("world");
    std::fs::write(&world, "dummy-secret-123\n").unwrap();
    std::fs::set_permissions(&world, std::fs::Permissions::from_mode(0o644)).unwrap();
    let check = |var: &str, path: &std::path::Path| {
        std::env::set_var(var, path);
        let mut report = doctor::Report::new();
        doctor::secret_file_check(&mut report);
        std::env::remove_var(var);
        report.render()
    };

    // 0640 (root:curlew on mon1): no warning.
    let out = check("CURLEW_PUSHOVER_APP_TOKEN_FILE", &private);
    assert!(!out.contains("warn:"), "{out}");

    // 0644: a warn naming the variable, the file and the mode, never the value.
    let out = check("CURLEW_PUSHOVER_USERS_FILE", &world);
    assert!(
        out.contains(&format!(
            "  warn: CURLEW_PUSHOVER_USERS_FILE points at {}, which others can read or write (mode 644)",
            world.display()
        )),
        "{out}"
    );
    assert!(!out.contains("dummy-secret-123"), "no value printed: {out}");

    // A missing file is the config load's error, not a doctor warning.
    let out = check(
        "CURLEW_PUSHOVER_APP_TOKEN_FILE",
        &dir.path().join("missing"),
    );
    assert!(!out.contains("warn:"), "{out}");
}

// --- the Report itself: line format, ok flag, line keys -------------------

#[test]
fn report_renders_one_indented_line_per_level() {
    let mut r = doctor::Report::new();
    r.pass("all good");
    r.warn("something off");
    r.fail("broken");
    assert_eq!(
        r.render(),
        "  ok: all good\n  warn: something off\n  FAIL: broken\n"
    );
    assert_eq!(
        r.lines(),
        &vec!["  ok: all good", "  warn: something off", "  FAIL: broken"]
    );
    let empty = doctor::Report::new();
    assert_eq!(empty.render(), "");
    assert!(empty.lines().is_empty());
}

#[test]
fn report_ok_is_false_only_on_a_fail() {
    let mut r = doctor::Report::new();
    assert!(r.ok(), "an empty report is ok");
    r.warn("only a warning");
    assert!(r.ok(), "a warn does not fail the report");
    r.fail("a fail");
    assert!(!r.ok(), "one fail flips the report");
}

#[test]
fn report_items_carry_the_key_of_their_subject() {
    let mut r = doctor::Report::new();
    r.fail("rule svc.http_5xx on shop: no samples");
    r.fail("service web1: stale");
    r.fail("status report relay-a: unreachable");
    r.fail("logs identity: scorer has logs but no metrics");
    r.fail("query budget too small: 10 < 12");
    r.fail("metrics backend did not answer");
    r.fail("logs backend did not answer");
    r.fail("unrecognised line without a known prefix");
    let keys: Vec<&str> = r.items().iter().map(|i| i.key.as_str()).collect();
    assert_eq!(
        keys,
        vec![
            "rule svc.http_5xx on shop",
            "service web1",
            "status report relay-a",
            "logs identity scorer",
            "query budget too small",
            "backend metrics",
            "backend logs",
            "other",
        ]
    );
}

// unit capture's drop-ins against the modules' [units] globs. Fixed
// acceptance tests for Pi's task (do not edit).
fn dropin(dir: &std::path::Path, unit: &str) {
    let d = dir.join(format!("{unit}.d"));
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(
        d.join("zz-unit-capture.conf"),
        "[Unit]\nOnFailure=unit-capture@%n.service\n",
    )
    .unwrap();
}

fn dropin_report(globs: &[&str], dir: &std::path::Path) -> (doctor::Report, String) {
    let globs: Vec<String> = globs.iter().map(|g| g.to_string()).collect();
    let mut report = doctor::Report::new();
    doctor::capture_dropin_check(&mut report, &globs, dir);
    let out = report.render();
    (report, out)
}

#[test]
fn capture_dropins_pass_for_a_template_and_a_plain_unit() {
    let dir = tmp::TmpDir::new("dropins-ok");
    dropin(&dir.join(""), "archiver@.service");
    dropin(&dir.join(""), "archiver-receipts.service");
    let (report, out) = dropin_report(
        &[
            "archiver@*.service",
            "archiver-receipts.service",
            "archiver-receipts.timer",
        ],
        &dir.join(""),
    );
    assert!(report.ok(), "{out}");
    assert!(
        out.contains("  ok: unit capture: archiver-receipts.service has its drop-in\n"),
        "{out}"
    );
    assert!(
        out.contains("  ok: unit capture: archiver@.service has its drop-in\n"),
        "{out}"
    );
    assert!(!out.contains("timer"), "timers are skipped: {out}");
    assert_eq!(out.lines().count(), 2, "one line per unit: {out}");
    assert!(
        out.find("archiver-receipts.service").unwrap() < out.find("archiver@.service").unwrap(),
        "sorted by unit: {out}"
    );
}

#[test]
fn capture_dropins_warn_for_a_missing_one_and_an_unlisted_one() {
    let dir = tmp::TmpDir::new("dropins-warn");
    dropin(&dir.join(""), "archiver@.service");
    dropin(&dir.join(""), "old-job.service");
    // Another drop-in in a unit's .d folder isn't unit capture's.
    std::fs::create_dir_all(dir.join("ssh.service.d")).unwrap();
    std::fs::write(dir.join("ssh.service.d/override.conf"), "[Service]\n").unwrap();
    let (report, out) = dropin_report(
        &["archiver@*.service", "archiver-pull@*.service"],
        &dir.join(""),
    );
    assert!(report.ok(), "warnings never fail the report: {out}");
    assert!(
        out.contains("  warn: unit capture: archiver-pull@.service has no zz-unit-capture.conf drop-in, so its failures carry no journal\n"),
        "{out}"
    );
    assert!(
        out.contains(
            "  warn: unit capture: old-job.service has a drop-in but no module lists it\n"
        ),
        "{out}"
    );
    assert!(!out.contains("ssh.service"), "{out}");
    assert_eq!(out.lines().count(), 3, "{out}");
}

#[test]
fn capture_dropins_warn_on_an_uncheckable_glob_and_an_unreadable_dir() {
    let dir = tmp::TmpDir::new("dropins-odd");
    let (report, out) = dropin_report(&["mi-*.service", "mi-*.service"], &dir.join(""));
    assert!(report.ok(), "{out}");
    assert_eq!(
        out, "  warn: unit capture: can't check pattern mi-*.service\n",
        "each glob once"
    );
    let gone = dir.join("no-such-dir");
    let (report, out) = dropin_report(&["a.service"], &gone);
    assert!(report.ok(), "{out}");
    assert!(
        out.contains(&format!(
            "  warn: unit capture: can't read {}: ",
            gone.display()
        )),
        "{out}"
    );
}

// wiring: an instance names its template, `?`/`[` globs can't be
// checked, and every line is in one sorted run.
#[test]
fn capture_dropins_map_an_instance_and_sort_every_line_together() {
    let dir = tmp::TmpDir::new("dropins-sorted");
    dropin(&dir.join(""), "b-job@.service");
    dropin(&dir.join(""), "d-old.service");
    dropin(&dir.join(""), "b-job@weekly.service"); // its template is listed
    let (report, out) = dropin_report(
        &[
            "b-job@nightly.service",
            "a-?.service",
            "c-gone.*",
            "e-[x].service",
        ],
        &dir.join(""),
    );
    assert!(report.ok(), "{out}");
    assert_eq!(
        out,
        [
            "  warn: unit capture: can't check pattern a-?.service",
            "  ok: unit capture: b-job@.service has its drop-in",
            "  warn: unit capture: c-gone.service has no zz-unit-capture.conf drop-in, so its failures carry no journal",
            "  warn: unit capture: d-old.service has a drop-in but no module lists it",
            "  warn: unit capture: can't check pattern e-[x].service\n",
        ]
        .join("\n")
    );
}

// wiring (units span hosts): doctor checks only the globs that
// name a unit file on its own host.
#[test]
fn capture_dropins_check_only_this_hosts_units() {
    let (etc, lib) = (tmp::TmpDir::new("units-etc"), tmp::TmpDir::new("units-lib"));
    // A drop-in folder alone isn't a unit file: the unit may be another host's.
    std::fs::create_dir_all(etc.join("certpull.service.d")).unwrap();
    for (d, f) in [
        (&etc, "archiver@.service"),
        (&lib, "caa-check.service"),
        (&lib, "caa-check.timer"),
    ] {
        std::fs::write(d.join(f), "[Unit]\n").unwrap();
    }
    let globs: Vec<String> = [
        "archiver@*.service",
        "archiver@pull.service",
        "caa-check.*",
        "certpull.*",
        "mi-*.service",
        "mi-tests.service",
        "odd-?.service",
    ]
    .iter()
    .map(|g| g.to_string())
    .collect();
    assert_eq!(
        doctor::local_unit_globs(
            &globs,
            &[&etc.join(""), &lib.join(""), &etc.join("no-such")]
        ),
        [
            "archiver@*.service",
            "archiver@pull.service",
            "caa-check.*",
            "odd-?.service"
        ]
    );
}

/// with `[sign_in]` set, a bind that is not loopback warns.
#[tokio::test]
async fn doctor_warns_on_a_non_loopback_bind_beside_sign_in() {
    let (_server, mut cfg) = setup("bind").await;
    cfg.sign_in = Some(config::SignInConfig {
        socket: "/run/curlew/web.sock".into(),
        user: "alice".into(),
        url: "https://curlew.home.example.net".into(),
    });
    let warns = |cfg: &Config| {
        let cfg = cfg.clone();
        async move { doctor::run(&cfg).await.unwrap().render() }
    };
    cfg.bind = "0.0.0.0:8787".into();
    let out = warns(&cfg).await;
    assert!(out.contains("bind is 0.0.0.0:8787, not loopback"), "{out}");
    for b in ["127.0.0.1:8787", "[::1]:8787", "localhost:8787"] {
        cfg.bind = b.into();
        let out = warns(&cfg).await;
        assert!(!out.contains("not loopback"), "{b}: {out}");
    }
}
