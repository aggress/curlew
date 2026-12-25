// Integration tests for config: full-fixture parsing, Dur handling,
// missing-optional defaults, and error cases.
#[path = "mods/config.rs"]
mod config;
#[path = "common/tmp.rs"]
mod tmp;

use std::path::PathBuf;

use config::{Config, Dur, Severity};

fn dur(s: &str) -> Dur {
    Dur::try_from(s.to_string()).unwrap()
}

// the TmpDir is returned so the caller holds it until the test ends;
// dropping it earlier would delete the config file mid-test.
fn fixture() -> (tmp::TmpDir, PathBuf) {
    let dir = tmp::TmpDir::new("cfg-fixture");
    let p = dir.join("config.toml");
    let text = std::fs::read_to_string("tests/fixtures/config.toml").unwrap();
    std::fs::write(&p, text).unwrap();
    (dir, p)
}

#[test]
fn full_fixture_parses() {
    let (_dir, p) = fixture();
    let cfg = Config::load(&p).unwrap();
    assert_eq!(cfg.bind, "127.0.0.1:18099");
    assert_eq!(cfg.public_url, "http://10.0.0.20:8080");
    assert_eq!(cfg.data_dir, PathBuf::from("/tmp/curlew-fixture-data"));

    assert_eq!(cfg.poll.cadence.secs(), 30);
    assert_eq!(cfg.poll.max_queries_per_pass, 64);

    assert_eq!(cfg.backends.metrics, "http://127.0.0.1:9090");
    assert_eq!(cfg.backends.metrics_auth.as_deref(), Some("user:pass"));
    assert!(cfg.backends.logs.is_none());
    assert!(cfg.backends.traces.is_none());

    assert_eq!(cfg.discovery.refresh.secs(), 5 * 60);
    assert_eq!(cfg.discovery.service_label, "service");
    assert_eq!(cfg.discovery.instance_label, "instance");
    assert_eq!(
        cfg.discovery.host_jobs,
        vec!["node".to_string(), "node-2".to_string()]
    );
    assert_eq!(cfg.discovery.stale_grace.secs(), 10 * 60);
    assert_eq!(cfg.discovery.stale_visible_days, 7);

    assert_eq!(cfg.alerts.default_for.secs(), 2 * 60);
    assert_eq!(cfg.alerts.min_samples, 20.0);
    assert_eq!(cfg.alerts.repeat_interval.secs(), 4 * 3600);
    assert_eq!(cfg.alerts.on_ack, config::OnAck::Suppress);

    // ack repeat semantics — default suppress; the
    // fixture's "suppress" parses; "continue" parses.
    assert_eq!(Config::default().alerts.on_ack, config::OnAck::Suppress);
    let (_dir, p) = fixture_with("[alerts]\non_ack = \"continue\"\n");
    let c = Config::load(&p).unwrap();
    assert_eq!(c.alerts.on_ack, config::OnAck::Continue);
    assert_eq!(cfg.alerts.backend_stale_after.secs(), 5 * 60);
    assert_eq!(cfg.alerts.event_retention.secs(), 90 * 24 * 3600);

    // the admin socket and the default token budget.
    assert_eq!(
        cfg.admin_socket(),
        PathBuf::from("/tmp/curlew-fixture-admin.sock")
    );
    assert_eq!(cfg.agents.default_budget_per_min, 42);
    // the agent-facing base URL, distinct from the tailnet public_url.
    assert_eq!(cfg.agents.public_url, "http://web1:8787");
    assert_eq!(cfg.agent_base_url(), "http://web1:8787");
    assert_eq!(
        Config::default().admin_socket(),
        PathBuf::from("./data/admin.sock")
    );
    assert_eq!(Config::default().agents.default_budget_per_min, 60);

    assert_eq!(cfg.pushover.app_token, "app-token");
    assert_eq!(cfg.pushover.users, vec!["u1".to_string(), "u2".to_string()]);
    assert_eq!(cfg.pushover.device, "pager");
    assert_eq!(cfg.pushover.page_priority, 1);

    // channels + per-rule / per-entity routes
    assert_eq!(
        cfg.notifications.default_channels,
        vec!["pushover".to_string()]
    );
    assert_eq!(
        cfg.notifications.webhook.as_ref().unwrap().url,
        "http://127.0.0.1:9099/hook"
    );
    assert_eq!(
        cfg.notifications.slack.as_ref().unwrap().webhook_url,
        "http://127.0.0.1:9099/slack"
    );
    // [[services]] with ingress and produced-at clock.
    assert_eq!(cfg.services.len(), 1);
    assert_eq!(cfg.services[0].ingress, config::Ingress::Relay);
    assert!(cfg
        .produced_at("shop")
        .unwrap()
        .contains("mi_metrics_generated_timestamp_seconds"));
    assert!(cfg.produced_at("scorer").is_none());
    // the scheduled profile and its series parse.
    assert_eq!(cfg.services[0].profile, config::Profile::Scheduled);
    let sc = cfg.services[0].schedule.as_ref().unwrap();
    assert_eq!(sc.budget.map(|b| b.secs()), Some(5400));
    assert_eq!(sc.stage_label, "stage");
    // event sources parse, with their classes.
    let ev = &cfg.services[0].events;
    assert_eq!(ev.len(), 2);
    assert_eq!(ev[0].class, config::EventClass::Run);
    // status is the raw per-stage codes; deploy joins the sha in.
    assert!(!ev[0].status.as_deref().unwrap().contains("bool"));
    assert_eq!(ev[1].class, config::EventClass::Deploy);
    assert_eq!(ev[1].label.as_deref(), Some("sha"));
    // [hosts] parses; the service's units section
    // parses with its expect cadence.
    assert!(cfg.hosts.unit_failed_rule);
    let u = cfg.services[0]
        .units
        .as_ref()
        .expect("[services.units] parsed");
    assert_eq!(
        u.r#match,
        vec!["mi-*.service".to_string(), "mi-*.timer".to_string()]
    );
    assert_eq!(
        u.expect.get("mi-backup.timer").map(|d| d.secs()),
        Some(86_400)
    );
    let mail = cfg.notifications.email.as_ref().unwrap();
    assert_eq!(mail.command, vec!["sendmail", "-t", "-i"]);
    assert_eq!(mail.to, "ops@example.com");
    assert_eq!(
        cfg.notifications
            .routes
            .get("host.temp.high")
            .unwrap()
            .channels,
        vec!["webhook".to_string(), "slack".to_string()]
    );
    assert_eq!(
        cfg.notifications.routes.get("web1").unwrap().channels,
        vec!["email".to_string()]
    );
}

#[test]
fn full_fixture_rule_with_for_override() {
    let (_dir, p) = fixture();
    let cfg = Config::load(&p).unwrap();
    // Two user rules, plus the built-in liveness and relay-gap rules the
    // fixture's relayed service implies (stale severity default warn)
    // the unit-failed host rule the fixture's [hosts] turns on and
    // the units rule its [services.units] implies.
    // the fixture's one job synthesises its warn rule.
    assert_eq!(cfg.alerts.rules.len(), 7);
    assert!(cfg.alerts.rules.iter().any(|r| r.id == "curlew.units.shop"));
    assert!(
        cfg.alerts
            .rules
            .iter()
            .any(|r| r.id == "curlew.job.shop.nightly-backup"),
        "job rule: {:?}",
        cfg.alerts.rules.iter().map(|r| &r.id).collect::<Vec<_>>()
    );
    let alive = &cfg.alerts.rules[2];
    assert_eq!(alive.id, "curlew.alive.shop");
    assert_eq!(alive.severity, Severity::Page);
    assert_eq!(alive.expr, "(mi_daemon_up{service=\"{entity}\"}) == bool 0");
    let built_in = &cfg.alerts.rules[3];
    assert_eq!(built_in.id, "curlew.relay_stale.shop");
    assert_eq!(built_in.severity, Severity::Warn);
    // the fixture's job rule sits between the units rule and the
    // host rule, so this one is found by id, not index.
    let uf = cfg
        .alerts
        .rules
        .iter()
        .find(|r| r.id == "curlew.host.unit_failed")
        .expect("unit-failed rule");
    assert_eq!(uf.id, "curlew.host.unit_failed");
    assert_eq!(uf.entity, "__host__");
    assert_eq!(uf.severity, Severity::Warn);
    assert!(uf.expr.is_empty(), "evaluated by the poller, not a query");
    let r = &cfg.alerts.rules[0];
    assert_eq!(r.id, "host.cpu.high");
    assert_eq!(r.entity, "__host__");
    assert_eq!(r.severity, Severity::Warn);
    assert_eq!(r.for_duration, Some(Dur::from_secs(300)));
    assert!(r.expr.contains("node_cpu_seconds_total"));
    let s = &cfg.alerts.rules[1];
    assert_eq!(s.entity, "__service__");
    assert_eq!(s.severity, Severity::Page);
    // unit is optional; present on the p95 rule, absent on the cpu rule.
    assert_eq!(s.unit.as_deref(), Some("ms"));
    assert!(r.unit.is_none());
    assert_eq!(s.for_duration, None); // no `for` key -> default_for applies at runtime
                                      // An honest low-traffic guard is opt-in per rule.
    assert!(
        r.samples_expr.is_none(),
        "rule without samples_expr leaves the guard off"
    );
    assert!(s
        .samples_expr
        .as_deref()
        .unwrap()
        .contains("http_server_request_duration_seconds_count"));
}

#[test]
fn rule_without_for_keeps_none() {
    let text = r#"
bind = "127.0.0.1:1"
[[alerts.rules]]
id = "r1"
summary = "s"
description = "d"
expr = "up"
entity = "x"
severity = "page"
"#;
    let cfg: Config = toml::from_str(text).unwrap();
    assert_eq!(cfg.alerts.rules[0].for_duration, None);
    assert_eq!(cfg.alerts.rules[0].severity, Severity::Page);
    assert!(
        cfg.alerts.rules[0].samples_expr.is_none(),
        "samples_expr is optional and defaults to off"
    );
}

#[test]
fn missing_optionals_take_defaults() {
    // An empty file parses; everything falls back to Config::default().
    let (_dir, p) = fixture_with("");
    let cfg = Config::load(&p).unwrap();
    let d = Config::default();
    assert_eq!(cfg.bind, d.bind);
    assert_eq!(cfg.bind, "127.0.0.1:8080", "loopback unless configured");
    assert_eq!(cfg.poll.cadence.secs(), d.poll.cadence.secs());
    assert_eq!(cfg.backends.metrics, d.backends.metrics);
    assert!(cfg.backends.metrics_auth.is_none());
    assert!(cfg.backends.logs.is_none());
    assert_eq!(cfg.discovery.refresh.secs(), d.discovery.refresh.secs());
    assert_eq!(cfg.discovery.host_jobs, vec!["node".to_string()]);
    assert_eq!(cfg.alerts.default_for.secs(), d.alerts.default_for.secs());
    assert!(cfg.alerts.rules.is_empty());
    assert!(cfg.pushover.app_token.is_empty());
    assert!(cfg.pushover.users.is_empty());
}

fn fixture_with(text: &str) -> (tmp::TmpDir, PathBuf) {
    // One file per call: tests run in parallel, and a shared path let one
    // test read another's config (a flaky missing_optionals_take_defaults).
    let dir = tmp::TmpDir::new("cfg-mini");
    let p = dir.join("mini.toml");
    std::fs::write(&p, text).unwrap();
    (dir, p)
}

#[test]
fn agent_base_url_falls_back_to_public_url() {
    // empty agents.public_url = the top-level public_url.
    let mut cfg = Config {
        public_url: "http://10.0.0.20:8080".into(),
        ..Default::default()
    };
    assert_eq!(cfg.agent_base_url(), "http://10.0.0.20:8080");
    // A trailing '/' is stripped.
    cfg.agents.public_url = "http://web1:8787/".into();
    assert_eq!(cfg.agent_base_url(), "http://web1:8787");
    assert_eq!(Config::default().agent_base_url(), "");
}

#[test]
fn dur_parses_secs_mins_hours_days() {
    assert_eq!(dur("90s").secs(), 90);
    assert_eq!(dur("5m").secs(), 300);
    assert_eq!(dur("2h").secs(), 7200);
    assert_eq!(dur("90d").secs(), 90 * 24 * 3600);
    assert_eq!(dur("1m30s").secs(), 90);
    // round-trip through its string form
    assert_eq!(String::from(Dur::from_secs(90)), "1m 30s");
}

#[test]
fn discovery_grace_must_cover_two_refreshes() {
    // last_seen advances only on discovery refresh, so a healthy
    // entity must never look stale between refreshes.
    let (_bad_dir, bad) = fixture_with(
        r#"
[discovery]
refresh = "15m"
stale_grace = "10m"
"#,
    );
    let err = Config::load(&bad).unwrap_err().to_string();
    assert!(err.contains("stale_grace"), "unexpected error: {err}");

    let (_ok_dir, ok) = fixture_with(
        r#"
[discovery]
refresh = "5m"
stale_grace = "10m"
"#,
    );
    Config::load(&ok).unwrap();
}

#[test]
fn dur_rejects_garbage() {
    assert!(Dur::try_from("banana".to_string()).is_err());
    assert!(Dur::try_from(String::new()).is_err());
}

#[test]
fn bad_values_error() {
    let cases = [
        (r#"cadence = "5s""#, "dur in the wrong section"),
        (
            r#"[poll]
cadence = "not-a-dur""#,
            "bad dur",
        ),
        (
            r#"[poll]
max_queries_per_pass = -1"#,
            "negative usize",
        ),
        (
            r#"[alerts]
min_samples = "lots""#,
            "wrong type",
        ),
        (
            r#"[backends]
metrics = "http://x"
bogus = 1"#,
            "unknown field",
        ),
        (
            r#"[[alerts.rules]]
id = "r"
summary = "s"
description = "d"
expr = "e"
entity = "x"
severity = "loud""#,
            "bad severity",
        ),
    ];
    for (text, label) in cases {
        let err = toml::from_str::<Config>(text).expect_err(label);
        let _ = err.to_string(); // surfaces a readable message
    }
}

#[test]
fn relay_without_produced_at_is_rejected() {
    let dir = tmp::TmpDir::new("cfg-relay");
    let p = dir.join("c.toml");
    std::fs::write(&p, "[[services]]\nname = \"x\"\ningress = \"relay\"\n").unwrap();
    let err = config::Config::load(&p).unwrap_err().to_string();
    assert!(err.contains("needs produced_at"), "{err}");
}

#[test]
fn secrets_from_env_or_file() {
    // each secret comes from the plain env var (except
    // CURLEW_METRICS_AUTH) or
    // the file named by <NAME>_FILE. The env lookup is injected, so no
    // process variable is set and these cases cannot race the other tests
    // in this binary (the full fixture asserts the pushover values).
    let dir = tmp::TmpDir::new("cfg-secrets");
    let write = |name: &str, content: &str| -> String {
        let p = dir.path().join(name);
        std::fs::write(&p, content).unwrap();
        p.to_string_lossy().into_owned()
    };
    let fake = |vars: Vec<(&'static str, String)>| -> Box<dyn Fn(&str) -> Option<String>> {
        Box::new(move |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone()))
    };
    let token_file = write("token", "dummy-secret-123\n");
    let spaced_file = write("spaced", "  keep  \n");
    let crlf_file = write("crlf", "v2\r\n");
    let empty_file = write("empty", "\n");
    let users_file = write("users", "u1, u2\n");
    let twice_file = write("twice", "dummy-secret-123\n\n");
    let app_file = write("app", "app-tok\n");
    let info_file = write("info", "info-tok\n");
    let metrics_file = write("metrics", "metrics-tok\n");
    let (_dir, p) = fixture();

    // The plain env var keeps working.
    let cfg = Config::load_env(
        &p,
        None,
        &fake(vec![("CURLEW_DEPLOY_TOKEN", "from-env".into())]),
    )
    .unwrap();
    assert_eq!(cfg.events.deploy_token, "from-env");

    // A _FILE value is used: one trailing newline stripped, inner spaces
    // kept; \r\n counts as one newline.
    let cfg = Config::load_env(
        &p,
        None,
        &fake(vec![("CURLEW_DEPLOY_TOKEN_FILE", token_file.clone())]),
    )
    .unwrap();
    assert_eq!(cfg.events.deploy_token, "dummy-secret-123");
    let cfg = Config::load_env(
        &p,
        None,
        &fake(vec![("CURLEW_DEPLOY_TOKEN_FILE", spaced_file.clone())]),
    )
    .unwrap();
    assert_eq!(cfg.events.deploy_token, "  keep  ");
    let cfg = Config::load_env(
        &p,
        None,
        &fake(vec![("CURLEW_DEPLOY_TOKEN_FILE", crlf_file.clone())]),
    )
    .unwrap();
    assert_eq!(cfg.events.deploy_token, "v2");

    // Each token reaches its own field.
    let cfg = Config::load_env(
        &p,
        None,
        &fake(vec![
            ("CURLEW_PUSHOVER_APP_TOKEN_FILE", app_file),
            ("CURLEW_PUSHOVER_INFO_APP_TOKEN_FILE", info_file),
            ("CURLEW_METRICS_AUTH_FILE", metrics_file),
        ]),
    )
    .unwrap();
    assert_eq!(cfg.pushover.app_token, "app-tok");
    assert_eq!(cfg.pushover.info_app_token, "info-tok");
    // it replaces the fixture's TOML metrics_auth.
    assert_eq!(cfg.backends.metrics_auth.as_deref(), Some("metrics-tok"));
    // …and only from a file: the plain variable is refused, even empty.
    let err = Config::load_env(
        &p,
        None,
        &fake(vec![("CURLEW_METRICS_AUTH", String::new())]),
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("unset it and use CURLEW_METRICS_AUTH_FILE"),
        "{err}"
    );

    // Only one trailing newline is stripped: a second makes the value span
    // two lines, which is refused without showing it.
    let err_lines = Config::load_env(
        &p,
        None,
        &fake(vec![("CURLEW_DEPLOY_TOKEN_FILE", twice_file.clone())]),
    )
    .unwrap_err()
    .to_string();
    assert!(
        err_lines.contains("more than one line") && err_lines.contains(&twice_file),
        "{err_lines}"
    );

    // USERS via _FILE: the usual comma split.
    let cfg = Config::load_env(
        &p,
        None,
        &fake(vec![("CURLEW_PUSHOVER_USERS_FILE", users_file)]),
    )
    .unwrap();
    assert_eq!(cfg.pushover.users, vec!["u1".to_string(), "u2".to_string()]);

    // An unreadable path: the error names the variable and the path.
    let bad_path = "/nonexistent/curlew-secret-file";
    let err_unreadable = Config::load_env(
        &p,
        None,
        &fake(vec![(
            "CURLEW_PUSHOVER_APP_TOKEN_FILE",
            bad_path.to_string(),
        )]),
    )
    .unwrap_err()
    .to_string();
    assert!(
        err_unreadable.contains("CURLEW_PUSHOVER_APP_TOKEN") && err_unreadable.contains(bad_path),
        "{err_unreadable}"
    );

    // A file whose only content is the newline: an empty value, and the
    // error names the variable and the path.
    let err_empty = Config::load_env(
        &p,
        None,
        &fake(vec![(
            "CURLEW_PUSHOVER_INFO_APP_TOKEN_FILE",
            empty_file.clone(),
        )]),
    )
    .unwrap_err()
    .to_string();
    assert!(
        err_empty.contains("CURLEW_PUSHOVER_INFO_APP_TOKEN") && err_empty.contains(&empty_file),
        "{err_empty}"
    );

    // Both set: the error names both variables and never the value, which
    // is in the (existing) file.
    let err_both = Config::load_env(
        &p,
        None,
        &fake(vec![
            ("CURLEW_DEPLOY_TOKEN", "dummy-secret-123".to_string()),
            ("CURLEW_DEPLOY_TOKEN_FILE", token_file.clone()),
        ]),
    )
    .unwrap_err()
    .to_string();
    assert!(
        err_both.contains("CURLEW_DEPLOY_TOKEN") && err_both.contains("CURLEW_DEPLOY_TOKEN_FILE"),
        "{err_both}"
    );

    for e in [&err_lines, &err_both] {
        assert!(
            !e.contains("dummy-secret-123"),
            "no secret in the error: {e}"
        );
    }
}

#[test]
fn rules_dir_files_are_merged_in_name_order() {
    let dir = tmp::TmpDir::new("cfg-rulesdir");
    std::fs::create_dir_all(dir.path().join("rules.d")).unwrap();
    let rule = |id: &str| {
        format!("[[rules]]\nid = \"{id}\"\nentity = \"x\"\nseverity = \"warn\"\nsummary = \"s\"\ndescription = \"d\"\nexpr = \"up\"\n")
    };
    std::fs::write(dir.path().join("rules.d/b.toml"), rule("from_b")).unwrap();
    std::fs::write(dir.path().join("rules.d/a.toml"), rule("from_a")).unwrap();
    std::fs::write(dir.path().join("rules.d/ignored.txt"), "not toml").unwrap();
    let cfg_path = dir.path().join("c.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "[alerts]\nrules_dir = \"{}\"\n",
            dir.path().join("rules.d").display()
        ),
    )
    .unwrap();
    let cfg = Config::load(&cfg_path).unwrap();
    let ids: Vec<&str> = cfg.alerts.rules.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["from_a", "from_b"]);
    std::fs::write(
        dir.path().join("rules.d/c.toml"),
        "[[rules]]\nid = \"bad\"\n",
    )
    .unwrap();
    let err = Config::load(&cfg_path).unwrap_err().to_string();
    assert!(err.contains("c.toml"), "the bad file is named: {err}");
}

#[test]
fn units_parse_from_a_module() {
    // the module's [service.units] section is the
    // same shape as a [[services]] entry's, and the rule is opt-in off by
    // default.
    assert!(
        !Config::default().hosts.unit_failed_rule,
        "unit-failed rule is opt-in"
    );
    let m = r#"
[module]
service = "mi"

[service]
ingress = "scrape"

[service.units]
match = ["mi-*.service"]
expect = { "mi-backup.timer" = "24h" }
"#;
    let (_dir, p) = modules_fixture("cfg-units-mod", &[("mi.toml", m)], "");
    let cfg = Config::load(&p).unwrap();
    let s = cfg
        .services
        .iter()
        .find(|s| s.name == "mi")
        .expect("the module's [service] entry");
    let u = s.units.as_ref().expect("[service.units] parsed");
    assert_eq!(u.r#match, vec!["mi-*.service".to_string()]);
    assert_eq!(
        u.expect.get("mi-backup.timer").map(|d| d.secs()),
        Some(86_400)
    );
    // declaring units implies the service's warn rule…
    assert!(u.alert, "alert defaults to true");
    let r = cfg
        .alerts
        .rules
        .iter()
        .find(|r| r.id == "curlew.units.mi")
        .expect("curlew.units.mi synthesised");
    assert_eq!(r.entity, "mi");
    assert_eq!(
        cfg.owner_of(r, "mi"),
        "mi",
        "the service's project hears its units"
    );
    assert_eq!(r.severity, Severity::Warn);
    assert_eq!(
        cfg.expected_timers_regex().as_deref(),
        Some("mi-backup\\.timer")
    );
    // …and `alert = false` opts out.
    let m_off = m.replace("expect =", "alert = false\nexpect =");
    let (_dir2, p2) = modules_fixture("cfg-units-mod-off", &[("mi.toml", &m_off)], "");
    let cfg2 = Config::load(&p2).unwrap();
    assert!(cfg2.alerts.rules.iter().all(|r| r.id != "curlew.units.mi"));
    assert_eq!(cfg2.expected_timers_regex(), None);
}

#[test]
fn units_unknown_key_is_rejected() {
    // deny_unknown_fields on UnitsConfig and on [hosts].
    let text = r#"
bind = "127.0.0.1:1"
[[services]]
name = "mi"
[services.units]
match = ["mi-*.service"]
bogus = 1
"#;
    let err: toml::de::Error = toml::from_str::<Config>(text).unwrap_err();
    assert!(err.to_string().contains("bogus"), "{err}");
    let text = r#"
bind = "127.0.0.1:1"
[hosts]
unit_failed_rule = true
bogus = 1
"#;
    let err: toml::de::Error = toml::from_str::<Config>(text).unwrap_err();
    assert!(err.to_string().contains("bogus"), "{err}");
}

// --- jobs ----------------------------------------------

#[test]
fn jobs_parse_from_a_module_and_synthesise_the_rule() {
    // The module maps the job's own metric names; the poller keeps no
    // job-specific code. The rule id is the job's name, slugified.
    let m = r#"
[module]
service = "mi"

[service]
ingress = "scrape"

[[service.jobs]]
name = "nightly backup to web1"
every = "24h"
last_success = 'mi_mirror_last_success_timestamp_seconds{service="{entity}"}'
bytes = 'mi_mirror_bytes{service="{entity}"}'
verified = 'mi_mirror_verified{service="{entity}"}'
"#;
    let (_dir, p) = modules_fixture("cfg-jobs-mod", &[("mi.toml", m)], "");
    let cfg = Config::load(&p).unwrap();
    let s = cfg
        .services
        .iter()
        .find(|s| s.name == "mi")
        .expect("the module's [service] entry");
    let j = s.jobs.first().expect("[[service.jobs]] parsed");
    assert_eq!(j.name, "nightly backup to web1");
    assert_eq!(j.every.secs(), 86_400);
    assert!(j.bytes.is_some() && j.items.is_none() && j.verified.is_some());
    assert!(j.alert, "alert defaults to true");
    let r = cfg
        .alerts
        .rules
        .iter()
        .find(|r| r.id == "curlew.job.mi.nightly-backup-to-web1")
        .expect("the job rule is synthesised");
    assert_eq!(r.entity, "mi");
    assert_eq!(r.severity, Severity::Warn);
    assert!(r.expr.is_empty(), "evaluated by the poller, not a query");
    // `alert = false` opts out of the rule but keeps the card row.
    let m_off = m.replace("[[service.jobs]]\n", "[[service.jobs]]\nalert = false\n");
    let (_dir2, p2) = modules_fixture("cfg-jobs-mod-off", &[("mi.toml", &m_off)], "");
    let cfg2 = Config::load(&p2).unwrap();
    assert!(cfg2.services[0].jobs.len() == 1, "the job still parses");
    assert!(cfg2
        .alerts
        .rules
        .iter()
        .all(|r| !r.id.starts_with("curlew.job.")));
}

#[test]
fn jobs_are_validated() {
    // A job needs a name to be named in its sentence, a last_success to be
    // watched, and its name must not repeat in the service.
    let err = |tag: &str, text: &str| -> String {
        let dir = tmp::TmpDir::new(tag);
        let p = dir.path().join("c.toml");
        std::fs::write(&p, format!("bind = \"127.0.0.1:1\"\n{text}")).unwrap();
        Config::load(&p).unwrap_err().to_string()
    };
    let e = err(
        "cfg-job-name",
        "[[services]]\nname = \"mi\"\n[[services.jobs]]\nname = \" \"\nevery = \"24h\"\nlast_success = 'x'\n",
    );
    assert!(e.contains("empty name"), "{e}");
    let e = err(
        "cfg-job-dup",
        "[[services]]\nname = \"mi\"\n[[services.jobs]]\nname = \"backup\"\nevery = \"24h\"\nlast_success = 'x'\n[[services.jobs]]\nname = \"backup\"\nevery = \"12h\"\nlast_success = 'y'\n",
    );
    assert!(e.contains("declared twice"), "{e}");
    let e = err(
        "cfg-job-nolast",
        "[[services]]\nname = \"mi\"\n[[services.jobs]]\nname = \"backup\"\nevery = \"24h\"\nlast_success = ''\n",
    );
    assert!(e.contains("empty last_success"), "{e}");
}

#[test]
fn unit_glob_matches_plain_stars() {
    let g = config::unit_glob_match;
    assert!(g("mi-*.service", "mi-backup.service"));
    assert!(g("mi-*.service", "mi-backup-x.service"));
    assert!(!g("mi-*.service", "mi-backup.timer"));
    assert!(g("*.timer", "mi-backup.timer"));
    assert!(g("mi-backup.service", "mi-backup.service"));
    assert!(!g("mi-backup.service", "mi-backupx.service"));
    assert!(g("*", "anything.at.all"));
    assert!(!g("", "x"));
}

// modules_dir fixtures.
fn module_rule(id: &str, entity: &str) -> String {
    format!("[[rules]]\nid = \"{id}\"\nentity = \"{entity}\"\nseverity = \"warn\"\nsummary = \"s\"\ndescription = \"d\"\nexpr = \"up\"\n")
}

fn module_toml(service: &str, body: &str) -> String {
    format!("[module]\nservice = \"{service}\"\n\n{body}\n")
}

/// A TmpDir with a `modules.d/` (files in `files`) and a `c.toml` pointing
/// `modules_dir` at it; extra is appended to `c.toml`.
fn modules_fixture(tag: &str, files: &[(&str, &str)], extra: &str) -> (tmp::TmpDir, PathBuf) {
    let dir = tmp::TmpDir::new(tag);
    let mdir = dir.path().join("modules.d");
    std::fs::create_dir_all(&mdir).unwrap();
    for (name, text) in files {
        std::fs::write(mdir.join(name), text).unwrap();
    }
    let p = dir.path().join("c.toml");
    std::fs::write(
        &p,
        format!("modules_dir = \"{}\"\n{}", mdir.display(), extra),
    )
    .unwrap();
    (dir, p)
}

#[test]
fn modules_merge_in_name_order() {
    let a = module_toml(
        "alpha",
        &format!(
            "[service]\ningress = \"scrape\"\n\n{}",
            module_rule("alpha.r", "alpha")
        ),
    );
    let b = module_toml("beta", &module_rule("beta.r", "beta"));
    let (_dir, p) = modules_fixture("cfg-mods", &[("b.toml", &b), ("a.toml", &a)], "");
    let cfg = Config::load(&p).unwrap();
    assert_eq!(cfg.services.len(), 1);
    assert_eq!(cfg.services[0].name, "alpha");
    let ids: Vec<&str> = cfg.alerts.rules.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["alpha.r", "beta.r"]);
    assert_eq!(cfg.modules.len(), 2);
    assert_eq!(cfg.modules[0].service, "alpha");
    assert_eq!(cfg.modules[0].file, "a.toml");
    assert_eq!(
        (
            cfg.modules[0].services,
            cfg.modules[0].slos,
            cfg.modules[0].rules
        ),
        (1, 0, 1)
    );
    assert_eq!(
        (
            cfg.modules[1].services,
            cfg.modules[1].slos,
            cfg.modules[1].rules
        ),
        (0, 0, 1)
    );
}

#[test]
fn module_errors_name_the_file() {
    // two modules for the same service
    let (_d, p) = modules_fixture(
        "cfg-mods-dup-svc",
        &[
            ("a.toml", &module_toml("same", "")),
            ("b.toml", &module_toml("same", "")),
        ],
        "",
    );
    let err = Config::load(&p).unwrap_err().to_string();
    assert!(
        err.contains("b.toml") && err.contains("two modules"),
        "{err}"
    );

    // a module for a service that also has a [[services]] entry
    let (_d, p) = modules_fixture(
        "cfg-mods-clash",
        &[("m.toml", module_toml("clash", "").as_str())],
        "[[services]]\nname = \"clash\"\n",
    );
    let err = Config::load(&p).unwrap_err().to_string();
    assert!(
        err.contains("m.toml") && err.contains("move it into the module or remove the module"),
        "{err}"
    );

    // a slo id already defined (in curlew.toml)
    let (_d, p) = modules_fixture(
        "cfg-mods-dup-slo",
        &[("m.toml", &module_toml("x", "[[slos]]\nid = \"x.dup\"\nentity = \"x\"\nobjective = \"o\"\ndeadline = \"07:00\"\ntz = \"UTC\"\n"))],
        "[[slos]]\nid = \"x.dup\"\nentity = \"x\"\nobjective = \"o\"\ndeadline = \"07:00\"\ntz = \"UTC\"\n",
    );
    let err = Config::load(&p).unwrap_err().to_string();
    assert!(
        err.contains("m.toml") && err.contains("slo id \"x.dup\" already defined"),
        "{err}"
    );

    // a rule id already defined (in a rules_dir file)
    let dir = tmp::TmpDir::new("cfg-mods-dup-rule");
    let mdir = dir.path().join("modules.d");
    let rdir = dir.path().join("rules.d");
    std::fs::create_dir_all(&mdir).unwrap();
    std::fs::create_dir_all(&rdir).unwrap();
    std::fs::write(rdir.join("r.toml"), module_rule("x_dup", "x")).unwrap();
    std::fs::write(
        mdir.join("m.toml"),
        module_toml("x", &module_rule("x_dup", "x")),
    )
    .unwrap();
    let p = dir.path().join("c.toml");
    std::fs::write(
        &p,
        format!(
            "modules_dir = \"{}\"\n\n[alerts]\nrules_dir = \"{}\"\n",
            mdir.display(),
            rdir.display()
        ),
    )
    .unwrap();
    let err = Config::load(&p).unwrap_err().to_string();
    assert!(
        err.contains("m.toml")
            && err.contains("rule id \"x_dup\" for entity \"x\" already defined"),
        "{err}"
    );

    // an unknown key in the module (deny_unknown_fields)
    let (_d, p) = modules_fixture(
        "cfg-mods-badkey",
        &[("m.toml", &module_toml("x", "[service]\nbogus = 1"))],
        "",
    );
    let err = Config::load(&p).unwrap_err().to_string();
    assert!(err.contains("m.toml"), "the bad file is named: {err}");
}

// the module's id prefix — validation at load and the
// description suffix on a rule that keys on a foreign entity.
#[test]
fn module_prefix_is_accepted_and_defaults_to_the_service() {
    let a = module_toml("alpha", &module_rule("alpha.r", "alpha"));
    let b = module_toml(
        "beta",
        &format!("prefix = \"bee\"\n\n{}", module_rule("bee.r", "beta")),
    );
    let (_dir, p) = modules_fixture("cfg-mods-prefix", &[("a.toml", &a), ("b.toml", &b)], "");
    let cfg = Config::load(&p).unwrap();
    assert_eq!(
        cfg.modules[0].prefix, "alpha",
        "no prefix: the service names it"
    );
    assert_eq!(cfg.modules[1].prefix, "bee");
}

#[test]
fn module_prefix_must_be_lowercase_digits_and_dashes() {
    let long = format!("{}-", "a".repeat(32)); // 33 chars
    for (tag, p) in [
        ("cfg-mods-prefix-us", "mi_x"),
        ("cfg-mods-prefix-dot", "mi.x"),
        ("cfg-mods-prefix-upper", "Mi"),
        ("cfg-mods-prefix-long", long.as_str()),
    ] {
        let m = module_toml("mi", &format!("prefix = \"{p}\"\n"));
        let (_d, c) = modules_fixture(tag, &[("m.toml", &m)], "");
        let err = Config::load(&c).unwrap_err().to_string();
        assert!(
            err.contains("m.toml") && err.contains("must be 1-32 of a-z 0-9 -"),
            "{tag}: {err}"
        );
    }
}

#[test]
fn module_prefix_curlew_is_refused() {
    // An explicit prefix…
    let m = module_toml("mi", "prefix = \"curlew\"\n");
    let (_d, c) = modules_fixture("cfg-mods-prefix-own", &[("m.toml", &m)], "");
    let err = Config::load(&c).unwrap_err().to_string();
    assert!(
        err.contains("m.toml") && err.contains(r#"prefix "curlew" is Curlew's own"#),
        "{err}"
    );
    // …or a service named curlew with no prefix: the effective prefix is the service.
    let (_d, c) = modules_fixture(
        "cfg-mods-prefix-own-svc",
        &[("m.toml", module_toml("curlew", "").as_str())],
        "",
    );
    let err = Config::load(&c).unwrap_err().to_string();
    assert!(
        err.contains("m.toml") && err.contains(r#"prefix "curlew" is Curlew's own"#),
        "{err}"
    );
}

// a rule or SLO id outside the module's prefix fails the load,
// naming the file and the id; per-host copies of one id count once.
#[test]
fn an_id_outside_the_prefix_fails_the_load() {
    let rules = format!(
        "{}\n{}\n{}\n{}\n{}",
        module_rule("hot", "build1"),
        module_rule("hot", "db1"),
        module_rule("mix", "mi"),
        module_rule("mi", "mi"),
        module_rule("mi_ok", "mi")
    );
    let (_d, c) = modules_fixture(
        "cfg-mods-prefix-outside",
        &[("m.toml", &module_toml("mi", &rules))],
        "",
    );
    let err = Config::load(&c).unwrap_err().to_string();
    assert!(
        err.contains(r#"m.toml: id "hot" and 2 more not under prefix "mi""#),
        "{err}"
    );
    let slo = "[[slos]]\nid = \"nightly\"\nentity = \"mi\"\nobjective = \"o\"\ndeadline = \"07:00\"\ntz = \"UTC\"\n";
    let (_d, c) = modules_fixture(
        "cfg-mods-prefix-outside-slo",
        &[("m.toml", &module_toml("mi", slo))],
        "",
    );
    let err = Config::load(&c).unwrap_err().to_string();
    assert!(
        err.contains(r#"m.toml: id "nightly" not under prefix "mi""#),
        "{err}"
    );
}

#[test]
fn two_modules_cannot_share_a_prefix() {
    // Effective prefix: a is the service's own name, b's is its `prefix`.
    let a = module_toml("p", "");
    let b = module_toml("q", "prefix = \"p\"\n");
    let (_d, c) = modules_fixture(
        "cfg-mods-prefix-clash",
        &[("a.toml", &a), ("b.toml", &b)],
        "",
    );
    let err = Config::load(&c).unwrap_err().to_string();
    assert!(
        err.contains("b.toml") && err.contains(r#"prefix "p" is already taken by a.toml"#),
        "{err}"
    );
}

#[test]
fn a_rule_on_a_foreign_entity_says_which_module_it_is_from() {
    let m = format!(
        "{}\n{}",
        module_rule("mi.r", "other"),
        module_rule("mi.own", "mi")
    );
    let (_d, c) = modules_fixture(
        "cfg-mods-foreign",
        &[("m.toml", &module_toml("mi", &m))],
        "",
    );
    let cfg = Config::load(&c).unwrap();
    let r = cfg.alerts.rules.iter().find(|r| r.id == "mi.r").unwrap();
    assert_eq!(
        r.description, "d (rule from the mi module)",
        "the suffix, exactly once"
    );
    let own = cfg.alerts.rules.iter().find(|r| r.id == "mi.own").unwrap();
    assert_eq!(own.description, "d", "an own-entity rule is unchanged");
}

#[test]
fn module_only_service_equals_inline_service() {
    // The same service declared inline vs. in a module must yield the same
    // merged service entry, so a module is data, not a different dial.
    let fields = r#"ingress = "relay"
produced_at = 'max(mi_ts{service="{entity}"})'
stale_severity = "page"
profile = "scheduled""#;
    let sched = r#"last_run = 'mi_last_run{service="{entity}"}'"#;
    let (_a_dir, inline_p) = modules_fixture(
        "cfg-mods-inline",
        &[],
        &format!("[[services]]\nname = \"mi\"\n{fields}\n\n[services.schedule]\n{sched}\n"),
    );
    let (_b_dir, mod_p) = modules_fixture(
        "cfg-mods-module",
        &[(
            "mi.toml",
            &module_toml(
                "mi",
                &format!("[service]\n{fields}\n\n[service.schedule]\n{sched}"),
            ),
        )],
        "",
    );
    let inline = Config::load(&inline_p).unwrap();
    let modular = Config::load(&mod_p).unwrap();
    assert_eq!(
        serde_json::to_value(&inline.services).unwrap(),
        serde_json::to_value(&modular.services).unwrap()
    );
}

#[test]
fn no_modules_dir_keeps_today_behaviour() {
    let (_dir, p) = fixture(); // the full fixture has no modules_dir
    let cfg = Config::load(&p).unwrap();
    assert_eq!(cfg.modules_dir, None);
    assert!(cfg.modules.is_empty());
}

// review: generated rule files carry one copy per host under the same
// rule id (shop's shop_disk_critical on build1 and db1); a module
// with such copies loads, and the key that must be unique is (id, entity).
#[test]
fn module_rules_may_repeat_an_id_across_entities() {
    let dir = tmp::TmpDir::new("cfg-mods-per-host");
    let mdir = dir.path().join("modules.d");
    std::fs::create_dir_all(&mdir).unwrap();
    let rules = format!(
        "{}\n{}",
        module_rule("svc-x_disk", "build1"),
        module_rule("svc-x_disk", "db1")
    );
    std::fs::write(mdir.join("m.toml"), module_toml("svc-x", &rules)).unwrap();
    let p = dir.path().join("c.toml");
    std::fs::write(&p, format!("modules_dir = \"{}\"\n", mdir.display())).unwrap();
    let cfg = Config::load(&p).unwrap();
    let n = cfg
        .alerts
        .rules
        .iter()
        .filter(|r| r.id == "svc-x_disk")
        .count();
    assert_eq!(n, 2, "both per-host copies load");

    // …but the same (id, entity) twice in one module is an error naming it.
    let dup = format!(
        "{}\n{}",
        module_rule("svc-x_disk", "build1"),
        module_rule("svc-x_disk", "build1")
    );
    std::fs::write(mdir.join("m.toml"), module_toml("svc-x", &dup)).unwrap();
    let err = Config::load(&p).unwrap_err().to_string();
    assert!(
        err.contains("m.toml")
            && err.contains("rule id \"svc-x_disk\" for entity \"build1\" already defined"),
        "{err}"
    );
}

#[test]
fn alive_for_sets_the_liveness_rule_for() {
    // a module's [service] alive_for is the built-in liveness
    // rule's `for`; without it the rule keeps default_for (None here).
    let m = r#"
[module]
service = "mi"

[service]
alive = 'mi_daemon_up{service="{entity}"}'
alive_for = "5m"
"#;
    let (_dir, p) = modules_fixture("cfg-alive-for", &[("mi.toml", m)], "");
    let cfg = Config::load(&p).unwrap();
    let r = cfg
        .alerts
        .rules
        .iter()
        .find(|r| r.id == "curlew.alive.mi")
        .expect("liveness rule");
    assert_eq!(r.for_duration.map(|d| d.secs()), Some(300));
    let m2 = m.replace("alive_for = \"5m\"\n", "");
    let (_dir2, p2) = modules_fixture("cfg-alive-for-unset", &[("mi.toml", &m2)], "");
    let cfg2 = Config::load(&p2).unwrap();
    let r2 = cfg2
        .alerts
        .rules
        .iter()
        .find(|r| r.id == "curlew.alive.mi")
        .expect("liveness rule");
    assert_eq!(r2.for_duration, None, "unset: default_for applies");
}

#[test]
fn report_section_parses_and_is_validated() {
    // [service.report] in a module; defaults; the built-in rule.
    let m = r#"
[module]
service = "mi"

[service.report]
match = '_stream:{host.name="db1"} _SYSTEMD_UNIT:="mi-metrics.service"'
facts = ["mi/1", "mi/0"]
"#;
    let logs = "[backends]\nlogs = \"http://127.0.0.1:9428\"\n";
    let (_d, p) = modules_fixture("cfg-report", &[("mi.toml", m)], logs);
    let cfg = Config::load(&p).unwrap();
    let r = cfg
        .services
        .iter()
        .find(|s| s.name == "mi")
        .unwrap()
        .report
        .as_ref()
        .unwrap();
    assert_eq!(r.max_age.secs(), 1200);
    assert_eq!(r.contract, vec!["status/1".to_string()]);
    assert_eq!(r.facts, vec!["mi/1".to_string(), "mi/0".to_string()]);
    let rule = cfg
        .alerts
        .rules
        .iter()
        .find(|r| r.id == "curlew.report.mi")
        .expect("report rule");
    assert_eq!(rule.severity, Severity::Warn);
    // A contract version this Curlew does not read is a load error (§5).
    let bad = m.replace("facts =", "contract = [\"status/2\"]\nfacts =");
    let (_d2, p2) = modules_fixture("cfg-report-v2", &[("mi.toml", &bad)], logs);
    let err = format!("{:#}", Config::load(&p2).unwrap_err());
    assert!(
        err.contains("status/2") && err.contains("not one this Curlew reads"),
        "{err}"
    );
    // A report needs a logs backend.
    let (_d3, p3) = modules_fixture("cfg-report-nologs", &[("mi.toml", m)], "");
    let err = format!("{:#}", Config::load(&p3).unwrap_err());
    assert!(err.contains("needs [backends] logs"), "{err}");
}

#[test]
fn slo_verdict_needs_the_service_report() {
    // `verdict = { from = "report" }` parses with the default good
    // list, and is a load error when the service has no [report].
    let m = r#"
[module]
service = "mi"

[service.report]
match = '_stream:{host.name="db1"}'

[[slos]]
id = "mi.nightly"
entity = "mi"
objective = "nightly run ok before 07:00"
deadline = "07:00"
tz = "Europe/London"
verdict = { from = "report" }
note = { when = "partial", text = "partial: judged by mi" }
"#;
    let logs = "[backends]\nlogs = \"http://127.0.0.1:9428\"\n";
    let (_d, p) = modules_fixture("cfg-verdict", &[("mi.toml", m)], logs);
    let cfg = Config::load(&p).unwrap();
    let v = cfg.slos[0].verdict.as_ref().unwrap();
    assert_eq!(v.good, vec!["ok", "ok_known", "nothing_due", "skipped"]);
    assert_eq!(cfg.slos[0].note.as_ref().unwrap().when, "partial");
    let no_report = m.replace(
        "[service.report]\nmatch = '_stream:{host.name=\"db1\"}'\n",
        "",
    );
    let (_d2, p2) = modules_fixture("cfg-verdict-noreport", &[("mi.toml", &no_report)], logs);
    let err = format!("{:#}", Config::load(&p2).unwrap_err());
    assert!(err.contains("needs a [report] section"), "{err}");
    let promql = m.replace("from = \"report\"", "from = \"promql\"");
    let (_d3, p3) = modules_fixture("cfg-verdict-promql", &[("mi.toml", &promql)], logs);
    assert!(
        Config::load(&p3).is_err(),
        "only report is a verdict source today"
    );
}

#[test]
fn known_logs_parse_from_a_module() {
    // [[service.known_logs]] with match, reason and optional ticket.
    let m = r#"
[module]
service = "mi"

[[service.known_logs]]
match = "documents.published_at disagrees"
reason = "EDGAR filing times differ from ours"
ticket = "DEBT 147"

[[service.known_logs]]
match = "retry"
reason = "flaky feed"
"#;
    let (_d, p) = modules_fixture("cfg-known", &[("mi.toml", m)], "");
    let cfg = Config::load(&p).unwrap();
    let k = &cfg
        .services
        .iter()
        .find(|s| s.name == "mi")
        .unwrap()
        .known_logs;
    assert_eq!(k.len(), 2);
    assert_eq!(k[0].ticket.as_deref(), Some("DEBT 147"));
    assert_eq!(k[1].ticket, None);
    let bad = m.replace("match = \"retry\"", "match = \" \"");
    let (_d2, p2) = modules_fixture("cfg-known-empty", &[("mi.toml", &bad)], "");
    assert!(format!("{:#}", Config::load(&p2).unwrap_err()).contains("empty match"));
}

#[test]
fn report_alerts_parse_into_fact_rules_and_raise_the_report_rule() {
    // [[service.report.alerts]] become curlew.fact.<svc>.<fact>
    // rules; a page among them makes the report rule a page too.
    let m = r#"
[module]
service = "mi"

[service.report]
match = '_stream:{host.name="db1"} _SYSTEMD_UNIT:="mi-metrics.service"'

[[service.report.alerts]]
fact = "reconciliation_ok"
when = "false"
severity = "page"
for = "15m"
summary = "{{entity}}'s reconciliation failed"

[[service.report.alerts]]
fact = "stale_fundamentals"
when = "> 0"
"#;
    let logs = "[backends]\nlogs = \"http://127.0.0.1:9428\"\n";
    let (_d, p) = modules_fixture("cfg-fact", &[("mi.toml", m)], logs);
    let cfg = Config::load(&p).unwrap();
    let rule = |id: &str| {
        cfg.alerts
            .rules
            .iter()
            .find(|r| r.id == id)
            .unwrap_or_else(|| panic!("{id}"))
    };
    let rec = rule("curlew.fact.mi.reconciliation_ok");
    assert_eq!(rec.severity, Severity::Page);
    assert_eq!(rec.for_duration.map(|d| d.secs()), Some(900));
    assert_eq!(rec.summary, "{{entity}}'s reconciliation failed");
    assert_eq!(
        rule("curlew.fact.mi.stale_fundamentals").severity,
        Severity::Warn,
        "warn by default"
    );
    assert_eq!(
        rule("curlew.report.mi").severity,
        Severity::Page,
        "a stale report pages"
    );

    // A `when` this Curlew cannot read, and a fact declared twice, are load errors.
    let bad = m.replace("when = \"> 0\"", "when = \"about 3\"");
    let (_d2, p2) = modules_fixture("cfg-fact-when", &[("mi.toml", &bad)], logs);
    let err = format!("{:#}", Config::load(&p2).unwrap_err());
    assert!(
        err.contains("about 3") && err.contains("not true, false or a comparison"),
        "{err}"
    );
    // A '.' in a fact name could make two services' rule ids collide.
    let dotted = m.replace(
        "fact = \"stale_fundamentals\"",
        "fact = \"stale.fundamentals\"",
    );
    let (_d4, p4) = modules_fixture("cfg-fact-dot", &[("mi.toml", &dotted)], logs);
    let err = format!("{:#}", Config::load(&p4).unwrap_err());
    assert!(err.contains("without spaces or '.'"), "{err}");
    let twice = m.replace(
        "fact = \"stale_fundamentals\"",
        "fact = \"reconciliation_ok\"",
    );
    let (_d3, p3) = modules_fixture("cfg-fact-twice", &[("mi.toml", &twice)], logs);
    let err = format!("{:#}", Config::load(&p3).unwrap_err());
    assert!(err.contains("declared twice"), "{err}");
}

#[test]
fn fact_when_reads_booleans_and_comparisons_and_rejects_other_types() {
    use config::FactWhen;
    let f = FactWhen::parse("false").unwrap();
    assert_eq!(f.test(&serde_json::json!(false)), Some(true));
    assert_eq!(f.test(&serde_json::json!(true)), Some(false));
    assert_eq!(
        f.test(&serde_json::json!("false")),
        None,
        "a string is not a boolean"
    );
    let gt = FactWhen::parse("> 0").unwrap();
    assert_eq!(gt.test(&serde_json::json!(3)), Some(true));
    assert_eq!(gt.test(&serde_json::json!(0)), Some(false));
    assert_eq!(gt.test(&serde_json::json!(false)), None);
    assert_eq!(
        FactWhen::parse("<= 2.5")
            .unwrap()
            .test(&serde_json::json!(2.5)),
        Some(true)
    );
    assert_eq!(
        FactWhen::parse("!= 1").unwrap().test(&serde_json::json!(1)),
        Some(false)
    );
    for bad in ["", "maybe", "> x", "=> 1", "> inf"] {
        assert!(FactWhen::parse(bad).is_none(), "{bad:?}");
    }
}

#[test]
fn a_service_name_that_cannot_be_a_prefix_still_loads() {
    // only a declared prefix is checked for its form.
    let m = module_toml("Odd_Name", &module_rule("Odd_Name_x", "Odd_Name"));
    let (_d, c) = modules_fixture("cfg-mods-prefix-odd", &[("m.toml", &m)], "");
    let cfg = Config::load(&c).unwrap();
    assert_eq!(cfg.modules[0].prefix, "Odd_Name");
}

#[test]
fn an_empty_description_gets_the_module_without_a_leading_space() {
    let rule = "[[rules]]\nid = \"mi_x\"\nentity = \"build1\"\nseverity = \"warn\"\nsummary = \"s\"\ndescription = \"\"\nexpr = \"up\"\n";
    let m = module_toml("mi", rule);
    let (_d, c) = modules_fixture("cfg-mods-desc-empty", &[("m.toml", &m)], "");
    let cfg = Config::load(&c).unwrap();
    let r = cfg.alerts.rules.iter().find(|r| r.id == "mi_x").unwrap();
    assert_eq!(r.description, "(rule from the mi module)");
}

#[test]
fn job_slugs_and_rule_ids_are_stable() {
    assert_eq!(
        config::job_slug("nightly backup to web1"),
        "nightly-backup-to-web1"
    );
    // leading/trailing and repeated separators collapse; digits survive
    assert_eq!(config::job_slug("__  a--b 9.9  "), "a-b-9-9");
    assert_eq!(config::job_slug(""), "");
    assert_eq!(config::job_slug("Mi-Backup"), "mi-backup");
    assert_eq!(
        config::job_rule_id("scorer", "nightly backup to web1"),
        "curlew.job.scorer.nightly-backup-to-web1"
    );
    assert_eq!(
        config::fact_rule_id("scorer", "published"),
        "curlew.fact.scorer.published"
    );
}

#[test]
fn timer_grace_is_half_the_period_capped_at_an_hour() {
    assert_eq!(config::timer_grace(300), 150, "5m -> 2.5m");
    assert_eq!(config::timer_grace(60), 30);
    assert_eq!(config::timer_grace(7200), 3600, "2h -> the cap");
    assert_eq!(config::timer_grace(86_400), 3600, "24h -> still the cap");
}

#[test]
fn unit_glob_regex_escapes_everything_but_word_dash_underscore() {
    // `*` becomes any-run; everything else literal, non-word chars escaped
    assert_eq!(config::unit_glob_regex("mi-*.service"), "mi-.*\\.service");
    assert_eq!(config::unit_glob_regex("a**b"), "a.*.*b");
    assert_eq!(config::unit_glob_regex("db-2_x.timer"), "db-2_x\\.timer");
    // the result is a PromQL regex that matches exactly the glob's names
    let re = regex::Regex::new(&config::unit_glob_regex("mi-*.service")).unwrap();
    assert!(re.is_match("mi-backup.service"));
    assert!(!re.is_match("mi-backup.timer"));
}

#[test]
fn quiet_window_validate_rejects_bad_windows() {
    let win = |from: &str, to: &str| config::QuietWindow {
        from: from.into(),
        to: to.into(),
        tz: "Europe/Stockholm".into(),
    };

    assert!(win("22:00", "22:00").validate().is_err(), "empty window");
    assert!(win("2200", "22:00").validate().is_err(), "not HH:MM");
    assert!(win("25:00", "22:00").validate().is_err(), "impossible hour");
    let bad_tz = config::QuietWindow {
        from: "22:00".into(),
        to: "06:00".into(),
        tz: "Not/AZone".into(),
    };
    assert!(bad_tz.validate().is_err(), "unknown IANA zone");
}

// --- [[ratio_slos]] ----------------------

fn ratio_slo(id: &str, extra: &str) -> String {
    format!(
        "[[ratio_slos]]\nid = \"{id}\"\nentity = \"auth\"\nobjective = \"99.5% of requests succeed over 30 days\"\n\
         target = 0.995\nwindow_days = 30\n\
         errors = 'sum(rate(req_total{{service=\"auth\",code=~\"5..\"}}[{{window}}]))'\n\
         total = 'sum(rate(req_total{{service=\"auth\"}}[{{window}}]))'\n{extra}"
    )
}

#[test]
fn module_ratio_slo_parses_with_a_warn_default() {
    let (_d, p) = modules_fixture(
        "cfg-ratio-ok",
        &[(
            "auth.toml",
            &module_toml("auth", &ratio_slo("auth.availability", "")),
        )],
        "",
    );
    let cfg = Config::load(&p).unwrap();
    assert_eq!(cfg.ratio_slos.len(), 1);
    let s = &cfg.ratio_slos[0];
    assert_eq!(
        (s.id.as_str(), s.entity.as_str()),
        ("auth.availability", "auth")
    );
    assert_eq!((s.target, s.window_days), (0.995, 30));
    assert!(s.errors.contains("{window}") && s.total.contains("{window}"));
    assert_eq!(s.severity, Severity::Warn);
}

#[test]
fn ratio_slo_takes_page_severity() {
    let (_d, p) = modules_fixture(
        "cfg-ratio-page",
        &[(
            "auth.toml",
            &module_toml("auth", &ratio_slo("auth.a", "severity = \"page\"\n")),
        )],
        "",
    );
    assert_eq!(
        Config::load(&p).unwrap().ratio_slos[0].severity,
        Severity::Page
    );
}

#[test]
fn ratio_slo_queries_must_hold_the_window() {
    let body = ratio_slo("auth.a", "").replace(r#""5.."}[{window}]"#, r#""5.."}[5m]"#);
    let (_d, p) = modules_fixture(
        "cfg-ratio-nowin",
        &[("auth.toml", &module_toml("auth", &body))],
        "",
    );
    let err = Config::load(&p).unwrap_err().to_string();
    assert!(
        err.contains("auth.a") && err.contains("errors") && err.contains("{window}"),
        "{err}"
    );
    // top level too
    let dir = tmp::TmpDir::new("cfg-ratio-top-nowin");
    let p = dir.path().join("c.toml");
    std::fs::write(
        &p,
        ratio_slo("auth.a", "").replace(r#""auth"}[{window}]"#, r#""auth"}[5m]"#),
    )
    .unwrap();
    let err = Config::load(&p).unwrap_err().to_string();
    assert!(
        err.contains("auth.a") && err.contains("total") && err.contains("{window}"),
        "{err}"
    );
}

#[test]
fn ratio_slo_refuses_unknown_and_missing_fields() {
    let (_d, p) = modules_fixture(
        "cfg-ratio-unknown",
        &[(
            "auth.toml",
            &module_toml("auth", &ratio_slo("auth.a", "deadline = \"07:00\"\n")),
        )],
        "",
    );
    assert!(Config::load(&p)
        .unwrap_err()
        .to_string()
        .contains("deadline"));
    let body = ratio_slo("auth.a", "").replace("window_days = 30\n", "");
    let (_d, p) = modules_fixture(
        "cfg-ratio-missing",
        &[("auth.toml", &module_toml("auth", &body))],
        "",
    );
    assert!(Config::load(&p)
        .unwrap_err()
        .to_string()
        .contains("window_days"));
}

#[test]
fn ratio_slo_target_is_strictly_between_0_and_1() {
    for t in ["1.0", "0.0", "1.5", "-0.1"] {
        let body = ratio_slo("auth.a", "").replace("target = 0.995", &format!("target = {t}"));
        let (_d, p) = modules_fixture(
            "cfg-ratio-target",
            &[("auth.toml", &module_toml("auth", &body))],
            "",
        );
        let err = Config::load(&p).unwrap_err().to_string();
        assert!(
            err.contains("auth.a") && err.contains("target"),
            "{t}: {err}"
        );
    }
    let body = ratio_slo("auth.a", "").replace("window_days = 30", "window_days = 0");
    let (_d, p) = modules_fixture(
        "cfg-ratio-days",
        &[("auth.toml", &module_toml("auth", &body))],
        "",
    );
    assert!(Config::load(&p)
        .unwrap_err()
        .to_string()
        .contains("window_days"));
}

#[test]
fn ratio_slo_ids_are_unique_across_both_slo_kinds() {
    let window = "[[slos]]\nid = \"auth.a\"\nentity = \"auth\"\nobjective = \"o\"\ndeadline = \"07:00\"\ntz = \"UTC\"\n";
    let body = format!("{window}\n{}", ratio_slo("auth.a", ""));
    let (_d, p) = modules_fixture(
        "cfg-ratio-clash",
        &[("auth.toml", &module_toml("auth", &body))],
        "",
    );
    let err = Config::load(&p).unwrap_err().to_string();
    assert!(
        err.contains("auth.toml") && err.contains("\"auth.a\"") && err.contains("already defined"),
        "{err}"
    );
    // two ratio SLOs with one id
    let body = format!("{}\n{}", ratio_slo("auth.a", ""), ratio_slo("auth.a", ""));
    let (_d, p) = modules_fixture(
        "cfg-ratio-dup",
        &[("auth.toml", &module_toml("auth", &body))],
        "",
    );
    assert!(Config::load(&p)
        .unwrap_err()
        .to_string()
        .contains("already defined"));
}

#[test]
fn ratio_slo_ids_carry_the_module_prefix() {
    let (_d, p) = modules_fixture(
        "cfg-ratio-prefix",
        &[(
            "auth.toml",
            &module_toml("auth", &ratio_slo("availability", "")),
        )],
        "",
    );
    let err = Config::load(&p).unwrap_err().to_string();
    assert!(
        err.contains(r#"auth.toml: id "availability" not under prefix "auth""#),
        "{err}"
    );
}

/// `[sign_in]` loads, and a relative socket or empty user is refused.
#[test]
fn sign_in_needs_an_absolute_socket_and_a_user() {
    let ok = "[sign_in]\nsocket = \"/run/curlew/web.sock\"\nuser = \"alice\"\nurl = \"https://curlew.home.example.net\"\n";
    let (_d, p) = modules_fixture("cfg-signin", &[], ok);
    assert_eq!(Config::load(&p).unwrap().sign_in.unwrap().user, "alice");
    for bad in [
        ok.replace("/run/curlew/web.sock", "web.sock"),
        ok.replace("\"alice\"", "\"\""),
    ] {
        let (_d, p) = modules_fixture("cfg-signin-bad", &[], &bad);
        let err = format!("{:#}", Config::load(&p).unwrap_err());
        assert!(err.contains("[sign_in] needs"), "{err}");
    }
    // require_token is tied to [sign_in].
    let tok = "[agents]\nrequire_token = true\n";
    let (_d, p) = modules_fixture("cfg-reqtok", &[], &format!("{tok}{ok}"));
    assert!(Config::load(&p).unwrap().agents.require_token);
    let (_d, p) = modules_fixture("cfg-reqtok-bad", &[], tok);
    let err = format!("{:#}", Config::load(&p).unwrap_err());
    assert!(err.contains("require_token needs [sign_in]"), "{err}");
}

// a units-only service names its host and its units.
#[test]
fn a_units_only_module_loads_and_bad_ones_are_refused() {
    let ok = module_toml(
        "pi-hole",
        "[service]\nhost = \"web1\"\n\n[service.units]\nmatch = [\"pihole-FTL.service\"]\n",
    );
    let (_d, p) = modules_fixture("cfg-units-only", &[("pi-hole.toml", &ok)], "");
    let cfg = Config::load(&p).unwrap();
    assert_eq!(cfg.services[0].host.as_deref(), Some("web1"));

    for (tag, body, says) in [
        (
            "cfg-uo-nounits",
            "[service]\nhost = \"web1\"\n",
            "needs [service.units]",
        ),
        (
            "cfg-uo-empty",
            "[service]\nhost = \"web1\"\n\n[service.units]\nmatch = []\n",
            "needs [service.units] match",
        ),
        (
            "cfg-uo-backslash",
            "[service]\nhost = \"web1\"\n\n[service.units]\nmatch = ['a\\']\n",
            "not a unit name glob",
        ),
        (
            "cfg-uo-quote",
            "[service]\nhost = \"web1\"\n\n[service.units]\nmatch = ['x\"}) or up{a=\"']\n",
            "not a unit name glob",
        ),
    ] {
        let (_d, p) = modules_fixture(tag, &[("pi-hole.toml", &module_toml("pi-hole", body))], "");
        let err = format!("{:#}", Config::load(&p).unwrap_err());
        assert!(
            err.contains("pi-hole.toml") && err.contains(says),
            "{tag}: {err}"
        );
    }
}

/// a module's rules are its own project's unless
/// curlew.toml says otherwise, by rule@entity, rule id or module; curlew.toml's own
/// rules are curlew's; a module may opt a rule out, never name another.
#[test]
fn rule_owners_follow_module_then_curlew_toml() {
    let net = module_toml(
        "net",
        &format!(
            "{}\n{}owner = \"none\"\n\n{}",
            module_rule("net.a", "build1"),
            module_rule("net.b", "build1"),
            module_rule("net.c", "build1")
        ),
    );
    let reboots = module_toml("reboots", &module_rule("reboots.x", "build1"));
    let mi = format!(
        "[module]\nservice = \"shop\"\nprefix = \"shop\"\n\n{}\n{}",
        module_rule("shop_disk", "build1"),
        module_rule("shop_disk", "db1")
    );
    let extra = String::from(
        "[[alerts.rules]]\nid = \"host.disk\"\nentity = \"build1\"\nseverity = \"warn\"\nsummary = \"s\"\ndescription = \"d\"\nexpr = \"up\"\n\n\
         [[alerts.rules]]\nid = \"host.mem\"\nentity = \"build1\"\nseverity = \"warn\"\nsummary = \"s\"\ndescription = \"d\"\nexpr = \"up\"\n\n\
         [agents.owners]\n\"reboots\" = \"ops\"\n\"net.c\" = \"ops\"\n\"host.disk\" = \"ops\"\n\"shop_disk@build1\" = \"ops\"\n"
    );
    let (_dir, p) = modules_fixture(
        "cfg-owners",
        &[
            ("net.toml", &net),
            ("reboots.toml", &reboots),
            ("shop.toml", &mi),
        ],
        &extra,
    );
    let cfg = Config::load(&p).unwrap();
    let owner_on = |id: &str, entity: &str| {
        let r = cfg
            .alerts
            .rules
            .iter()
            .find(|r| r.id == id && r.entity == entity)
            .unwrap();
        cfg.owner_of(r, entity).to_string()
    };
    let owner = |id: &str| owner_on(id, "build1");
    assert_eq!(owner("net.a"), "net");
    assert_eq!(owner("net.b"), "none");
    assert_eq!(owner("net.c"), "ops");
    assert_eq!(owner("reboots.x"), "ops");
    assert_eq!(owner("host.disk"), "ops");
    assert_eq!(owner("host.mem"), "curlew");
    assert_eq!(owner_on("shop_disk", "build1"), "ops");
    assert_eq!(owner_on("shop_disk", "db1"), "shop");

    let bad = module_toml(
        "net",
        &format!("{}owner = \"ops\"\n", module_rule("net.a", "build1")),
    );
    let (_dir, p) = modules_fixture("cfg-owner-bad", &[("net.toml", &bad)], "");
    let err = Config::load(&p).unwrap_err().to_string();
    assert!(err.contains("a module may set only \"none\""), "{err}");
}

#[test]
fn logs_stores_need_a_url_hosts_and_no_shared_host() {
    // a host's lines live in one store, read at an http(s) or unix:/ url.
    for (text, want) in [
        (
            "[[backends.logs_store]]\nurl = \"unix:/run/victorialogs/vl.sock\"\nhosts = []\n",
            "at least one host",
        ),
        (
            "[[backends.logs_store]]\nurl = \"unix:vl.sock\"\nhosts = [\"mon1\"]\n",
            "unix:/ url",
        ),
        (
            "[[backends.logs_store]]\nurl = \"unix:/a.sock\"\nhosts = [\"mon1\"]\n[[backends.logs_store]]\nurl = \"http://b:9428\"\nhosts = [\"build1\", \"mon1\"]\n",
            "\"mon1\" is in two stores",
        ),
    ] {
        let (_d, p) = fixture_with(text);
        let err = Config::load(&p).unwrap_err().to_string();
        assert!(err.contains(want), "{want}: {err}");
    }
    let (_d, p) = fixture_with(
        "[[backends.logs_store]]\nurl = \"unix:/run/victorialogs/vl.sock\"\nhosts = [\"mon1\", \"build1\"]\n",
    );
    assert_eq!(
        Config::load(&p).unwrap().backends.logs_store[0].hosts.len(),
        2
    );
}

// DG round 2 (1 Dec): a module's ids and entities end up in ack links
// and the entity page's auto-posting form, so one that a URL would read as a
// path, query or `..` fails the load; ids like `shop_disk_critical@build1` load.
#[test]
fn a_module_id_a_url_would_misread_fails_the_load() {
    for (i, (id, entity)) in [
        ("mi./../../silences/7/remove?", "mi"),
        ("mi.x\\r\\nX: 1", "mi"), // TOML escapes: a real CRLF
        ("mi..x", "mi"),
        ("mi.a#b", "mi"),
        ("mi.ok", "m?i/.."),
    ]
    .into_iter()
    .enumerate()
    {
        let (_d, c) = modules_fixture(
            &format!("cfg-mods-url-{i}"),
            &[("m.toml", &module_toml("mi", &module_rule(id, entity)))],
            "",
        );
        let err = Config::load(&c).unwrap_err().to_string();
        assert!(
            err.contains("must be of A-Z a-z 0-9 _ - : @"),
            "{id:?}: {err}"
        );
    }
    let (_d, c) = modules_fixture(
        "cfg-mods-url-svc",
        &[("m.toml", "[module]\nservice = \"m?i\"\nprefix = \"mi\"\n")],
        "",
    );
    let err = Config::load(&c).unwrap_err().to_string();
    assert!(err.contains(r#""m?i" must be of"#), "{err}");
    let (_d, c) = modules_fixture(
        "cfg-mods-url-ok",
        &[(
            "m.toml",
            &module_toml("shop", &module_rule("shop_disk_critical@build1", "build1")),
        )],
        "",
    );
    Config::load(&c).unwrap();
}

/// `[ui] theme_dir` and `theme_fallback` are absolute, `theme_names` stay inside the kit, and `[ui] apps` needs it and must name a readable file, so `curlew check`
/// refuses a typo before a restart.
#[test]
fn ui_theme_dir_is_absolute_and_apps_must_be_readable() {
    let dir = tmp::TmpDir::new("cfg-theme");
    let p = dir.join("config.toml");
    let list = dir.join("apps.js");
    let refused = |toml: String, want: &str| {
        std::fs::write(&p, toml).unwrap();
        let err = Config::load(&p).unwrap_err().to_string();
        assert!(err.contains(want), "{err}");
    };
    refused(
        "[ui]\ntheme_dir = \"theme\"\n".into(),
        "[ui] theme_dir must be an absolute path",
    );
    refused(
        "[ui]\ntheme_fallback = \"theme\"\n".into(),
        "[ui] theme_fallback must be an absolute path",
    );
    refused(
        "[ui]\ntheme_names = { css = \"../site.css\" }\n".into(),
        "[ui] theme_names: \"../site.css\" is not a path inside",
    );
    let kit = format!("theme_dir = {:?}\n", dir.join("kit").display().to_string());
    let apps = format!("apps = {:?}\n", list.display().to_string());
    refused(format!("[ui]\n{kit}{apps}"), "apps.js");
    std::fs::write(&list, "window.APPS = [];\n").unwrap();
    std::fs::write(&p, format!("[ui]\n{kit}{apps}")).unwrap();
    assert_eq!(
        Config::load(&p).unwrap().ui.apps.as_deref(),
        Some(list.as_path())
    );
    // a 0.9 config's house_apps, without a kit, still starts.
    std::fs::write(
        &p,
        format!("[ui]\nhouse_apps = {:?}\n", list.display().to_string()),
    )
    .unwrap();
    assert_eq!(
        Config::load(&p).unwrap().ui.apps.as_deref(),
        Some(list.as_path())
    );
}

/// a pushing host names a folder, so it is a plain host name, and its entry is a sha256.
#[test]
fn units_push_tokens_name_a_host_and_hold_a_sha256() {
    let dir = tmp::TmpDir::new("cfg-push");
    let p = dir.join("config.toml");
    let hash = "a".repeat(64);
    for (host, h, ok) in [
        ("push-test-host", hash.as_str(), true),
        ("../etc", hash.as_str(), false),
        ("Push-Test", hash.as_str(), false),
        ("push-test-host", "cwa_not_a_hash", false),
        ("push-test-host", &"A".repeat(64), false),
    ] {
        std::fs::write(&p, format!("[units.push_tokens]\n{host:?} = {h:?}\n")).unwrap();
        let got = Config::load(&p);
        assert_eq!(got.is_ok(), ok, "{host} {h}: {:?}", got.err());
    }
    let cfg = Config::load(&{
        std::fs::write(
            &p,
            format!("data_dir = \"/d\"\n[units.push_tokens]\npush-test-host = {hash:?}\n"),
        )
        .unwrap();
        p.clone()
    })
    .unwrap();
    assert_eq!(
        cfg.capture_dir("push-test-host").unwrap(),
        std::path::Path::new("/d/unit-capture/push-test-host")
    );
    assert_eq!(cfg.capture_dir("mon1"), None);
}
