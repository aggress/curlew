use std::sync::Arc;
use std::time::Duration;

use crate::alert::{self, Instance};
use crate::cache::{Cache, EntitySnapshot, Panel, PanelSeries, Sample};
use crate::catalog::{EntityKind, PanelSpec};
use crate::config::Config;
use crate::db::{AlertState, Db};
use crate::discover::Discovery;
use crate::prom::{PromClient, Series};
use crate::pushover::Pushover;

/// 24 h for the live series; the ring holds 48 h so the
/// compare ghost (previous day, same window) comes from the same buffer
/// with no extra queries per pass.
const SERIES_SPAN_SECS: f64 = 48.0 * 3600.0;
const DAY_SECS: f64 = 24.0 * 3600.0;
const SERIES_STEP_SECS: f64 = 300.0;
const SPARK_POINTS: usize = 144;
/// the hard cap on series a
/// label-dimensioned panel keeps for its lines; `points` still sums all.
const PANEL_SERIES_CAP: usize = 50;

/// per-panel ring buffer of full-resolution (300 s step) points
/// covering the last 48 h. Each pass appends only the newly arrived range
/// `[last_ts, now]` instead of refetching the whole span; the UI sees the
/// usual downsampled series (last 24 h) plus the previous-day ghost, so
/// nothing downstream changes shape.
#[derive(Debug, Clone, Default)]
struct Ring {
    /// Samples ~one `SERIES_STEP_SECS` apart (downsampling buckets by
    /// index, so the spacing must stay even).
    points: std::collections::VecDeque<Sample>,
    /// the newest sample, evaluated at the pass's `now`. It is the
    /// panel's current value and the live series' last point, but joins
    /// `points` only once it is a full step past the ring's newest.
    head: Option<Sample>,
}

/// Freshness probe: seconds since the newest scrape in the backend.
/// `timestamp(up)` exists on Prometheus and VictoriaMetrics alike, so the
/// probe answers on a real backend (unlike the retired `scrape_timestamp`).
pub const FRESHNESS_PROBE: &str = "time() - max(timestamp(up))";

/// The synthetic rule that pages when the metrics backend itself is stale or
/// unreachable. It is not PromQL — it is evaluated in-process from
/// the freshness probe and run through the ordinary alert state machine.
pub const BACKEND_STALE_RULE_ID: &str = "curlew_backend_stale";
/// warns when a pass needs 99% or more of `max_queries_per_pass`.
pub const QUERY_BUDGET_RULE_ID: &str = "curlew_query_budget";

/// the run-duration panel of each scheduled service, in minutes, with
/// the budget as its objective line. Built once from the config (the
/// strings live for the process, as the catalog's do).
fn sched_specs(cfg: &Config) -> std::collections::HashMap<String, PanelSpec> {
    let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
    cfg.services
        .iter()
        .filter(|s| s.profile == crate::config::Profile::Scheduled)
        .filter_map(|s| {
            let sc = s.schedule.as_ref()?;
            let dur = sc.duration.as_ref()?;
            let budget_min = sc.budget.map(|b| b.secs() as f64 / 60.0);
            Some((
                s.name.clone(),
                PanelSpec {
                    id: "sched.duration",
                    title: "last run duration",
                    unit: "min",
                    kind: EntityKind::Service,
                    expr: leak(format!("({dur}) / 60")),
                    threshold: budget_min,
                    threshold_label: budget_min.map(|_| "budget"),
                    warn_at: budget_min.map(|b| b * 0.85),
                    bad_at: budget_min,
                    lower_is_better: true,
                    metric: None,
                    metric_type: None,
                    top_n_by: None,
                    top_n: 8,
                    top_n_max: false,
                    split: false,
                    which: None,
                },
            ))
        })
        .collect()
}

/// evaluate a window SLO over run events. Counted days run
/// back from today (once past the deadline) or yesterday, skipping weekends
/// for "weekdays", and never before the service's first recorded run — no
/// history is not a bad day. A day is good when a run finished ok before
/// the deadline, local time, that day.
pub fn window_slo(
    events: &[(String, String, i64, String, String)],
    slo: &crate::config::SloConfig,
    now: i64,
) -> crate::cache::SloView {
    use chrono::{Datelike, TimeZone};
    let tz: chrono_tz::Tz = slo.tz.parse().unwrap_or(chrono_tz::UTC);
    let deadline = chrono::NaiveTime::parse_from_str(&slo.deadline, "%H:%M")
        .unwrap_or_else(|_| chrono::NaiveTime::from_hms_opt(7, 0, 0).unwrap_or_default());
    // A run whose status could not be read ("unknown") neither passes nor
    // fails a day; a day with only unknown runs is not counted.
    let runs: Vec<(chrono::NaiveDate, chrono::NaiveTime, bool)> = events
        .iter()
        .filter(|e| e.0 == slo.entity && e.1 == "run" && e.3 != "unknown")
        .filter_map(|e| {
            let local = tz.timestamp_opt(e.2, 0).single()?;
            Some((local.date_naive(), local.time(), e.3 == "ok"))
        })
        .collect();
    let mut v = crate::cache::SloView {
        id: slo.id.clone(),
        objective: slo.objective.clone(),
        allowed_bad: slo.allowed_bad,
        window_days: slo.window_days,
        ..Default::default()
    };
    let unknown_days: Vec<chrono::NaiveDate> = events
        .iter()
        .filter(|e| e.0 == slo.entity && e.1 == "run" && e.3 == "unknown")
        .filter_map(|e| tz.timestamp_opt(e.2, 0).single().map(|l| l.date_naive()))
        .collect();
    let Some(first) = runs.iter().map(|r| r.0).min() else {
        return v;
    };
    let Some(now_local) = tz.timestamp_opt(now, 0).single() else {
        return v;
    };
    let mut day = now_local.date_naive();
    if now_local.time() < deadline {
        day = day.pred_opt().unwrap_or(day);
    }
    let mut earliest = None;
    while v.counted < slo.window_days && day >= first {
        let weekend = matches!(day.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun);
        let only_unknown = unknown_days.contains(&day) && !runs.iter().any(|r| r.0 == day);
        if (slo.days == "all" || !weekend) && !only_unknown {
            v.counted += 1;
            earliest = Some(day);
            if runs.iter().any(|r| r.0 == day && r.1 < deadline && r.2) {
                v.good += 1;
            } else {
                v.bad += 1;
                v.bad_days.push(day.format("%Y-%m-%d").to_string());
            }
        }
        match day.pred_opt() {
            Some(d) => day = d,
            None => break,
        }
    }
    if v.counted < slo.window_days {
        v.since = earliest.map(|d| d.format("%-d %b").to_string());
    }
    v
}

/// the run events an SLO counts. Without a `verdict`, the recorded
/// run events as they are. With `verdict = { from = "report" }`, one event
/// per scheduled run the service reported: "ok" when its verdict is in
/// `good`, else the verdict word ("missing" when it carried none) — so
/// window_slo applies the same deadline, days and window, and a day with
/// no such run is bad. Manual runs never count. A run is dated when Curlew
/// first saw it, except when its JSON carries `finished_at`: then it
/// is dated by that — so a run seen late after a Curlew or reporter outage
/// still lands on its own day — and a run that finished before Curlew's
/// first sighting of this service's reports ran before Curlew was watching
/// and is not counted. Without `finished_at`, the runs from
/// the first sighting are not counted. Also returns the note to show, when
/// the latest such run's verdict is the note's `when`.
pub fn slo_events(
    db: &crate::db::Db,
    slo: &crate::config::SloConfig,
    base: &[(String, String, i64, String, String)],
    now: i64,
) -> (Vec<(String, String, i64, String, String)>, Option<String>) {
    let Some(v) = &slo.verdict else {
        return (base.to_vec(), None);
    };
    let runs = db
        .report_runs_since(&slo.entity, now - 40 * 86_400, 5_000)
        .unwrap_or_default();
    // the runs recorded from the service's very first report had
    // finished before Curlew was watching (dated by that first sighting,
    // not when they ran): shown in `runs`, never counted.
    let first = db.first_report_run_seen(&slo.entity).ok().flatten();
    let scheduled: Vec<(i64, Option<String>)> = runs
        .into_iter()
        .filter(|r| r.2)
        .filter_map(|r| {
            // when the run carries its own finish time, date the
            // event by that; a run that finished before Curlew first saw
            // this service's reports is history from before Curlew watched.
            match serde_json::from_str::<crate::report::Run>(&r.5)
                .ok()
                .and_then(|r| r.finished_at)
            {
                Some(f) if first.is_some_and(|fs| f < fs) => None,
                Some(f) => Some((f, r.4)),
                // No finish time: date by the sighting; the first-sighting skip applies.
                None if Some(r.3) == first => None,
                None => Some((r.3, r.4)),
            }
        })
        .collect();
    let note = slo.note.as_ref().and_then(|n| {
        let latest = scheduled.first()?.1.as_deref()?; // newest first
        (latest == n.when).then(|| n.text.clone())
    });
    let events = scheduled
        .into_iter()
        .map(|(seen, verdict)| {
            let status = match verdict {
                Some(w) if v.good.contains(&w) => "ok".to_string(),
                Some(w) if w == "unknown" => "not ok (unknown)".to_string(),
                Some(w) => w,
                None => "missing".to_string(),
            };
            (
                slo.entity.clone(),
                "run".to_string(),
                seen,
                status,
                String::new(),
            )
        })
        .collect();
    (events, note)
}

/// a run's status from its per-stage codes (0 ok, 1 skipped,
/// 2 failed, 3 partial): the first failed stage, else the first partial
/// stage, else ok.
pub fn run_status(
    rows: &[(std::collections::BTreeMap<String, String>, Option<f64>)],
) -> (&'static str, String) {
    let stage_with = |code: i64| {
        rows.iter()
            .find(|(_, v)| v.map(|x| x.round() as i64) == Some(code))
            .map(|(m, _)| m.get("stage").cloned().unwrap_or_default())
    };
    if rows.is_empty() {
        // No stage codes to read (e.g. before the series existed): not ok.
        return ("unknown", String::new());
    }
    match (stage_with(2), stage_with(3)) {
        (Some(s), _) => ("failed", s),
        (None, Some(s)) => ("partial", s),
        _ => ("ok", String::new()),
    }
}

/// the labels of the row that decided a rule's value (the max over
/// the entity's rows, as `rule_value`), so a sentence can name its reason.
pub fn rule_row(
    rows: &[(std::collections::BTreeMap<String, String>, Option<f64>)],
    entity: &str,
    service_label: &str,
) -> Option<std::collections::BTreeMap<String, String>> {
    let inst_prefix = format!("{entity}:");
    let host_label = crate::catalog::host_label();
    let mine: Vec<&(std::collections::BTreeMap<String, String>, Option<f64>)> = rows
        .iter()
        .filter(|(m, _)| {
            m.get(service_label).is_some_and(|s| s == entity)
                || m.get("instance")
                    .is_some_and(|i| i.starts_with(&inst_prefix))
                || host_label
                    .as_ref()
                    .is_some_and(|l| m.get(l).is_some_and(|h| h == entity))
        })
        .collect();
    let pool: Vec<&(std::collections::BTreeMap<String, String>, Option<f64>)> =
        if mine.is_empty() && rows.len() == 1 {
            rows.iter().collect()
        } else {
            mine
        };
    pool.into_iter()
        .filter(|(_, v)| v.is_some_and(|v| !v.is_nan()))
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(m, _)| m.clone())
}

/// the `{{label}}` placeholders of a rule's sentences other than
/// `{{entity}}` / `{{value}}` — read from the deciding row.
pub fn named_labels(summary: &str, description: &str) -> Vec<String> {
    let re = regex::Regex::new(r"\{\{([A-Za-z_][A-Za-z0-9_]*)\}\}").expect("static regex");
    let mut out: Vec<String> = re
        .captures_iter(summary)
        .chain(re.captures_iter(description))
        .map(|c| c[1].to_string())
        .filter(|l| l != "entity" && l != "value")
        .collect();
    out.dedup();
    out
}

/// several rows are expected — not warned — only when the
/// rule names labels and the deciding row carries every one of them; a
/// typo (`{{bok}}`) or a label the rows lack still warns.
pub fn per_series_by_design(
    summary: &str,
    description: &str,
    row: Option<&std::collections::BTreeMap<String, String>>,
) -> bool {
    let named = named_labels(summary, description);
    !named.is_empty() && row.is_some_and(|r| named.iter().all(|l| r.contains_key(l)))
}

/// fill `{{label}}` placeholders from the deciding row's labels. A
/// placeholder with no such label is dropped, with its parentheses, so
/// "{{entity}} is down ({{reason}})" reads "x is down" without a reason.
pub fn fill_labels(
    text: &str,
    labels: Option<&std::collections::BTreeMap<String, String>>,
) -> String {
    let mut out = text.to_string();
    if let Some(ls) = labels {
        for (k, v) in ls {
            out = out.replace(&format!("{{{{{k}}}}}"), v);
        }
    }
    let unresolved =
        regex::Regex::new(r"\s*\(\{\{[A-Za-z_][A-Za-z0-9_]*\}\}\)|\{\{[A-Za-z_][A-Za-z0-9_]*\}\}")
            .expect("static regex");
    unresolved.replace_all(&out, "").to_string()
}

/// ARCH §4.1: a rule's value for one entity. Rows belong to the
/// entity when their service label equals it or their instance is
/// `entity:port`; the value is the **max** over those rows (a rule is true
/// when any of its series breaches — never "the first row"). A single
/// unlabelled row (e.g. `max by () (...)`) is the entity's value. Returns
/// the value and how many rows matched, so callers can warn on > 1.
pub fn rule_value(
    rows: &[(std::collections::BTreeMap<String, String>, Option<f64>)],
    entity: &str,
    service_label: &str,
) -> (Option<f64>, usize) {
    let inst_prefix = format!("{entity}:");
    let host_label = crate::catalog::host_label();
    let matching: Vec<Option<f64>> = rows
        .iter()
        .filter(|(m, _)| {
            m.get(service_label).is_some_and(|s| s == entity)
                || m.get("instance")
                    .is_some_and(|i| i.starts_with(&inst_prefix))
                || host_label
                    .as_ref()
                    .is_some_and(|l| m.get(l).is_some_and(|h| h == entity))
        })
        .map(|(_, v)| *v)
        .collect();
    let candidates: Vec<Option<f64>> = if matching.is_empty() && rows.len() == 1 {
        vec![rows[0].1]
    } else {
        matching
    };
    let n = candidates.len();
    let v = candidates
        .into_iter()
        .flatten()
        .filter(|v| !v.is_nan())
        .fold(None, |acc: Option<f64>, v| {
            Some(acc.map_or(v, |a| a.max(v)))
        });
    (v, n)
}

/// The core of Curlew: a single sequential evaluation loop. Each pass it
/// (1) refreshes discovery on its cadence, (2) fetches panel series and
/// rule values from the metrics backend within the query budget,
/// (3) advances every alert instance through the state machine, and
/// (4) publishes a full UI snapshot to the cache and persists alert state.
/// append one deploy tick to the per-data-dir JSONL event log.
/// Shared by the CLI's local path and the `POST /events/deploy` handler;
/// the poller picks up anything in the last 24 h.
pub fn append_deploy(
    data_dir: &std::path::Path,
    entity: &str,
    note: &str,
) -> anyhow::Result<std::path::PathBuf> {
    use std::io::Write;
    std::fs::create_dir_all(data_dir)?;
    let path = data_dir.join("events.jsonl");
    let line = serde_json::json!({
        "at": chrono::Utc::now().timestamp(),
        "entity": entity,
        "kind": "deploy",
        "note": note,
    })
    .to_string();
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    writeln!(f, "{line}")?;
    Ok(path)
}

/// report a deploy tick to the running curlew (client side of
/// `POST /events/deploy`). When `public_url` is empty the event is recorded
/// straight into the local JSONL. When the server is unreachable the event
/// is recorded locally so a pre-server or offline recording is not lost;
/// an HTTP rejection (bad token) is an error, not a fallback.
pub async fn report_deploy(cfg: &Config, entity: &str, note: &str) -> anyhow::Result<()> {
    if cfg.public_url.trim().is_empty() {
        let p = append_deploy(&cfg.data_dir, entity, note)?;
        println!("recorded deploy for {entity} ({})", p.display());
        return Ok(());
    }
    let url = format!("{}/events/deploy", cfg.public_url.trim_end_matches('/'));
    let mut req = reqwest::Client::new()
        .post(&url)
        .json(&serde_json::json!({ "entity": entity, "note": note }));
    if !cfg.events.deploy_token.is_empty() {
        req = req.bearer_auth(cfg.events.deploy_token.clone());
    }
    match req.send().await {
        Ok(resp) if resp.status().is_success() => {
            println!("reported deploy for {entity} to {url}");
            Ok(())
        }
        Ok(resp) => anyhow::bail!("server rejected the deploy event: {}", resp.status()),
        Err(e) => {
            let p = append_deploy(&cfg.data_dir, entity, note)?;
            println!(
                "server unreachable ({e}); recorded locally ({})",
                p.display()
            );
            Ok(())
        }
    }
}

pub struct Poller {
    cfg: Arc<Config>,
    db: Arc<Db>,
    prom: PromClient,
    discovery: Arc<Discovery>,
    cache: Arc<Cache>,
    pushover: Arc<Pushover>,
    catalog: crate::catalog::Catalog,
    /// per scheduled service, its run-duration panel (budget line).
    sched_specs: std::collections::HashMap<String, PanelSpec>,
    /// (entity, panel id) -> ring buffer. The poller is a single sequential
    /// task; the mutex only guards against the ring being read in tests.
    rings: std::sync::Mutex<std::collections::HashMap<(String, String), Ring>>,
    last_discovery: std::sync::atomic::AtomicI64,
    /// Wall clock of the last completed pass; the self-watchdog (ARCH §7)
    /// compares against this. `pub` so tests can stage a stall.
    pub last_pass: std::sync::atomic::AtomicI64,
    /// Data clock of the last pass that had data (newest sample
    /// ts). While the backend is unreachable the clock is held at this value
    /// instead of falling back to wall clock. 0 = no data ever seen; `pub`
    /// so tests can assert the hold.
    pub last_data_ts: std::sync::atomic::AtomicI64,
    /// Keys already warned about (rule/entity + kind), so a standing
    /// contract problem logs once, not every pass.
    warned: std::sync::Mutex<std::collections::HashSet<String>>,
    /// when each service's status report was last read
    /// successfully (first attempt until one succeeds).
    report_read_ok: std::sync::Mutex<std::collections::HashMap<String, i64>>,
    /// last known produced-at (unix s) per entity with its own clock.
    /// Held when the query fails: a silent relay is a gap, not fresh data.
    produced: std::sync::Mutex<std::collections::HashMap<String, i64>>,
    /// per (rule, entity) with renotify on_label_change, the label's
    /// value at the last pass that had a row.
    label_keys: std::sync::Mutex<std::collections::HashMap<(String, String), String>>,
    /// PanelSpecs made from pins, by pin id (a pin's fields never
    /// change, so each is built once; the strings live for the process).
    pin_specs: std::sync::Mutex<std::collections::HashMap<i64, PanelSpec>>,
    /// run-event sources already backfilled from history this process.
    backfilled: std::sync::Mutex<std::collections::HashSet<String>>,
    /// the panel ids degraded by the catalog type cross-check, computed
    /// once from /api/v1/metadata on the first pass and stored (the set, not
    /// the metadata map, so later passes clone a handful of ids, not thousands
    /// of metric names). `None` = not computed yet; a failed or empty read is
    /// stored as an empty set, so metadata — optional in Prometheus-compatible
    /// backends — is read once and never retried, and a panel is never degraded
    /// on a missing endpoint.
    meta: std::sync::Mutex<Option<std::collections::HashSet<&'static str>>>,
    /// the logs stores, for status reports.
    logs: crate::logs::Stores,
}

impl Poller {
    /// Run `log` the first time `(key, kind)` is seen. A poisoned lock is
    /// recovered, never unwrapped.
    fn warn_once(&self, key: &str, kind: &str, log: impl FnOnce()) {
        let mut set = self.warned.lock().unwrap_or_else(|p| p.into_inner());
        if set.insert(format!("{kind}:{key}")) {
            log();
        }
    }

    pub fn new(
        cfg: Arc<Config>,
        db: Arc<Db>,
        discovery: Arc<Discovery>,
        cache: Arc<Cache>,
        pushover: Arc<Pushover>,
    ) -> Self {
        let prom = PromClient::new(&cfg.backends.metrics, cfg.backends.metrics_auth.clone());
        let cfg_for_specs = Arc::clone(&cfg);
        let logs = crate::logs::Stores::new(&cfg.backends, std::time::Duration::from_secs(10));
        Self {
            cfg,
            db,
            prom,
            discovery,
            cache,
            pushover,
            catalog: crate::catalog::Catalog::current(),
            sched_specs: sched_specs(&cfg_for_specs),
            meta: std::sync::Mutex::new(None),
            rings: std::sync::Mutex::new(std::collections::HashMap::new()),
            last_discovery: std::sync::atomic::AtomicI64::new(0),
            last_pass: std::sync::atomic::AtomicI64::new(0),
            last_data_ts: std::sync::atomic::AtomicI64::new(0),
            warned: std::sync::Mutex::new(std::collections::HashSet::new()),
            report_read_ok: std::sync::Mutex::new(std::collections::HashMap::new()),
            produced: std::sync::Mutex::new(std::collections::HashMap::new()),
            label_keys: std::sync::Mutex::new(std::collections::HashMap::new()),
            backfilled: std::sync::Mutex::new(std::collections::HashSet::new()),
            pin_specs: std::sync::Mutex::new(std::collections::HashMap::new()),
            logs,
        }
    }

    /// The synthetic backend-health rule (no expr; evaluated in-process).
    pub fn backend_rule(&self) -> crate::config::Rule {
        crate::config::Rule {
            id: BACKEND_STALE_RULE_ID.into(),
            summary: String::new(),
            description: String::new(),
            expr: String::new(),
            entity: "backend".into(),
            severity: crate::config::Severity::Page,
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

    /// the synthetic query-budget rule (no expr; evaluated in-process).
    pub fn budget_rule(&self) -> crate::config::Rule {
        crate::config::Rule {
            id: QUERY_BUDGET_RULE_ID.into(),
            entity: "curlew".into(),
            severity: crate::config::Severity::Warn,
            ..self.backend_rule()
        }
    }

    /// Run forever until the process is told to stop.
    pub async fn run(self: Arc<Self>) {
        let cadence = Duration::from_secs(self.cfg.poll.cadence.secs().max(5) as u64);
        let mut tick = tokio::time::interval(cadence);
        loop {
            // a pin/hide from the UI wakes the loop early.
            tokio::select! {
                _ = tick.tick() => {}
                _ = self.cache.wake.notified() => {}
            }
            match self.pass().await {
                Ok(passed) => tracing::debug!(passed, "poll pass complete"),
                Err(e) => {
                    let _ = self.db.incr("curlew_passes_total", "outcome=\"error\"", 1);
                    tracing::warn!(error = %e, "poll pass failed")
                }
            }
        }
    }

    /// One evaluation pass.
    pub async fn pass(&self) -> anyhow::Result<bool> {
        let started = std::time::Instant::now();
        let now = chrono::Utc::now().timestamp();
        let mut queries = 0usize;
        let budget = self.cfg.poll.max_queries_per_pass;

        // 1. Discovery, on its own slower cadence.
        let mut entities = self.db.list_entities()?;
        if now
            - self
                .last_discovery
                .load(std::sync::atomic::Ordering::Relaxed)
            >= self.cfg.discovery.refresh.secs()
        {
            match self.discovery.refresh().await {
                Ok(_) => self
                    .last_discovery
                    .store(now, std::sync::atomic::Ordering::Relaxed),
                Err(e) => tracing::warn!(error = %e, "discovery refresh failed"),
            }
            entities = self.db.list_entities()?;
        }
        let hosts: Vec<String> = entities
            .iter()
            .filter(|e| e.kind == "host")
            .map(|e| e.name.clone())
            .collect();
        let services: Vec<String> = entities
            .iter()
            .filter(|e| e.kind == "service")
            .map(|e| e.name.clone())
            .collect();

        // 2. Backend freshness: age (seconds) of the newest sample across the fleet.
        let sample_age = self.backend_sample_age(&mut queries).await;
        let backend_status = match sample_age {
            Some(age) => {
                if age <= self.cfg.alerts.backend_stale_after.secs() {
                    crate::cache::BackendStatus::Ok
                } else {
                    crate::cache::BackendStatus::Stale
                }
            }
            None => crate::cache::BackendStatus::Down,
        };
        // Data clock for the alert state machine: the timestamp of the newest
        // sample (wall now minus sample age). When the backend is unreachable
        // it is held at the last known data timestamp — never wall
        // clock — so a gap never advances or clears alerts. Before any data
        // has been seen the clock starts at `now`: rule queries fail, so it
        // cannot move anything.
        let data_ts = match sample_age {
            Some(age) => {
                let ts = now - age;
                self.last_data_ts
                    .store(ts, std::sync::atomic::Ordering::Relaxed);
                ts
            }
            None => {
                let ts = self.last_data_ts.load(std::sync::atomic::Ordering::Relaxed);
                if ts > 0 {
                    ts
                } else {
                    now
                }
            }
        };

        // 2b. Backend health as an alert: the synthetic rule feeds on
        // the freshness probe, needs no query, and advances on wall clock —
        // its data source is the backend itself, so the data clock is frozen
        // by the very condition being watched.
        if let Err(e) = self.backend_stale_check(sample_age, now).await {
            tracing::warn!(error = %e, "backend_stale check failed");
        }

        // 2d. Host change events (reboot, kernel
        // change, reboot required) from three fleet-wide instant queries.
        // A failed query warns and changes nothing; a first-seen host only
        // records its state, so there is no event storm on first start or
        // after a db reset.
        self.host_change_events(&hosts, &mut queries, budget, now)
            .await;

        // 2e. Every host's failed units, for the
        // opt-in curlew.host.unit_failed rule — one fleet-wide instant
        // query, the same degrade-first order as the host change check.
        let failed_units = self.failed_units(&hosts, &mut queries, budget, now).await;
        // the expected timers' last triggers, for the per-service
        // units rules; one query, only when some service expects a timer.
        let timer_triggers = self.timer_triggers(&hosts, &mut queries, budget, now).await;
        // which hosts are being scraped — the units and job
        // rules' gap authority (a missing timer or success is a gap
        // while some host is not scraped).
        let host_up = self.host_up(&hosts, &mut queries, budget, now).await;
        // each report-declaring service's newest status report (one
        // logs query each, outside the metrics budget): runs recorded on id
        // change, build changes become deploys, the report rule's input.
        let (reports, report_facts) = self.status_reports(now).await;
        let beats = self.log_beats(now).await;

        // 2c. Relayed telemetry (ARCH D12): services that declare a
        // produced-at clock (relayed telemetry) are dated by when their
        // numbers were made, not when they were scraped. A frozen relay is
        // re-served by node_exporter with fresh scrape times forever; its
        // produced-at stops, so the entity goes stale and its alerts hold.
        let stale_after = now - self.cfg.discovery.stale_grace.secs();
        let produced = self
            .produced_at_clocks(&services, &mut queries, budget, now)
            .await;
        let own_clock = |name: &str| self.cfg.produced_at(name).is_some();
        // rules outrank panels. Reserve one query per rule instance
        // (plus its samples_expr) before any panel is fetched; panels
        // degrade first when the cap is tight. The formula lives in
        // alert::rule_reserve so doctor checks the same number.
        let instances = alert::expand_rules(&self.cfg.alerts.rules, &hosts, &services);
        // a display is reserved for rules holding now; if the states
        // can't be read, for every rule (the old worst case), never fewer.
        let held: Option<std::collections::HashSet<(String, String)>> =
            self.db.load_alert_states().ok().map(|states| {
                states
                    .into_iter()
                    .filter(|s| matches!(s.state.as_str(), "pending" | "firing" | "acked"))
                    .map(|s| (s.rule_id, s.entity))
                    .collect()
            });
        let rule_reserve = alert::rule_reserve(&instances, |i| {
            held.as_ref()
                .is_none_or(|h| h.contains(&(i.rule.id.clone(), i.entity.clone())))
        });
        let mut panels_skipped = 0usize;
        let mut rules_skipped = 0usize;
        // name the skipped rule instances (not just count them) and
        // track what they would have cost, so the pass's demand is honest.
        let mut skipped_rules: Vec<crate::cache::SkippedRule> = Vec::new();
        let mut rules_skipped_cost = 0usize;
        // each service's job rules, keyed by rule id —
        // (value, sentence). A missing entry is a gap: the rule holds.
        let mut job_evals: std::collections::HashMap<String, (f64, String)> =
            std::collections::HashMap::new();
        let relay_gap =
            |name: &str| own_clock(name) && produced.get(name).is_none_or(|t| *t < stale_after);

        // 3. Panel series per entity (within budget). Deploy events are read
        // once per pass from the JSONL event log (D9); they draw the chart
        // ticks and the deploy feed items from the same data.
        // read the declared event series; a new value is
        // one event at that value. Then the deploy list merges the POSTed
        // JSONL deploys with the series-read ones (D9 secondary source).
        self.read_event_sources(&services, &mut queries, budget, now)
            .await;
        let deploys = self.read_deploys(now);
        // The chart markers: deploys, plus each host's reboots and kernel
        // changes as tracked action lines (owner, 2026-10-02). Only the
        // charts get these; the deploy feed items stay deploys.
        let marks: Vec<Deploy> = deploys
            .iter()
            .cloned()
            .chain(
                self.db
                    .service_events_since(now - 86_400)
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|e| {
                        let note = match e.1.as_str() {
                            "reboot" => "reboot".to_string(),
                            "kernel" => {
                                format!("kernel {}", e.4.split(" (was").next().unwrap_or(""))
                            }
                            _ => return None,
                        };
                        Some(Deploy {
                            at: e.2,
                            entity: e.0,
                            note: Some(note),
                        })
                    }),
            )
            .collect();
        // window SLOs from the run events (no query).
        let run_events = self
            .db
            .service_events_since(now - 40 * 86_400)
            .unwrap_or_default();
        let slo_views: Vec<(String, crate::cache::SloView)> = self
            .cfg
            .slos
            .iter()
            .map(|slo| {
                // a verdict-sourced SLO counts the reported runs.
                let (events, note) = slo_events(&self.db, slo, &run_events, now);
                let mut v = window_slo(&events, slo, now);
                v.note = note;
                (slo.entity.clone(), v)
            })
            .collect();
        // pins and hides from the UI, read once per pass.
        let pins = self.db.pins().unwrap_or_default();
        let hidden = self.db.hidden_panels().unwrap_or_default();
        // the backend's /api/v1/metadata, read once on
        // the first pass; a panel whose declared type disagrees with the
        // backend's is a plain line (no threshold, no tone) for every pass.
        let degraded = self.degraded_panels().await;
        // review: each entity's units timer gap, computed once
        // per pass so the units rule and the Units card hold or fire
        // together and can never disagree.
        let mut units_gaps: std::collections::HashMap<String, bool> =
            std::collections::HashMap::new();
        let mut entity_snaps = Vec::new();
        for e in &entities {
            let kind = match EntityKind::parse(&e.kind) {
                Some(k) => k,
                None => continue,
            };
            // a scheduled service's page is its runs, not the
            // request panels — those would be empty for a batch daemon.
            let svc_cfg = self.cfg.services.iter().find(|s| s.name == e.name);
            let sched = svc_cfg
                .filter(|s| s.profile == crate::config::Profile::Scheduled)
                .and_then(|s| s.schedule.as_ref());
            let mut specs: Vec<PanelSpec> = match sched {
                Some(_) => self.sched_specs.get(&e.name).into_iter().cloned().collect(),
                None => self.catalog.panels_for(kind).into_iter().cloned().collect(),
            };
            specs.extend(self.pinned_specs(&pins, kind, &e.name));
            specs.retain(|s| {
                !hidden
                    .iter()
                    .any(|(pid, ent)| pid == s.id && (ent.is_empty() || ent == &e.name))
            });
            let ticks = deploy_ticks(&marks, &e.name);
            let mut panels = Vec::new();
            let schedule = match sched {
                Some(sc) => Some(
                    self.read_schedule(
                        &e.name,
                        sc,
                        &mut queries,
                        budget.saturating_sub(rule_reserve),
                        now,
                    )
                    .await,
                ),
                None => None,
            };
            for spec in specs {
                if queries + rule_reserve >= budget {
                    panels_skipped += 1;
                    panels.push(Panel {
                        id: spec.id.to_string(),
                        title: spec.title.to_string(),
                        unit: spec.unit.to_string(),
                        current: None,
                        tone: String::new(),
                        series: PanelSeries::default(),
                        left_out: true,
                    });
                    continue;
                }
                queries += 1;
                let mut panel = match self
                    .fetch_panel(&spec, &e.name, &ticks, degraded.contains(spec.id))
                    .await
                {
                    Ok(panel) => panel,
                    Err(e) => {
                        tracing::debug!(entity = %e, panel = spec.id, error = %e, "panel fetch failed");
                        continue;
                    }
                };
                // name the deciding series of a "which" panel.
                if let Some(t) = self
                    .which_title(&spec, &e.name, &mut queries, budget, rule_reserve)
                    .await
                {
                    panel.title = t;
                }
                panels.push(panel);
            }
            // NOTE: last_seen advances only on discovery — the
            // time-bounded label-values window is the freshness authority.
            // Panel points must NOT touch it: rate(...[5m]) evaluates fresh
            // at `now` from stale raw samples, so a dead entity's panels look
            // current for up to the rate window and would keep it alive
            // forever (real-Prometheus job; the fake never extrapolates).
            // Config validation keeps refresh <= stale_grace/2 so a healthy
            // entity never looks stale between discovery refreshes.
            // Track band: reuse the first panel's series if present.
            let track = panels
                .first()
                .map(|p| p.series.points.clone())
                .unwrap_or_default();
            // the Units card from
            // the same data the units rules read; `None` on a gap, so the
            // page never shows "all running" on missing data.
            let units_gap = units_timer_gap(
                &self.cfg,
                e,
                &hosts,
                timer_triggers.as_ref(),
                host_up.as_ref(),
            );
            units_gaps.insert(e.name.clone(), units_gap);
            let units = if units_gap {
                None
            } else {
                units_view(
                    &self.cfg,
                    &hosts,
                    e,
                    failed_units.as_ref(),
                    timer_triggers.as_ref(),
                    now,
                )
            };
            // the service's declared jobs — one instant
            // query per declared expression, counted in the budget like
            // the units queries. A job whose last_success query failed or
            // was budget-skipped is a gap: no row, and the rule holds.
            let mut jobs: Vec<crate::cache::JobRow> = Vec::new();
            if let Some(s) = svc_cfg {
                if !s.jobs.is_empty() {
                    let samples = self
                        .job_samples(
                            s,
                            &e.name,
                            e.host.as_deref(),
                            host_up.as_ref(),
                            &mut queries,
                            budget,
                            now,
                        )
                        .await;
                    for (j, sample) in s.jobs.iter().zip(&samples) {
                        if let (Some(row), Some((value, rule_sentence))) =
                            judge_job(&e.name, j, sample.as_ref(), now)
                        {
                            job_evals.insert(
                                crate::config::job_rule_id(&e.name, &j.name),
                                (value, rule_sentence),
                            );
                            jobs.push(row);
                        }
                    }
                }
            }
            entity_snaps.push(EntitySnapshot {
                entity: std::clone::Clone::clone(e),
                panels,
                track,
                stale: backend_status != crate::cache::BackendStatus::Ok || relay_gap(&e.name),
                produced_at: produced.get(&e.name).copied(),
                schedule,
                slos: slo_views
                    .iter()
                    .filter(|(ent, _)| ent == &e.name)
                    .map(|(_, v)| v.clone())
                    .collect(),
                units,
                jobs,
                ratio_slos: vec![],
            });
        }

        // 4. Alert evaluation.
        let repeat_interval = self.cfg.alerts.repeat_interval.secs();
        let silences = self.db.active_silences(now)?;
        // each ratio SLO's card view, collected as
        // its rule is evaluated, joined onto the entity's snapshot below.
        let mut ratio_views: Vec<(String, crate::cache::RatioSloView)> = Vec::new();
        for inst in &instances {
            // an SLO out of budget fires its built-in rule (wall
            // clock; the run events are the data).
            if let Some(slo_id) = inst.rule.id.strip_prefix(crate::config::SLO_RULE_PREFIX) {
                if let Some((_, v)) = slo_views.iter().find(|(_, v)| v.id == slo_id) {
                    let over = v.bad > v.allowed_bad;
                    let summary =
                        crate::narrate::render_rule(&inst.rule.summary, &inst.entity, None, "");
                    let description = format!(
                        "{} bad days of {} allowed in the last {} counted",
                        v.bad, v.allowed_bad, v.counted
                    );
                    self.apply_evaluation(
                        &inst.rule,
                        &inst.entity,
                        inst.severity,
                        Some(if over { 1.0 } else { -1.0 }),
                        f64::INFINITY,
                        now,
                        now,
                        repeat_interval,
                        &silences,
                        &summary,
                        &description,
                        None,
                        None,
                    )
                    .await?;
                } else if let Some(slo) = self.cfg.ratio_slos.iter().find(|s| s.id == slo_id) {
                    // part 2 (SLO_RATIO §3): a ratio SLO's
                    // multiwindow burn rates; a gap (failed query,
                    // unreadable window, budget spent) holds the rule,
                    // never clears it.
                    let (value, samples, summary, description, view) =
                        self.ratio_slo_eval(slo, &mut queries, budget, now).await;
                    ratio_views.push((inst.entity.clone(), view));
                    self.apply_evaluation(
                        &inst.rule,
                        &inst.entity,
                        inst.severity,
                        value,
                        samples,
                        now,
                        now,
                        repeat_interval,
                        &silences,
                        &summary,
                        &description,
                        None,
                        None,
                    )
                    .await?;
                }
                continue;
            }
            // the built-in relay-gap rule reads the
            // produced-at clock, not a query, and advances on wall clock —
            // its data source is frozen by the very condition it watches
            // (as curlew_backend_stale). Host down reads differently from
            // relay stuck: unknown is not down.
            if inst
                .rule
                .id
                .starts_with(crate::config::RELAY_STALE_RULE_PREFIX)
            {
                let gap = relay_gap(&inst.entity);
                let host_quiet = entities
                    .iter()
                    .find(|e| e.name == inst.entity)
                    .and_then(|e| e.host.clone())
                    .and_then(|h| {
                        entities
                            .iter()
                            .find(|e| e.name == h)
                            .map(|e| (h, e.last_seen < stale_after))
                    })
                    .filter(|(_, quiet)| *quiet)
                    .map(|(h, _)| h);
                let last = produced
                    .get(&inst.entity)
                    .map(|t| crate::narrate::clock(*t));
                let summary = match &host_quiet {
                    Some(h) => {
                        format!("{} is unknown: its host {h} stopped reporting", inst.entity)
                    }
                    None => format!("{}'s telemetry stopped", inst.entity),
                };
                let description = match &last {
                    Some(t) => format!("last produced at {t}; its alerts hold until it resumes"),
                    None => "no telemetry produced yet; its alerts hold until it arrives".into(),
                };
                // A backend that doesn't answer can't say whether telemetry stopped: hold (12 Dec reboot).
                let v = (backend_status == crate::cache::BackendStatus::Ok).then_some(if gap {
                    1.0
                } else {
                    -1.0
                });
                self.apply_evaluation(
                    &inst.rule,
                    &inst.entity,
                    inst.severity,
                    v,
                    f64::INFINITY,
                    now,
                    now,
                    repeat_interval,
                    &silences,
                    &summary,
                    &description,
                    None,
                    None,
                )
                .await?;
                continue;
            }
            // the built-in unit-failed host rule
            // reads the per-host failed units from the one fleet-wide query
            // above — no query of its own, like the relay-gap rule.
            if inst.rule.id == crate::config::HOST_UNIT_FAILED_RULE {
                // A skipped or failed query is a gap: held, never resolved.
                let Some(fu) = failed_units.as_ref() else {
                    self.apply_evaluation(
                        &inst.rule,
                        &inst.entity,
                        inst.severity,
                        None,
                        f64::INFINITY,
                        now,
                        now,
                        repeat_interval,
                        &silences,
                        "",
                        "",
                        None,
                        None,
                    )
                    .await?;
                    continue;
                };
                let failed = fu.get(&inst.entity).cloned().unwrap_or_default();
                let summary = if failed.is_empty() {
                    format!("{} has no failed units", inst.entity)
                } else {
                    format!(
                        "{} has {} failed unit{} ({})",
                        inst.entity,
                        failed.len(),
                        if failed.len() == 1 { "" } else { "s" },
                        failed.join(", "),
                    )
                };
                let v = Some(if failed.is_empty() {
                    -1.0
                } else {
                    failed.len() as f64
                });
                self.apply_evaluation(
                    &inst.rule,
                    &inst.entity,
                    inst.severity,
                    v,
                    f64::INFINITY,
                    now,
                    now,
                    repeat_interval,
                    &silences,
                    &summary,
                    "",
                    None,
                    None,
                )
                .await?;
                continue;
            }
            // a fact rule, from the facts of a current report.
            // No current report, or the fact missing or of another type, is
            // a gap: held, never resolved (the report rule says why).
            if let Some(rest) = inst.rule.id.strip_prefix(crate::config::FACT_RULE_PREFIX) {
                let svc = inst.entity.as_str();
                let fact = rest.strip_prefix(&format!("{svc}.")).unwrap_or(rest);
                let alert = self
                    .cfg
                    .services
                    .iter()
                    .find(|s| s.name == svc)
                    .and_then(|s| s.report.as_ref())
                    .and_then(|r| r.alerts.iter().find(|a| a.fact == fact));
                let got = alert.and_then(|a| {
                    let when = crate::config::FactWhen::parse(&a.when)?;
                    let v = report_facts.get(svc)?.get(fact)?;
                    Some((when.test(v)?, v.clone(), a))
                });
                let (v, summary, description) = match got {
                    Some((hit, val, a)) => {
                        let shown = match &val {
                            serde_json::Value::String(t) => t.clone(),
                            other => other.to_string(),
                        };
                        let fill =
                            |t: &str| t.replace("{{entity}}", svc).replace("{{value}}", &shown);
                        let summary = if a.summary.is_empty() {
                            format!("{svc}'s {fact} is {shown}")
                        } else {
                            fill(&a.summary)
                        };
                        (
                            Some(if hit { 1.0 } else { -1.0 }),
                            summary,
                            fill(&a.description),
                        )
                    }
                    None => (None, String::new(), String::new()),
                };
                self.apply_evaluation(
                    &inst.rule,
                    &inst.entity,
                    inst.severity,
                    v,
                    f64::INFINITY,
                    now,
                    now,
                    repeat_interval,
                    &silences,
                    &summary,
                    &description,
                    None,
                    None,
                )
                .await?;
                continue;
            }
            // a shipping host's beat. A store that didn't answer is
            // a gap: held, never resolved.
            if let Some(host) = inst
                .rule
                .id
                .strip_prefix(crate::config::LOGS_BEAT_RULE_PREFIX)
            {
                let (v, summary) = match beats.get(host) {
                    Some(Some((age, summary))) => (Some(*age as f64 - 3600.0), summary.clone()),
                    _ => (None, String::new()),
                };
                self.apply_evaluation(
                    &inst.rule,
                    &inst.entity,
                    inst.severity,
                    v,
                    f64::INFINITY,
                    now,
                    now,
                    repeat_interval,
                    &silences,
                    &summary,
                    "",
                    None,
                    None,
                )
                .await?;
                continue;
            }
            // a service's report rule. No entry, or a logs backend
            // that did not answer, is a gap: held, never resolved.
            if inst.rule.id.starts_with(crate::config::REPORT_RULE_PREFIX) {
                let (v, summary) = match reports.get(&inst.entity).cloned().flatten() {
                    Some((0, s)) => (Some(-1.0), s),
                    Some((n, s)) => (Some(n as f64), s),
                    None => (None, String::new()),
                };
                self.apply_evaluation(
                    &inst.rule,
                    &inst.entity,
                    inst.severity,
                    v,
                    f64::INFINITY,
                    now,
                    now,
                    repeat_interval,
                    &silences,
                    &summary,
                    "",
                    None,
                    None,
                )
                .await?;
                continue;
            }
            // a service's job rule, from the job instant
            // queries above. A gap (query failed or budget spent) holds
            // the rule; it never resolves it.
            if inst.rule.id.starts_with(crate::config::JOB_RULE_PREFIX) {
                let (v, summary) = match job_evals.get(&inst.rule.id) {
                    Some((v, s)) => (Some(*v), s.clone()),
                    None => (None, String::new()),
                };
                self.apply_evaluation(
                    &inst.rule,
                    &inst.entity,
                    inst.severity,
                    v,
                    f64::INFINITY,
                    now,
                    now,
                    repeat_interval,
                    &silences,
                    &summary,
                    "",
                    None,
                    None,
                )
                .await?;
                continue;
            }
            // a service's units rule, from the same fleet-wide unit
            // queries. A gap in either (or an unknown host) holds the rule.
            if let Some(svc) = inst.rule.id.strip_prefix(crate::config::UNITS_RULE_PREFIX) {
                let units = self
                    .cfg
                    .units_alerting()
                    .find(|(s, _)| s.name == svc)
                    .map(|(_, u)| u.clone());
                let need_timers = units.as_ref().is_some_and(|u| !u.expect.is_empty());
                let eval = match (units, failed_units.as_ref()) {
                    (Some(u), Some(fu)) if !need_timers || timer_triggers.is_some() => {
                        let empty = std::collections::HashMap::new();
                        let tt = timer_triggers.as_ref().unwrap_or(&empty);
                        let problems = units_problems(
                            &inst.entity,
                            entities
                                .iter()
                                .find(|e| e.name == inst.entity)
                                .and_then(|e| e.host.as_deref()),
                            &hosts,
                            &u,
                            fu,
                            tt,
                            now,
                        );
                        // an expected timer with no trigger on
                        // any host is a gap while some host is not scraped
                        // (or the up query failed) — the same gap the Units
                        // card holds, computed once per pass.
                        if units_gaps.get(&inst.entity).copied().unwrap_or(false) {
                            None
                        } else {
                            Some(problems)
                        }
                    }
                    _ => None,
                };
                let (v, summary) = match eval {
                    Some((0, s, _)) => (Some(-1.0), s),
                    Some((n, s, _)) => (Some(n as f64), s),
                    None => (None, String::new()),
                };
                self.apply_evaluation(
                    &inst.rule,
                    &inst.entity,
                    inst.severity,
                    v,
                    f64::INFINITY,
                    now,
                    now,
                    repeat_interval,
                    &silences,
                    &summary,
                    "",
                    None,
                    None,
                )
                .await?;
                continue;
            }
            // an entity with its own clock evaluates on it; while its
            // telemetry is older than the grace the value is a gap (None) —
            // held, never advanced or cleared on frozen numbers.
            let inst_ts = if own_clock(&inst.entity) {
                produced.get(&inst.entity).copied().unwrap_or(data_ts)
            } else {
                data_ts
            };
            let gap = relay_gap(&inst.entity);
            if !gap && queries >= budget {
                rules_skipped += 1;
                if !inst.rule.expr.is_empty() {
                    // Its worst-case demand: display counted as if the rule held.
                    rules_skipped_cost += 1
                        + usize::from(inst.rule.samples_expr.is_some())
                        + usize::from(inst.rule.display.is_some());
                    skipped_rules.push(crate::cache::SkippedRule {
                        rule_id: inst.rule.id.clone(),
                        entity: inst.entity.clone(),
                        summary: format!(
                            "{} on {} was not checked: the query budget ({budget} per pass) ran out",
                            inst.rule.id, inst.entity
                        ),
                    });
                }
                continue;
            }
            let expr = crate::catalog::render(&inst.rule.expr, &inst.entity);
            let queried = if gap {
                None
            } else {
                queries += 1;
                Some(self.prom.query(&expr, now as f64).await)
            };
            let mut deciding: Option<std::collections::BTreeMap<String, String>> = None;
            let value = match queried {
                None => None,
                Some(queried) => match queried {
                    Ok(rows) => {
                        let (v, matched) =
                            rule_value(&rows, &inst.entity, &self.cfg.discovery.service_label);
                        deciding = rule_row(&rows, &inst.entity, &self.cfg.discovery.service_label);
                        let key = format!("{}/{}", inst.rule.id, inst.entity);
                        // a rule whose sentence names a label of the
                        // deciding row ({{book}}) is per-series by
                        // design — several rows are expected, not a mistake.
                        if matched > 1
                            && !per_series_by_design(
                                &inst.rule.summary,
                                &inst.rule.description,
                                deciding.as_ref(),
                            )
                        {
                            self.warn_once(&key, "multi", || {
                            tracing::warn!(rule = %inst.rule.id, entity = %inst.entity, rows = matched,
                                "rule returned more than one row for the entity; using the max (wrap with max by () to silence)")
                        });
                        }
                        if rows.is_empty() && backend_status == crate::cache::BackendStatus::Ok {
                            // An empty result is a data gap and holds
                            // the state; say so once, because a rule whose healthy
                            // state is "no sample" can never resolve.
                            self.warn_once(&key, "empty", || {
                            tracing::warn!(rule = %inst.rule.id, entity = %inst.entity,
                                "rule returned no sample from a fresh backend; held as a data gap (use `bool` / `or vector(0)`)")
                        });
                        }
                        v
                    }
                    Err(e) => {
                        tracing::warn!(rule = %inst.rule.id, error = %e, "rule query failed");
                        None
                    }
                },
            };

            // Low-traffic guard: a real window sample count
            // when the rule declares samples_expr; the guard is explicitly
            // skipped (never faked) otherwise. A failed count query is
            // unknown, so it can neither hold nor clear an alert. INFINITY
            // makes `low_traffic` false, i.e. the guard is satisfied.
            let samples = match (&inst.rule.samples_expr, value) {
                (Some(count_expr), Some(_)) if queries < budget => {
                    queries += 1;
                    let count_expr = crate::catalog::render(count_expr, &inst.entity);
                    match self.prom.query(&count_expr, now as f64).await {
                        Ok(rows) => rows.iter().find_map(|(_, val)| *val).unwrap_or(0.0),
                        Err(e) => {
                            tracing::warn!(rule = %inst.rule.id, error = %e, "samples_expr failed; guard skipped");
                            f64::INFINITY
                        }
                    }
                }
                _ => f64::INFINITY, // no samples_expr, or no value this pass
            };

            // the sentence carries the quantity a person
            // cares about. While the condition holds, the rule's `display`
            // expression (if any) is that number; the decision stays `value`.
            let shown = match (&inst.rule.display, value) {
                (Some(dexpr), Some(v)) if v > 0.0 && queries < budget => {
                    queries += 1;
                    let dexpr = crate::catalog::render(dexpr, &inst.entity);
                    match self.prom.query(&dexpr, now as f64).await {
                        Ok(rows) => {
                            rule_value(&rows, &inst.entity, &self.cfg.discovery.service_label).0
                        }
                        Err(e) => {
                            tracing::warn!(rule = %inst.rule.id, error = %e, "display query failed; the sentence shows no number");
                            None
                        }
                    }
                }
                // a rule that declares `display` never shows its own
                // value in the display's unit ("expires in 1.0 days"): with no
                // display value (empty, failed, skipped for budget or not
                // breaching) the sentence has no number.
                (Some(_), _) => None,
                _ => value,
            };
            let unit = inst.rule.unit.as_deref().unwrap_or("");
            // A rule that declares its quantity always shows it in the
            // title: append it when the template does not place {{value}}.
            let title_tpl = if inst.rule.display.is_none()
                || inst.rule.summary.contains("{{value}}")
                || shown.is_none()
            {
                inst.rule.summary.clone()
            } else {
                format!("{} ({{{{value}}}})", inst.rule.summary)
            };
            let summary = fill_labels(
                &crate::narrate::render_rule(&title_tpl, &inst.entity, shown, unit),
                deciding.as_ref(),
            );
            let description = fill_labels(
                &crate::narrate::render_rule(&inst.rule.description, &inst.entity, shown, unit),
                deciding.as_ref(),
            );
            self.apply_evaluation(
                &inst.rule,
                &inst.entity,
                inst.severity,
                value,
                samples,
                inst_ts,
                now,
                repeat_interval,
                &silences,
                &summary,
                &description,
                shown,
                match &inst.rule.renotify {
                    Some(crate::config::Renotify::OnLabelChange(l)) => {
                        deciding.as_ref().and_then(|d| d.get(l)).map(String::as_str)
                    }
                    _ => None,
                },
            )
            .await?;
        }

        // a hit cap is a config problem worth one warning, repeated
        // only when the shortfall changes.
        if panels_skipped + rules_skipped > 0 {
            let key = format!("{panels_skipped}/{rules_skipped}");
            self.warn_once(&key, "budget", || {
                tracing::warn!(
                    budget,
                    panels_skipped,
                    rules_skipped,
                    "query budget reached (max_queries_per_pass): panels degrade first, then rules"
                )
            });
        }

        // a pass that needs 99% of the budget warns (owner, 1 Nov),
        // so a chart left out is known, not just missing. Demand counts what
        // the cap skipped, so it can read above 100%.
        let demand = queries + panels_skipped + rules_skipped_cost;
        let hit = demand * 100 >= budget * 99;
        let summary = format!(
            "Curlew's query budget is {}% used: a pass needs {demand} of {budget} queries",
            demand * 100 / budget.max(1)
        );
        let description = if panels_skipped + rules_skipped > 0 {
            format!("{panels_skipped} charts were not drawn and {rules_skipped} rule checks were skipped. Raise [poll] max_queries_per_pass or trim queries.")
        } else {
            "Nothing is left out yet. Raise [poll] max_queries_per_pass or trim queries before charts go missing.".to_string()
        };
        self.apply_evaluation(
            &self.budget_rule(),
            "curlew",
            crate::config::Severity::Warn,
            Some(if hit { 1.0 } else { -1.0 }),
            f64::INFINITY,
            now,
            now,
            repeat_interval,
            &silences,
            &summary,
            &description,
            Some(demand as f64),
            None,
        )
        .await?;

        // 4a. An alert whose rule is no longer configured (its file
        // or module entry removed) can never be evaluated again, so it would
        // stay active forever. Close it as resolved — by the rule id only,
        // never because an entity went missing (that is a gap) — and send
        // nothing.
        let known: std::collections::HashSet<&str> = self
            .cfg
            .alerts
            .rules
            .iter()
            .map(|r| r.id.as_str())
            .chain([BACKEND_STALE_RULE_ID, QUERY_BUDGET_RULE_ID])
            .collect();
        match self.db.close_orphan_states(&known, now) {
            Ok(closed) => {
                for (rule, entity) in closed {
                    tracing::info!(rule = %rule, entity = %entity, "alert closed: its rule is no longer configured");
                }
            }
            Err(e) => tracing::warn!(error = %e, "closing alerts of removed rules failed"),
        }

        // 4b. Entity status computed in the pass (ARCH §3).
        // "down" means not answering: only a liveness rule
        // (`curlew.alive.*`) firing or acked says so. Any other active
        // page or warn alert is "degraded" — a host running hot is not
        // down. Stale when there is no fresh data, else ok. A held
        // firing alert keeps the entity where it is through a data gap;
        // an entity without a fresh sample is never green.
        let mut alert_rank: std::collections::HashMap<&str, u8> = std::collections::HashMap::new();
        let states = self.db.load_alert_states()?;
        for s in &states {
            if s.state != "firing" && s.state != "acked" {
                continue;
            }
            if s.rule_id == BACKEND_STALE_RULE_ID
                || s.rule_id
                    .starts_with(crate::config::RELAY_STALE_RULE_PREFIX)
            {
                continue; // freshness has its own word: "stale", not down/degraded
            }
            let rule = self.cfg.alerts.rules.iter().find(|r| r.id == s.rule_id);
            // "down" is reserved for the liveness rule;
            // info never changes an entity's status.
            let rank = match rule.map(|r| r.severity) {
                Some(crate::config::Severity::Page) => {
                    if s.rule_id.starts_with(crate::config::ALIVE_RULE_PREFIX) {
                        2
                    } else {
                        1
                    }
                }
                Some(crate::config::Severity::Info) => 0,
                _ => 1,
            };
            let slot = alert_rank.entry(s.entity.as_str()).or_insert(0);
            if rank > *slot {
                *slot = rank;
            }
        }
        // Re-read the entities so last_seen reflects this pass's touches.
        let mut status_by_name: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for e in self.db.list_entities()? {
            let st = match alert_rank.get(e.name.as_str()).copied().unwrap_or(0) {
                2 => "down",
                1 => "degraded",
                _ if e.last_seen < stale_after || relay_gap(&e.name) => "stale",
                _ => "ok",
            };
            if e.status != st {
                self.db.set_entity_status(&e.name, st)?;
            }
            status_by_name.insert(e.name.clone(), st.to_string());
        }
        for es in &mut entity_snaps {
            if let Some(st) = status_by_name.get(&es.entity.name) {
                es.entity.status = st.clone();
            }
            es.ratio_slos = ratio_views
                .iter()
                .filter(|(ent, _)| ent == &es.entity.name)
                .map(|(_, v)| v.clone())
                .collect();
        }
        // The feed narrates this pass's statuses, not the ones read before
        // they were computed (a relayed entity stays "seen" by discovery
        // while its telemetry is frozen).
        let entities: Vec<crate::db::Entity> = entities
            .into_iter()
            .map(|mut e| {
                if let Some(st) = status_by_name.get(&e.name) {
                    e.status = st.clone();
                }
                e
            })
            .collect();

        // 5. Deliver due Pushover outbox messages — the fresh ones
        // queued by this pass's evaluations and the backoff retries of
        // earlier failures. Runs even when the metrics backend is down:
        // the backend_stale page itself travels through this queue.
        let (out_sent, out_failed) = self.pushover.process_outbox(20).await;
        if out_sent + out_failed > 0 {
            tracing::debug!(
                delivered = out_sent,
                failed = out_failed,
                "outbox processed"
            );
        }

        // pass counters (SQLite, restart-proof).
        let _ = self.db.incr("curlew_passes_total", "outcome=\"ok\"", 1);
        let _ = self.db.incr("curlew_queries_total", "", queries as i64);
        // Keep eight days of per-day Pushover usage.
        if let Some(d) = chrono::DateTime::from_timestamp(now - 8 * 86_400, 0) {
            let _ = self.db.prune_counters(
                crate::pushover::PUSHOVER_DAY,
                &format!("day=\"{}\"", d.format("%Y-%m-%d")),
            );
        }

        // 40 days, so a 30-day window SLO has its history.
        let _ = self.db.prune_service_events(now - 40 * 86_400);

        // 6. Retention prune (cheap enough every pass).
        let cutoff = now - self.cfg.alerts.event_retention.secs();
        if let Ok(n) = self.db.prune_events(cutoff) {
            if n > 0 {
                tracing::debug!(pruned = n, "pruned alert events");
            }
        }
        if let Ok(n) = self.db.prune_outbox(cutoff) {
            if n > 0 {
                tracing::debug!(pruned = n, "pruned delivered outbox rows");
            }
        }

        // 7. Publish snapshot.
        // The synthetic backend rule joins the alert views so its severity
        // (page) renders correctly in the header badge and /alerts.
        let mut all_instances = instances;
        all_instances.push(Instance {
            rule: self.backend_rule(),
            entity: "backend".into(),
            severity: crate::config::Severity::Page,
        });
        all_instances.push(Instance {
            rule: self.budget_rule(),
            entity: "curlew".into(),
            severity: crate::config::Severity::Warn,
        });
        let snap = crate::cache::Snapshot {
            generated_at: now,
            // self-metrics: what the pass cost, for /metrics.
            pass_duration_ms: started.elapsed().as_millis() as u64,
            pass_queries: queries as u64,
            // demand = issued + skipped panels + what the skipped
            // rules would have cost; the pin check compares against this.
            pass_demand: queries as u64 + panels_skipped as u64 + rules_skipped_cost as u64,
            rules_skipped: skipped_rules,
            entities: entity_snaps,
            feed: self.build_feed(&entities, &deploys, now)?,
            alert_states: self.build_alert_views(&all_instances)?,
            backends: vec![crate::cache::BackendHealth {
                name: "metrics".into(),
                url: self.cfg.backends.metrics.clone(),
                status: backend_status,
                sample_age_secs: sample_age,
                last_check: now,
                error: None,
            }],
            silences,
        };
        self.cache.publish(snap);
        // The pass completed: stamp it for the self-watchdog.
        self.last_pass
            .store(now, std::sync::atomic::Ordering::Relaxed);
        Ok(true)
    }

    /// Advance one rule instance through the state machine: load prev state,
    /// step, persist (transition writes state + event; steady state only
    /// refreshes the value, gated on the starting state so a concurrent ack
    /// or silence is never clobbered), and notify on fire/resolve/repeat.
    ///
    /// `step_value` is the condition value fed to `alert::step` (true when
    /// finite and > 0); `display_value` is what is persisted and rendered.
    /// They coincide for PromQL rules and differ for the synthetic backend
    /// rule, whose condition is threshold-crossing while the display is the
    /// raw sample age.
    async fn apply_evaluation(
        &self,
        rule: &crate::config::Rule,
        entity: &str,
        severity: crate::config::Severity,
        step_value: Option<f64>,
        samples: f64,
        data_ts: i64,
        now: i64,
        repeat_interval: i64,
        silences: &[crate::db::Silence],
        summary: &str,
        description: &str,
        display_value: Option<f64>,
        label_key: Option<&str>,
    ) -> anyhow::Result<()> {
        let prev = self
            .db
            .load_alert_states()?
            .into_iter()
            .find(|s| s.rule_id == rule.id && s.entity == entity)
            .unwrap_or(AlertState {
                rule_id: rule.id.clone(),
                entity: entity.to_string(),
                state: "absent".into(),
                since: now,
                for_secs: 0,
                pending_since: None,
                last_notified: None,
                summary: String::new(),
                description: String::new(),
                value: None,
            });

        let for_secs = rule
            .for_duration
            .map(|d| d.secs())
            .unwrap_or_else(|| self.cfg.alerts.default_for.secs());
        // a `silence = "never"` rule ignores every silence, wildcard
        // ones included, so one made before the marker cannot hide it either.
        let never = rule.silence == crate::config::SilencePolicy::Never;
        let silenced = !never
            && silences.iter().any(|s| {
                (s.rule_id.is_empty() || s.rule_id == rule.id)
                    && (s.entity.is_empty() || s.entity == entity)
            });

        let input = alert::EvalInput {
            rule,
            value: step_value,
            samples,
            data_ts,
            wall_now: now,
            for_secs,
            min_samples: self.cfg.alerts.min_samples,
            silenced,
        };
        let out = alert::step(&prev, &input);

        let prev_state = alert::State::parse(&prev.state);
        // on a resolve the deciding row is the labelless `or
        // vector(0)` row, or a liveness row with reason="ok", so the
        // freshly rendered text would drop the firing's words ("… on  is
        // not answering — reason: .", "… is down (ok)"). The firing's (or
        // pending's) words are the summary/description the state row stored last;
        // reuse them for the resolved write, event and page. Every other
        // transition keeps the freshly rendered text.
        // a rule with renotify = "on_display_change" pages again when
        // its display value changes while firing or acked (an ack does not
        // hold it). A gap (no value) is not a change.
        let renotify = rule.renotify == Some(crate::config::Renotify::OnDisplayChange);
        // on_label_change pages when the deciding row's label differs from
        // the last pass's. Kept in memory: after a restart the first pass
        // compares with the stored sentences, which name the label. A gap
        // (no row) keeps the last one.
        let label_changed = label_key.is_some_and(|k| {
            let old = self
                .label_keys
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert((rule.id.clone(), entity.to_string()), k.to_string());
            !silenced
                && out.next == prev_state
                && matches!(prev_state, alert::State::Firing | alert::State::Acked)
                && old.map_or(
                    !prev.summary.contains(k) && !prev.description.contains(k),
                    |o| o != k,
                )
        });
        let display_changed = renotify
            && !silenced
            && out.next == prev_state
            && matches!(prev_state, alert::State::Firing | alert::State::Acked)
            && matches!((prev.value, display_value), (Some(a), Some(b)) if a.is_finite() && b.is_finite() && a != b);
        // from pending too — its display value is gone by then.
        let resolved_from_open = out.next == alert::State::Resolved
            && matches!(
                prev_state,
                alert::State::Pending | alert::State::Firing | alert::State::Acked
            );
        let summary = if resolved_from_open && !prev.summary.is_empty() {
            prev.summary.clone()
        } else {
            summary.to_string()
        };
        let description = if resolved_from_open && !prev.description.is_empty() {
            prev.description.clone()
        } else {
            description.to_string()
        };
        if out.next != prev_state {
            self.db.set_alert_state(
                &rule.id,
                entity,
                out.next.as_str(),
                out.since,
                for_secs,
                out.pending_since,
                prev.last_notified,
                &summary,
                &description,
                display_value,
            )?;
            self.db.insert_alert_event(
                now,
                &rule.id,
                entity,
                out.next.as_str(),
                &summary,
                &description,
                display_value,
                None,
            )?;
        } else if (out.next == alert::State::Firing
            || out.next == alert::State::Pending
            || ((renotify || label_changed) && out.next == alert::State::Acked))
            // a renotify rule keeps its last value through a gap, so
            // a change that lands across the gap still pages. A rule
            // with `display` keeps its last good one through a display miss.
            && !((renotify || rule.display.is_some()) && display_value.is_none())
        {
            // The sentence follows the number while firing; a gap keeps the
            // last good one, and an acked alert keeps its own.
            // a label change pages the new words, so an acked alert takes them too.
            let fresh = (display_value.is_some()
                && (out.next != alert::State::Acked || label_changed))
                .then_some(summary.as_str());
            let _ = self.db.refresh_alert_value(
                &rule.id,
                entity,
                prev_state.as_str(),
                display_value,
                fresh,
            );
        }

        // Notify on transitions to firing/resolved, or on repeat.
        // a silenced instance is still recorded (state + events),
        // but pages nothing — out.notify is step()'s !silenced for the
        // firing/resolved transitions; repeats gate on !silenced directly.
        let to_firing =
            out.next == alert::State::Firing && prev_state != alert::State::Firing && out.notify;
        let to_resolved = out.next == alert::State::Resolved
            && matches!(prev_state, alert::State::Firing | alert::State::Acked)
            && out.notify;
        // info never repeats. Per ARCH §4.1, on_ack = "continue"
        // also repeats an acked alert on the repeat interval; "suppress"
        // (default) holds repeats while acked. A repeat only queues a
        // notification — delivery touches last_notified in place (state-
        // guarded), so the alert stays "acked", never rewritten to firing.
        // an ack never holds a `silence = "never"` rule's repeats.
        let acked_repeat = (self.cfg.alerts.on_ack == crate::config::OnAck::Continue || never)
            && prev_state == alert::State::Acked
            && out.next == alert::State::Acked;
        let repeat_due = severity != crate::config::Severity::Info
            && !silenced // a silenced instance never pages a repeat either
            && prev.last_notified.map(|t| now - t >= repeat_interval).unwrap_or(true)
            && ((out.next == alert::State::Firing && prev_state == alert::State::Firing) || acked_repeat);

        if crate::notify::any_active(&self.cfg)
            && (to_firing || to_resolved || repeat_due || display_changed || label_changed)
        {
            let link = self.pushover.mint_ack_link(&rule.id, entity);
            // DESIGN §4: a repeat through a gap says the last good sentence and number, never "n/a".
            let held =
                display_value.is_none() && !to_firing && !to_resolved && !prev.summary.is_empty();
            let (summary, description, display_value) = if held {
                (prev.summary.clone(), prev.description.clone(), prev.value)
            } else {
                (summary.clone(), description.clone(), display_value)
            };
            // D8: the Pushover message is the event-class template — the
            // same sentence the feed line and the deep-link landing line use.
            let event = crate::narrate::Event {
                fired_at: None,
                class: if rule.id == BACKEND_STALE_RULE_ID {
                    crate::narrate::Class::BackendStale
                } else {
                    crate::narrate::Class::Threshold
                },
                entity: entity.to_string(),
                at: now,
                severity: severity.as_str().to_string(),
                state: out.next.as_str().to_string(),
                summary: summary.clone(),
                description: description.clone(),
                value: display_value
                    .filter(|v| v.is_finite())
                    .map(|v| crate::narrate::fmt_value(v, rule.unit.as_deref().unwrap_or(""))),
                note: None,
            };
            let (title, message) = event.pushover(to_resolved, now);
            // enqueue, never send inline. The outbox delivers on the
            // next pass and retries on the backoff schedule; last_notified
            // is touched on successful delivery, so a failed first page
            // does not also re-fire through the repeat path every pass —
            // the backoff is the only retry (L5, formerly accidental).
            if let Err(e) = self.pushover.queue(
                &rule.id,
                entity,
                out.next.as_str(),
                &title,
                &message,
                severity.as_str(),
                link.as_deref(),
            ) {
                tracing::error!(rule = %rule.id, error = %e, "pushover queue failed");
            }
        }
        Ok(())
    }

    /// evaluate the synthetic backend-health rule from the freshness
    /// probe. The rule advances on wall clock (data_ts = now), not the data
    /// clock: its data source is the backend itself, and the data clock is
    /// frozen by the very condition being watched. Condition is true when
    /// the backend is down or the newest sample is older than
    /// `backend_stale_after`; it resolves when samples are fresh again.
    pub async fn backend_stale_check(&self, age: Option<i64>, now: i64) -> anyhow::Result<()> {
        let threshold = self.cfg.alerts.backend_stale_after.secs();
        let (step_value, display, summary, description) = match age {
            None => (
                Some(threshold as f64),
                None,
                format!("metrics backend unreachable — no samples at {}", self.cfg.backends.metrics),
                "The metrics backend returned no usable samples. Panels and rules cannot update until it answers; alert state is held through the gap.".to_string(),
            ),
            Some(a) if a > threshold => (
                Some((a - threshold) as f64),
                Some(a as f64),
                format!("metrics backend is stale — newest scrape is {a}s old (limit {threshold}s)"),
                format!("The newest sample in the metrics backend is {a}s old. Curlew keeps holding alert state through the gap but cannot evaluate new data."),
            ),
            Some(a) => (
                Some(0.0),
                Some(a as f64),
                "metrics backend healthy".to_string(),
                "Samples are fresh.".to_string(),
            ),
        };
        let rule = self.backend_rule();
        let silences = self.db.active_silences(now)?;
        self.apply_evaluation(
            &rule,
            "backend",
            crate::config::Severity::Page,
            step_value,
            self.cfg.alerts.min_samples, // the guard watches query traffic, not this
            now,                         // wall clock: see doc comment
            now,
            self.cfg.alerts.repeat_interval.secs(),
            &silences,
            &summary,
            &description,
            display,
            None,
        )
        .await
    }

    /// Self-watchdog (ARCH §7): if the last completed pass is older than
    /// three poll cadences, the pass loop itself has stalled (a hung query,
    /// a dead task); raise `curlew_backend_stale` through the same state
    /// machine the in-pass check uses.
    pub async fn run_watchdog(self: Arc<Self>) {
        let cadence = self.cfg.poll.cadence.secs().max(5);
        let mut tick = tokio::time::interval(Duration::from_secs(cadence as u64));
        loop {
            tick.tick().await;
            if let Err(e) = self.watchdog_tick().await {
                tracing::warn!(error = %e, "watchdog tick failed");
            }
        }
    }

    /// One watchdog tick. Returns true when it raised the alert.
    pub async fn watchdog_tick(&self) -> anyhow::Result<bool> {
        let now = chrono::Utc::now().timestamp();
        let last = self.last_pass.load(std::sync::atomic::Ordering::Relaxed);
        let limit = self.cfg.poll.cadence.secs().max(5) * 3;
        if last > 0 && now - last > limit {
            self.backend_stale_check(None, now).await?;
        }
        // the watchdog doubles as the outbox's second delivery path.
        // When the pass loop has stalled — exactly when this tick fires —
        // the backend_stale page it queues must still leave the building.
        self.pushover.process_outbox(20).await;
        Ok(last > 0 && now - last > limit)
    }

    /// Deploy events from the JSONL log (D9) within the last 24 h.
    /// Malformed lines are skipped; a missing file means no events.
    /// one query per declared event source per pass (after rules
    /// in importance, so within what the budget leaves). A value not seen
    /// before is stored once at that value; a run's status is read then.
    async fn read_event_sources(
        &self,
        services: &[String],
        queries: &mut usize,
        budget: usize,
        now: i64,
    ) {
        for svc in &self.cfg.services {
            if !services.contains(&svc.name) {
                continue;
            }
            for src in &svc.events {
                if *queries >= budget {
                    return;
                }
                // once per process, fill the run history a window SLO
                // needs from the series' own past values (distinct `at`
                // values over 35 days), each with its status as read just
                // after the run. Idempotent: events are keyed on their time.
                if src.class == crate::config::EventClass::Run {
                    let key = format!("{}/{}", svc.name, src.at);
                    let first = self
                        .backfilled
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(key);
                    if first {
                        self.backfill_runs(&svc.name, src, queries, now).await;
                    }
                }
                *queries += 1;
                let expr = crate::catalog::render(&src.at, &svc.name);
                let rows = match self.prom.query(&expr, now as f64).await {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::warn!(service = %svc.name, error = %e, "event source query failed");
                        continue;
                    }
                };
                let label_ent = &self.cfg.discovery.service_label;
                let Some(v) = rule_value(&rows, &svc.name, label_ent).0 else {
                    continue;
                };
                // A timestamp from the future or from long ago is not news.
                let at = v as i64;
                if !(v.is_finite() && at > now - 2 * 86_400 && at <= now + 60) {
                    continue;
                }
                let class = src.class.as_str();
                if self
                    .db
                    .service_event_exists(&svc.name, class, at)
                    .unwrap_or(true)
                {
                    continue;
                }
                let (status, note) = match src.class {
                    crate::config::EventClass::Run => match &src.status {
                        Some(sexpr) if *queries < budget => {
                            *queries += 1;
                            let sexpr = crate::catalog::render(sexpr, &svc.name);
                            match self.prom.query(&sexpr, now as f64).await {
                                // per-stage codes (0 ok, 1 skipped,
                                // 2 failed, 3 partial); failed outranks
                                // partial, and the sentence names the stage.
                                Ok(srows) => run_status(&srows),
                                Err(_) => ("unknown", String::new()),
                            }
                        }
                        _ => ("ok", String::new()),
                    },
                    crate::config::EventClass::Crash => ("crashed", String::new()),
                    crate::config::EventClass::Deploy => {
                        let key = src.label.as_deref().unwrap_or("version");
                        let note = rule_row(&rows, &svc.name, label_ent)
                            .and_then(|l| l.get(key).cloned())
                            .unwrap_or_default();
                        ("", note)
                    }
                };
                match self
                    .db
                    .insert_service_event(&svc.name, class, at, status, &note)
                {
                    Ok(true) => {
                        tracing::info!(service = %svc.name, class, at, status, "service event recorded")
                    }
                    Ok(false) => {}
                    Err(e) => tracing::warn!(error = %e, "service event insert failed"),
                }
            }
        }
    }

    /// backfill run events from history (one range query, then one
    /// status query per run found). Counted against the pass's queries.
    async fn backfill_runs(
        &self,
        entity: &str,
        src: &crate::config::EventSource,
        queries: &mut usize,
        now: i64,
    ) {
        let expr = crate::catalog::render(&src.at, entity);
        *queries += 1;
        let series = match self
            .prom
            .query_range(&expr, (now - 35 * 86_400) as f64, now as f64, 3600.0)
            .await
        {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(service = %entity, error = %e, "run history backfill failed");
                return;
            }
        };
        let mut ats: Vec<i64> = series
            .iter()
            .flat_map(|s| s.values.iter())
            .map(|p| p.v)
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as i64)
            .filter(|t| *t > now - 36 * 86_400 && *t <= now)
            .collect();
        ats.sort_unstable();
        ats.dedup();
        let latest = ats.last().copied();
        let mut added = 0;
        for at in ats {
            if self
                .db
                .service_event_exists(entity, "run", at)
                .unwrap_or(true)
            {
                continue;
            }
            let (status, note) = match &src.status {
                Some(sexpr) => {
                    *queries += 1;
                    // 10 min after the run: a textfile relay writes once a
                    // minute and is scraped once a minute, so +2 min can
                    // still read the previous run's stage codes.
                    let q = crate::catalog::render(sexpr, entity);
                    let mut st = match self.prom.query(&q, (at + 600).min(now) as f64).await {
                        Ok(rows) => run_status(&rows),
                        Err(_) => ("unknown", String::new()),
                    };
                    // The newest run's codes are still the current ones.
                    if st.0 == "unknown" && Some(at) == latest {
                        *queries += 1;
                        if let Ok(rows) = self.prom.query(&q, now as f64).await {
                            st = run_status(&rows);
                        }
                    }
                    st
                }
                None => ("ok", String::new()),
            };
            if self
                .db
                .insert_service_event(entity, "run", at, status, &note)
                .unwrap_or(false)
            {
                added += 1;
            }
        }
        if added > 0 {
            tracing::info!(service = %entity, runs = added, "run history backfilled");
        }
    }

    fn read_deploys(&self, now: i64) -> Vec<Deploy> {
        deploys_between(&self.db, &self.cfg.data_dir, now - 86_400, now)
    }

    /// one `query_range` per panel per pass, incremental — the full
    /// 24 h on first contact (or after a stale gap), then only
    /// `[last_ts, now]`. The ring keeps the full-resolution 24 h so the UI
    /// still renders the whole span; only the wire traffic shrinks.
    /// the panel's "which one" answer — run the spec's instant query,
    /// read the label off the single returned row, and name the deciding
    /// series in the title ("disk used (fullest: /var)"). Within the budget
    /// and degrading first, like the other optional queries (warned once when
    /// skipped); a failed query or a missing label keeps the plain title —
    /// never a guess. The title is the "now" answer; scrubbing does not
    /// re-run it.
    async fn which_title(
        &self,
        spec: &PanelSpec,
        entity: &str,
        queries: &mut usize,
        budget: usize,
        rule_reserve: usize,
    ) -> Option<String> {
        let (expr, label, word) = spec.which?;
        if *queries + rule_reserve >= budget {
            self.warn_once(spec.id, "which", || {
                tracing::warn!(
                    panel = spec.id,
                    "which-query skipped: the query budget is spent"
                );
            });
            return None;
        }
        *queries += 1;
        let rows = match self
            .prom
            .query(
                &crate::catalog::render(expr, entity),
                chrono::Utc::now().timestamp() as f64,
            )
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(entity = %entity, panel = spec.id, error = %e, "which-query failed; keeping the plain title");
                return None;
            }
        };
        let value = rows
            .iter()
            .find_map(|(labels, v)| v.is_some().then(|| labels.get(label).cloned()).flatten())?;
        if value.is_empty() {
            return None;
        }
        let base = spec.title.split(" (").next().unwrap_or(spec.title);
        Some(format!("{base} ({word}: {value})"))
    }

    async fn fetch_panel(
        &self,
        spec: &PanelSpec,
        entity: &str,
        ticks: &[(f64, String)],
        degraded: bool,
    ) -> anyhow::Result<Panel> {
        // a panel whose declared metric type does not match the
        // backend's is a plain line — no threshold, no tone.
        let flat = PanelSpec {
            threshold: None,
            threshold_label: None,
            warn_at: None,
            bad_at: None,
            ..spec.clone()
        };
        let spec = if degraded { &flat } else { spec };
        let now = chrono::Utc::now().timestamp() as f64;
        let full_start = now - SERIES_SPAN_SECS;
        let key = (entity.to_string(), spec.id.to_string());

        // Decide the fetch start: extend the ring when it is current,
        // refetch the full span when it is empty or has fallen behind by
        // more than one step (restart, long backend gap).
        // a range query evaluates at start + k·step only, so the
        // start is aligned for the last evaluation to land exactly on `now`
        // — the panel's current value is then "now", not up to a step old.
        let full_n = (SERIES_SPAN_SECS / SERIES_STEP_SECS).floor();
        let aligned_full_start = now - full_n * SERIES_STEP_SECS;
        let start = if spec.top_n_by.is_some() {
            // a label-dimensioned panel refetches the full span each
            // pass so its top-N lines are a pure function of fresh data (the
            // ring merge below is then a full replace, as on any refetch).
            aligned_full_start
        } else {
            let rings = self.rings.lock().unwrap_or_else(|p| p.into_inner());
            match rings.get(&key) {
                Some(ring) => match ring.points.back() {
                    Some(last) if last.ts >= now - 2.0 * SERIES_STEP_SECS => {
                        let n = ((now - last.ts) / SERIES_STEP_SECS).ceil().max(1.0);
                        now - n * SERIES_STEP_SECS
                    }
                    _ => aligned_full_start,
                },
                None => aligned_full_start,
            }
        };
        let series: Vec<Series> = self
            .prom
            .query_range(&spec.render_expr(entity), start, now, SERIES_STEP_SECS)
            .await?;
        let nonempty: Vec<&Series> = series.iter().filter(|s| !s.values.is_empty()).collect();
        let (points, lines) = if let Some(dim) = spec.top_n_by {
            self.topn_series(
                &nonempty,
                dim,
                entity,
                spec.id,
                spec.top_n,
                spec.top_n_max,
                now,
            )
        } else {
            // Flatten to the entity's own series (drop empty).
            let mut points: Vec<Sample> = nonempty
                .iter()
                .flat_map(|s| s.values.iter().copied())
                .collect::<Vec<_>>();
            points.sort_by(|a, b| a.ts.partial_cmp(&b.ts).unwrap_or(std::cmp::Ordering::Equal));
            (points, Vec::new())
        };

        // Merge into the ring: a full-span refetch replaces; an extension
        // appends points at least one step past the ring's newest, so the
        // spacing stays even. The newest point is always the head.
        let mut rings = self.rings.lock().unwrap_or_else(|p| p.into_inner());
        let ring = rings.entry(key).or_default();
        if start <= aligned_full_start + 1e-9 || ring.points.is_empty() {
            ring.points.clear();
            ring.head = None;
        }
        let mut last_ts = ring.points.back().map(|p| p.ts).unwrap_or(f64::MIN);
        for p in &points {
            if p.ts >= last_ts + SERIES_STEP_SECS - 1e-6 {
                ring.points.push_back(*p);
                last_ts = p.ts;
            }
        }
        if let Some(newest) = points.last() {
            if ring.head.is_none_or(|h| newest.ts > h.ts) {
                ring.head = Some(*newest);
            }
        }
        // Trim to the 48 h span.
        while ring.points.front().is_some_and(|p| p.ts < full_start) {
            ring.points.pop_front();
        }
        let head = ring
            .head
            .filter(|h| ring.points.back().is_none_or(|b| h.ts > b.ts));
        let current = head.or(ring.points.back().copied()).map(|p| p.v);
        let mut ring_vec: Vec<Sample> = ring.points.iter().copied().collect();
        ring_vec.extend(head);
        // Live series is the last 24 h; the ghost is the day before it
        //, both downsampled at the same density.
        let live_start = now - DAY_SECS;
        let live: Vec<Sample> = ring_vec
            .iter()
            .filter(|p| p.ts >= live_start)
            .copied()
            .collect();
        let ghost: Vec<Sample> = ring_vec
            .iter()
            .filter(|p| p.ts < live_start)
            .copied()
            .collect();
        let pts = crate::cache::downsample(&live, SPARK_POINTS);
        let ghost_pts = crate::cache::downsample(&ghost, SPARK_POINTS);
        Ok(Panel {
            left_out: false,
            id: spec.id.to_string(),
            title: spec.title.to_string(),
            unit: spec.unit.to_string(),
            current,
            tone: crate::catalog::tone_for(spec, current),
            series: PanelSeries {
                points: pts,
                ghost: ghost_pts,
                threshold: spec.threshold,
                threshold_label: spec.threshold_label.map(|s| s.to_string()),
                deploys: ticks.to_vec(),
                lines,
            },
        })
    }

    /// a label-dimensioned panel (`top_n_by`). Its
    /// `points` are the per-timestamp sum of all series — the card value,
    /// tone, threshold and sparkline stay what a single summed series would
    /// give — and its lines are the top `top_n` label values by latest
    /// finite value (largest first) plus one "other" that sums the rest per
    /// timestamp. A fetch returning more than `PANEL_SERIES_CAP` series is
    /// logged once per (entity, panel); a series missing the label is
    /// grouped under "(none)".
    fn topn_series(
        &self,
        series: &[&Series],
        dim: &str,
        entity: &str,
        panel: &str,
        top_n: usize,
        max: bool,
        now: f64,
    ) -> (Vec<Sample>, Vec<crate::cache::Line>) {
        let labelled: Vec<(String, Vec<Sample>)> = series
            .iter()
            .map(|s| {
                let label = s
                    .labels
                    .get(dim)
                    .cloned()
                    .unwrap_or_else(|| "(none)".into());
                (label, s.values.to_vec())
            })
            .collect();
        if labelled.len() > PANEL_SERIES_CAP {
            let key = format!("series-cap:{entity}:{panel}");
            let mut warned = self.warned.lock().unwrap_or_else(|p| p.into_inner());
            if warned.insert(key) {
                tracing::warn!(
                    entity,
                    panel,
                    series = labelled.len(),
                    cap = PANEL_SERIES_CAP,
                    "panel returned more series than the cap; its lines keep only the largest"
                );
            }
        }
        // Per-timestamp sum (or largest, `top_n_max`) of all series; a non-finite sample is a gap.
        let all: Vec<Vec<Sample>> = labelled.iter().map(|(_, v)| v.clone()).collect();
        let points = if max {
            crate::cache::max_per_ts(&all)
        } else {
            crate::cache::sum_per_ts(&all)
        };
        // Lines cover the live window (the chart's series), ranked and
        // downsampled like the points.
        let live_start = now - DAY_SECS;
        let live: Vec<(String, Vec<Sample>)> = labelled
            .into_iter()
            .map(|(label, vals)| {
                (
                    label,
                    vals.into_iter()
                        .filter(|s| s.ts >= live_start)
                        .collect::<Vec<Sample>>(),
                )
            })
            .filter(|(_, vals)| !vals.is_empty())
            .collect();
        let (mut lines, _capped) = crate::cache::rank_lines(&live, top_n, PANEL_SERIES_CAP);
        for l in &mut lines {
            l.points = crate::cache::downsample(&l.points, SPARK_POINTS);
        }
        (points, lines)
    }

    /// the panel ids whose declared `metric` + `type`
    /// disagree with the backend's /api/v1/metadata. The set is computed
    /// once, on the first pass, and stored; later passes return the stored
    /// set — no re-read, no rescan, no repeated warnings.
    async fn degraded_panels(&self) -> std::collections::HashSet<&'static str> {
        {
            let g = self.meta.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(set) = &*g {
                return set.clone();
            }
        }
        let set = self.read_degraded_panels().await;
        *self.meta.lock().unwrap_or_else(|p| p.into_inner()) = Some(set.clone());
        set
    }

    /// read /api/v1/metadata once and compare each panel's declared
    /// `metric` + `type` against the backend's type for that metric (a
    /// histogram's metadata is keyed by the base name, so the declared
    /// `metric` is compared as written). A mismatch logs one warning here,
    /// on the pass that computes the set — not on every pass. A metric
    /// absent from the metadata, or a metadata error, degrades nothing:
    /// metadata is optional in Prometheus-compatible backends.
    async fn read_degraded_panels(&self) -> std::collections::HashSet<&'static str> {
        let meta = match self.prom.metadata_all().await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(error = %e, "metadata read failed; the catalog type cross-check is skipped");
                return Default::default();
            }
        };
        let mut out = std::collections::HashSet::new();
        for p in &self.catalog.panels {
            if let (Some(metric), Some(declared)) = (p.metric, p.metric_type) {
                if let Some(m) = meta.get(metric) {
                    if m.r#type != declared.as_str() {
                        tracing::warn!(
                            panel = p.id, metric = metric,
                            declared = declared.as_str(), backend = %m.r#type,
                            "catalog type mismatch; the panel is a plain line (no threshold, no tone)"
                        );
                        out.insert(p.id);
                    }
                }
            }
        }
        out
    }

    /// evaluate each declared produced-at expression once (max over
    /// its rows; a unix time in seconds). A failed, empty or non-finite
    /// answer keeps the last known value — never `now`. Returns the clocks
    /// for this pass.
    async fn produced_at_clocks(
        &self,
        services: &[String],
        queries: &mut usize,
        budget: usize,
        now: i64,
    ) -> std::collections::HashMap<String, i64> {
        for svc in services {
            let Some(expr) = self.cfg.produced_at(svc) else {
                continue;
            };
            if *queries >= budget {
                break;
            }
            *queries += 1;
            let expr = crate::catalog::render(expr, svc);
            match self.prom.query(&expr, now as f64).await {
                Ok(rows) => {
                    let v = rows
                        .iter()
                        .filter_map(|(_, v)| *v)
                        .filter(|v| v.is_finite() && *v > 0.0)
                        .fold(None, |acc: Option<f64>, v| {
                            Some(acc.map_or(v, |a| a.max(v)))
                        });
                    match v {
                        // Never in the future: a skewed writer cannot make
                        // stale data look fresher than now.
                        Some(ts) => {
                            let mut map = self.produced.lock().unwrap_or_else(|p| p.into_inner());
                            map.insert(svc.clone(), (ts as i64).min(now));
                        }
                        None => self.warn_once(svc, "produced-empty", || {
                            tracing::warn!(service = %svc, "produced_at returned no sample; holding the last known value")
                        }),
                    }
                }
                Err(e) => {
                    tracing::warn!(service = %svc, error = %e, "produced_at query failed; holding the last known value")
                }
            }
        }
        self.produced
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// the pins that apply to one entity, as panel specs, in order.
    fn pinned_specs(
        &self,
        pins: &[crate::db::Pin],
        kind: EntityKind,
        entity: &str,
    ) -> Vec<PanelSpec> {
        let kind_s = match kind {
            EntityKind::Host => "host",
            EntityKind::Service => "service",
        };
        let mut cache = self.pin_specs.lock().unwrap_or_else(|p| p.into_inner());
        pins.iter()
            .filter(|p| p.kind == kind_s && (p.entity.is_empty() || p.entity == entity))
            .map(|p| {
                cache
                    .entry(p.id)
                    .or_insert_with(|| {
                        let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
                        PanelSpec {
                            id: leak(format!("pin.{}", p.id)),
                            title: leak(p.title.clone()),
                            unit: leak(p.unit.clone()),
                            kind,
                            expr: leak(p.expr.clone()),
                            threshold: None,
                            threshold_label: None,
                            warn_at: None,
                            bad_at: None,
                            lower_is_better: true,
                            metric: None,
                            metric_type: None,
                            top_n_by: crate::pins::per_for(&p.source, &p.expr),
                            top_n: 8,
                            top_n_max: true,
                            split: false,
                            which: crate::pins::which_for(&p.source, &p.expr),
                        }
                    })
                    .clone()
            })
            .collect()
    }

    /// read a scheduled service's run view — a handful of instant
    /// queries within the budget. A missing series leaves its field empty.
    async fn read_schedule(
        &self,
        entity: &str,
        sc: &crate::config::ScheduleConfig,
        queries: &mut usize,
        budget: usize,
        now: i64,
    ) -> crate::cache::ScheduleView {
        let mut v = crate::cache::ScheduleView {
            budget_s: sc.budget.map(|d| d.secs() as f64),
            fresh_within_s: sc.fresh_within.secs(),
            ..Default::default()
        };
        let label = &self.cfg.discovery.service_label;
        let mut q = |expr: Option<&String>| {
            let go = expr.is_some() && *queries < budget;
            if go {
                *queries += 1;
            }
            expr.filter(|_| go)
                .map(|e| crate::catalog::render(e, entity))
        };
        let (e_last, e_dur, e_next, e_armed, e_stages, e_sources) = (
            q(Some(&sc.last_run)),
            q(sc.duration.as_ref()),
            q(sc.next_run.as_ref()),
            q(sc.armed.as_ref()),
            q(sc.stages.as_ref()),
            q(sc.sources.as_ref()),
        );
        let t = now as f64;
        let scalar = |rows: Vec<(std::collections::BTreeMap<String, String>, Option<f64>)>| {
            rule_value(&rows, entity, label).0
        };
        if let Some(e) = e_last {
            v.last_run_at = self
                .prom
                .query(&e, t)
                .await
                .ok()
                .and_then(scalar)
                .map(|x| x as i64);
        }
        if let Some(e) = e_dur {
            v.duration_s = self.prom.query(&e, t).await.ok().and_then(scalar);
        }
        if let Some(e) = e_next {
            v.next_run_at = self
                .prom
                .query(&e, t)
                .await
                .ok()
                .and_then(scalar)
                .map(|x| x as i64);
        }
        if let Some(e) = e_armed {
            v.armed = self
                .prom
                .query(&e, t)
                .await
                .ok()
                .and_then(scalar)
                .map(|x| x > 0.0);
        }
        if let Some(e) = e_stages {
            if let Ok(rows) = self.prom.query(&e, t).await {
                v.stages = rows
                    .iter()
                    .filter_map(|(m, val)| {
                        let name = m.get(&sc.stage_label)?.clone();
                        let st = match val.map(|x| x.round() as i64) {
                            Some(0) => "ok",
                            Some(1) => "skipped",
                            Some(2) => "failed",
                            Some(3) => "partial",
                            _ => "unknown",
                        };
                        Some((name, st.to_string()))
                    })
                    .collect();
            }
        }
        if let Some(e) = e_sources {
            if let Ok(rows) = self.prom.query(&e, t).await {
                let mut s: Vec<(String, i64)> = rows
                    .iter()
                    .filter_map(|(m, val)| {
                        Some((
                            m.get(&sc.source_label)?.clone(),
                            (now - (*val)? as i64).max(0),
                        ))
                    })
                    .collect();
                s.sort_by_key(|a| std::cmp::Reverse(a.1)); // stalest first
                v.sources = s;
            }
        }
        v
    }

    /// Age, in seconds, of the newest scrape in the backend. The probe
    /// query evaluates to a small positive number of seconds (not a unix
    /// timestamp): `time() - max(timestamp(up))` over all targets.
    /// always runs and is counted first — a budget
    /// spent elsewhere must never read as "backend down" and page.
    async fn backend_sample_age(&self, queries: &mut usize) -> Option<i64> {
        *queries += 1;
        let now = chrono::Utc::now().timestamp() as f64;
        match self.prom.query(FRESHNESS_PROBE, now).await {
            Ok(rows) => rows
                .first()
                .and_then(|(_, v)| *v)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| v as i64),
            Err(_) => None,
        }
    }

    /// built-in host change events. Three
    /// fleet-wide instant queries — `node_boot_time_seconds`,
    /// `node_uname_info` (its `release` label) and `node_reboot_required`
    /// — keyed by the configured host label (or the instance head when
    /// hosts are named by their instance), compared per host against the
    /// last recorded state in `host_state`:
    /// boot time moved more than 60 s → a "reboot" event at the new boot
    /// time; the release changed → a "kernel" event with "<new> (was
    /// <old>)"; `node_reboot_required` went 0 → 1 → a "reboot_required"
    /// event, and back to 0 while that event is open → one with status
    /// "cleared". A host missing from the answer (rebooting, a
    /// failed scrape) keeps its last value. A first sighting only records state (no
    /// event storm on first start or after a db reset). A failed query
    /// logs one warn and changes nothing — it never clears state. No
    /// unwrap: every failure is a warn and a skipped host.
    async fn host_change_events(
        &self,
        hosts: &[String],
        queries: &mut usize,
        budget: usize,
        now: i64,
    ) {
        if hosts.is_empty() {
            return;
        }
        // Order is law: rules outrank panels, and this check
        // outranks neither — it draws three queries and degrades first
        // when the budget cannot afford them (a warn, logged once).
        if queries.saturating_add(3) > budget {
            self.warn_once("host_changes", "budget", || {
                tracing::warn!(
                    budget,
                    "host change check skipped: the query budget ({budget} per pass) is spent"
                )
            });
            return;
        }
        let hl = self.cfg.discovery.host_label.clone();
        let il = self.cfg.discovery.instance_label.clone();
        // Instance → nodename, from the uname rows: rows whose instance
        // head is an IP are named by discovery through this,
        // so the other two metrics find the same host.
        let mut nodename: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let mut kernel: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let mut kernel_ok = false;
        *queries += 1;
        match self.prom.query("node_uname_info", now as f64).await {
            Ok(rows) => {
                for (labels, _v) in &rows {
                    if let (Some(i), Some(n)) = (
                        labels.get(&il),
                        labels.get("nodename").filter(|n| !n.is_empty()),
                    ) {
                        nodename.insert(i.clone(), n.clone());
                    }
                }
                for (labels, _v) in rows {
                    if let (Some(host), Some(rel)) = (
                        host_row_name(&labels, &hl, &il, hosts, &nodename),
                        labels.get("release").filter(|r| !r.is_empty()),
                    ) {
                        kernel.insert(host, rel.clone());
                    }
                }
                kernel_ok = true;
            }
            Err(e) => {
                tracing::warn!(metric = "node_uname_info", error = %e, "host change check: kernel query failed")
            }
        }
        let mut boot: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
        let mut boot_ok = false;
        *queries += 1;
        match self.prom.query("node_boot_time_seconds", now as f64).await {
            Ok(rows) => {
                for (labels, v) in rows {
                    if let (Some(host), Some(v)) = (
                        host_row_name(&labels, &hl, &il, hosts, &nodename),
                        v.filter(|x| x.is_finite()),
                    ) {
                        boot.insert(host, v as i64);
                    }
                }
                boot_ok = true;
            }
            Err(e) => {
                tracing::warn!(metric = "node_boot_time_seconds", error = %e, "host change check: boot time query failed")
            }
        }
        let mut rr: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
        let mut rr_ok = false;
        *queries += 1;
        match self.prom.query("node_reboot_required", now as f64).await {
            Ok(rows) => {
                for (labels, v) in rows {
                    if let Some(host) = host_row_name(&labels, &hl, &il, hosts, &nodename) {
                        rr.insert(host, v.filter(|x| x.is_finite()).unwrap_or(0.0) >= 1.0);
                    }
                }
                rr_ok = true;
            }
            Err(e) => {
                tracing::warn!(metric = "node_reboot_required", error = %e, "host change check: reboot-required query failed")
            }
        }

        for h in hosts {
            let prev = match self.db.get_host_state(h) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(host = %h, error = %e, "host state read failed; change check skipped for this host");
                    continue;
                }
            };
            let new_boot = if boot_ok { boot.get(h).copied() } else { None };
            let new_kernel = if kernel_ok {
                kernel.get(h).cloned()
            } else {
                None
            };
            let new_rr = if rr_ok { rr.get(h).copied() } else { None };

            if let Some((p_boot, p_kernel, p_rr, _)) = prev.as_ref() {
                if let (Some(nb), Some(pb)) = (new_boot, *p_boot) {
                    if (nb - pb).abs() > 60 {
                        let _ = self.db.insert_service_event(h, "reboot", nb, "ok", "");
                    }
                }
                if let (Some(nk), Some(pk)) = (new_kernel.as_deref(), p_kernel.as_deref()) {
                    if nk != pk {
                        let _ = self.db.insert_service_event(
                            h,
                            "kernel",
                            now,
                            "ok",
                            &format!("{nk} (was {pk})"),
                        );
                    }
                }
                if new_rr == Some(true) && !p_rr {
                    let _ = self
                        .db
                        .insert_service_event(h, "reboot_required", now, "ok", "");
                }
            }
            if new_rr == Some(false) && self.db.reboot_required_open(h).unwrap_or(false) {
                let _ = self
                    .db
                    .insert_service_event(h, "reboot_required", now, "cleared", "");
            }
            // Record the observed state; a metric whose query failed keeps
            // its last value (a failure never clears state).
            let next_boot = new_boot.or_else(|| prev.as_ref().and_then(|p| p.0));
            let next_kernel = new_kernel.or_else(|| prev.as_ref().and_then(|p| p.1.clone()));
            let next_rr = new_rr.unwrap_or_else(|| prev.map(|p| p.2).unwrap_or(false));
            if let Err(e) =
                self.db
                    .set_host_state(h, next_boot, next_kernel.as_deref(), next_rr, now)
            {
                tracing::warn!(host = %h, error = %e, "host state write failed");
            }
        }
    }

    /// every host's failed units from one fleet-wide
    /// instant query on `node_systemd_unit_state{state="failed"}` — the
    /// opt-in rule's data, keyed by the same host labels the host change
    /// check uses. Skipped (with a once-per-key warn) when the rule is off,
    /// there are no hosts, or the budget is spent; a failed query warns.
    /// Both give `None`, a data gap: the rule holds, nothing is cleared.
    /// node_exporter exports every state of every unit (0 or 1), so the
    /// read each report-declaring
    /// service's newest status report over the last 24 h. Per service:
    /// `Some((problems, sentence))`, or `None` when the logs backend did not
    /// answer (a gap). A report naming another service is ignored.
    async fn log_beats(
        &self,
        now: i64,
    ) -> std::collections::HashMap<String, Option<(i64, String)>> {
        let mut out = std::collections::HashMap::new();
        for h in self.cfg.backends.logs_store.iter().flat_map(|s| &s.hosts) {
            let Some(store) = self.logs.for_host(Some(h)) else {
                continue;
            };
            let pred = format!(
                "{} {}",
                crate::logs::predicate("host.name", h),
                crate::logs::predicate("systemd.unit", crate::config::LOGS_BEAT_UNIT)
            );
            let day = 86_400;
            let got = crate::logs::query(
                &store.http,
                &store.base,
                &pred,
                (now - day) * 1000,
                (now + 60) * 1000,
                1,
            )
            .await;
            let eval = match got {
                Err(e) => {
                    tracing::warn!(host = %h, error = %e, "logs beat read failed");
                    None
                }
                Ok(recs) => Some(
                    match recs
                        .first()
                        .and_then(crate::logs::line_of)
                        .filter(|l| l.t > 0)
                    {
                        Some(l) => {
                            let age = (now - l.t / 1000).max(0);
                            let sentence = if age > 3600 {
                                format!("no log lines from {h} for {} minutes", age / 60)
                            } else {
                                format!("log lines from {h} are arriving: the newest beat is {} minutes old", age / 60)
                            };
                            (age, sentence)
                        }
                        None => (day + 1, format!("no log lines from {h} for over 24 hours")),
                    },
                ),
            };
            out.insert(h.clone(), eval);
        }
        out
    }

    async fn status_reports(
        &self,
        now: i64,
    ) -> (
        std::collections::HashMap<String, Option<(usize, String)>>,
        std::collections::HashMap<String, serde_json::Value>,
    ) {
        let mut out = std::collections::HashMap::new();
        // the facts of each service's report when it is current
        // and accepted — the fact rules read only these.
        let mut facts = std::collections::HashMap::new();
        for s in &self.cfg.services {
            let Some(rc) = &s.report else { continue };
            let host = self
                .db
                .get_entity(&s.name)
                .ok()
                .flatten()
                .and_then(|e| e.host);
            let Some(store) = self.logs.for_host(host.as_deref()) else {
                continue;
            };
            let got = crate::report::fetch_newest(
                &store.http,
                &store.base,
                &rc.r#match,
                (now - 86_400) * 1000,
                (now + 60) * 1000,
            )
            .await;
            let eval = match got {
                Err(e) => {
                    tracing::warn!(service = %s.name, error = %e, "status report read failed");
                    // unreadable for longer than max_age is
                    // an alert, not a silent gap.
                    let since = *self
                        .report_read_ok
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .entry(s.name.clone())
                        .or_insert(now);
                    (now - since > rc.max_age.secs()).then(|| {
                        (
                            1,
                            format!(
                                "Curlew cannot read {}'s status reports (for {})",
                                s.name,
                                fmt_duration(now - since)
                            ),
                        )
                    })
                }
                Ok(got) => {
                    self.report_read_ok
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(s.name.clone(), now);
                    match got {
                        None => Some((1, format!("{} has sent no status report in 24 h", s.name))),
                        Some((rep, t)) => {
                            let (n, sentence, fresh) = self.take_report(&s.name, rc, &rep, t, now);
                            if let Some(f) = fresh {
                                facts.insert(s.name.clone(), f);
                            }
                            Some((n, sentence))
                        }
                    }
                }
            };
            out.insert(s.name.clone(), eval);
        }
        (out, facts)
    }

    /// act on one service's newest report — record its run when the
    /// id is new, turn a build change into a deploy, keep its facts — and
    /// say what is wrong with it, as (count, sentence).
    fn take_report(
        &self,
        service: &str,
        rc: &crate::config::ReportConfig,
        rep: &crate::report::Report,
        line_ts: i64,
        now: i64,
    ) -> (usize, String, Option<serde_json::Value>) {
        // The report is data, never authority: a line naming another
        // service is not this service's report (contract §1).
        if !rep.service.is_empty() && rep.service != service {
            return (
                1,
                format!(
                    "{service}'s status report names another service ({})",
                    rep.service
                ),
                None,
            );
        }
        let mut problems: Vec<String> = Vec::new();
        let generated = if rep.generated_at > 0 {
            rep.generated_at
        } else {
            line_ts
        };
        let age = now - generated;
        // review: a report dated ahead of Curlew's clock (beyond 5 min
        // of skew) is not current — a fast reporter clock must not keep a
        // dead report's facts fresh.
        if age < -300 {
            problems.push(format!(
                "status report is dated {} in the future",
                fmt_duration(-age)
            ));
        }
        if age > rc.max_age.secs() {
            problems.push(format!(
                "status report is {} old (expected within {})",
                fmt_duration(age),
                fmt_duration(rc.max_age.secs())
            ));
        }
        if !rc.contract.contains(&rep.curlew) {
            problems.push(format!(
                "reports {}, which its module does not accept ({})",
                rep.curlew,
                rc.contract.join(", ")
            ));
        }
        let reachable = rep.reporter.as_ref().is_none_or(|r| r.reachable);
        if !reachable {
            problems.push("reporter cannot reach the service".into());
        }
        if let (Some(f), false) = (&rep.facts, rc.facts.is_empty()) {
            let v = f.get("v").and_then(|v| v.as_str()).unwrap_or("");
            if !rc.facts.iter().any(|a| a == v) {
                problems.push(format!(
                    "facts are version {v:?}, which its module does not accept ({})",
                    rc.facts.join(", ")
                ));
            }
        }
        // Record the run once, on id change (contract §4).
        if let Some(run) = rep.run.as_ref().filter(|r| !r.id.is_empty()) {
            let json = serde_json::to_string(run).unwrap_or_default();
            let verdict = run
                .verdict
                .as_ref()
                .map(|v| v.status.as_str())
                .filter(|v| !v.is_empty());
            match self.db.insert_report_run(
                service,
                &run.id,
                &run.label,
                run.scheduled,
                now,
                rep.snapshot_at,
                verdict,
                &json,
            ) {
                Ok(true) => {
                    tracing::info!(service, run = %run.id, label = %run.label, "run recorded from status report")
                }
                Ok(false) => {}
                Err(e) => tracing::warn!(service, error = %e, "run record failed"),
            }
        }
        // A build change is a deploy; the first report only remembers it.
        // `build` (the change-detection key) never includes `release`:
        // adding the display field later must not fire a spurious deploy.
        let build = rep.build.as_ref().map(|b| {
            if b.sha.is_empty() {
                b.version.clone()
            } else {
                format!("{} {}", b.version, b.sha)
            }
        });
        let prev = self.db.get_report_state(service).ok().flatten();
        if let (Some(prev_build), Some(b)) =
            (prev.as_ref().and_then(|p| p.2.clone()), build.as_ref())
        {
            if &prev_build != b {
                let b = rep.build.as_ref();
                let version = b
                    .map(|b| {
                        if b.version.is_empty() {
                            b.sha.clone()
                        } else {
                            b.version.clone()
                        }
                    })
                    .unwrap_or_default();
                // The note is the version, or "<release> (<version>)" when the
                // report carries a human release name (D16).
                let release = b.map(|b| b.release.clone()).unwrap_or_default();
                let note = if release.is_empty() {
                    version
                } else {
                    format!("{release} ({version})")
                };
                if let Err(e) = self
                    .db
                    .insert_service_event(service, "deploy", now, "", &note)
                {
                    tracing::warn!(service, error = %e, "deploy event from status report failed");
                }
            }
        }
        let facts = rep.facts.as_ref().map(|f| f.to_string());
        if let Err(e) = self.db.set_report_state(
            service,
            generated,
            &rep.curlew,
            build.as_deref(),
            reachable,
            facts.as_deref(),
            now,
        ) {
            tracing::warn!(service, error = %e, "report state write failed");
        }
        // the facts are usable only from a current, accepted report
        // from a reporter that reaches the service; then each declared fact
        // must be present with the type its condition reads.
        let fresh = if problems.is_empty() {
            rep.facts.clone()
        } else {
            None
        };
        for a in &rc.alerts {
            let Some(when) = crate::config::FactWhen::parse(&a.when) else {
                continue;
            };
            match rep.facts.as_ref().and_then(|f| f.get(&a.fact)) {
                None => problems.push(format!("fact {} is missing from the report", a.fact)),
                Some(v) if when.test(v).is_none() => {
                    problems.push(format!("fact {} is {v}, not {}", a.fact, when.kind()))
                }
                Some(_) => {}
            }
        }
        let n = problems.len();
        if n == 0 {
            (0, format!("{service}'s status report is current"), fresh)
        } else {
            (n, format!("{service}: {}", problems.join("; ")), fresh)
        }
    }

    /// query keeps only the rows that are 1.
    async fn failed_units(
        &self,
        hosts: &[String],
        queries: &mut usize,
        budget: usize,
        now: i64,
    ) -> Option<std::collections::HashMap<String, Vec<String>>> {
        let mut out: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        if !self.cfg.needs_failed_units() || hosts.is_empty() {
            return None;
        }
        if queries.saturating_add(1) > budget {
            self.warn_once("unit_failed", "budget", || {
                tracing::warn!(
                    budget,
                    "unit-failed check skipped: the query budget ({budget} per pass) is spent"
                )
            });
            return None;
        }
        let hl = self.cfg.discovery.host_label.clone();
        let il = self.cfg.discovery.instance_label.clone();
        let nodename = std::collections::HashMap::new();
        *queries += 1;
        match self.prom.query(FAILED_UNITS_QUERY, now as f64).await {
            Ok(rows) => {
                for (labels, _v) in rows {
                    let Some(host) = host_row_name(&labels, &hl, &il, hosts, &nodename) else {
                        continue;
                    };
                    if let Some(name) = labels.get("name").filter(|n| !n.is_empty()) {
                        out.entry(host).or_default().push(name.clone());
                    }
                }
                for names in out.values_mut() {
                    names.sort();
                    names.dedup();
                }
            }
            Err(e) => {
                tracing::warn!(metric = "node_systemd_unit_state", error = %e, "unit-failed check: query failed");
                return None;
            }
        }
        Some(out)
    }

    /// part 2 (SLO_RATIO §3): one ratio SLO's nine instant queries —
    /// the seven burn windows (errors over total), the 1 h total and the
    /// budget window. A failed or sampleless window is unreadable: it can
    /// only hold the rule, never clear it. Returns (value, samples,
    /// summary, description, the card view); value None is the hold.
    async fn ratio_slo_eval(
        &self,
        slo: &crate::config::RatioSloConfig,
        queries: &mut usize,
        budget: usize,
        now: i64,
    ) -> (Option<f64>, f64, String, String, crate::cache::RatioSloView) {
        if budget.saturating_sub(*queries) < 9 {
            self.warn_once(&slo.id, "ratio_slo", || {
                tracing::warn!(
                    slo = %slo.id,
                    budget,
                    "ratio SLO check skipped: the query budget ({budget} per pass) is spent"
                )
            });
            return (
                None,
                0.0,
                String::new(),
                String::new(),
                crate::cache::RatioSloView {
                    id: slo.id.clone(),
                    objective: slo.objective.clone(),
                    ..Default::default()
                },
            );
        }
        let q = |w: &str| {
            let e = crate::catalog::render(&slo.errors, &slo.entity).replace("{window}", w);
            let t = crate::catalog::render(&slo.total, &slo.entity).replace("{window}", w);
            format!("({e}) / ({t})")
        };
        let mut windows = [None; 7];
        for (i, w) in RATIO_WINDOW_STRINGS.iter().enumerate() {
            *queries += 1;
            windows[i] = self
                .prom
                .query(&q(w), now as f64)
                .await
                .ok()
                .and_then(|rows| rows.iter().filter_map(|(_, v)| *v).find(|v| v.is_finite()));
        }
        *queries += 1;
        let total_1h = self
            .prom
            .query(
                &crate::catalog::render(&slo.total, &slo.entity).replace("{window}", "1h"),
                now as f64,
            )
            .await
            .ok()
            .and_then(|rows| rows.iter().filter_map(|(_, v)| *v).find(|v| v.is_finite()));
        *queries += 1;
        let ratio_budget = self
            .prom
            .query(&q(&format!("{}d", slo.window_days)), now as f64)
            .await
            .ok()
            .and_then(|rows| rows.iter().filter_map(|(_, v)| *v).find(|v| v.is_finite()));
        let ratio = |secs: u32| {
            crate::burn::WINDOWS
                .iter()
                .position(|w| *w == secs)
                .and_then(|i| windows[i])
        };
        let eval = crate::burn::eval(slo.target, ratio);
        // The 1 h total's rate × 3600 is the request count the low-traffic
        // guard checks; a failed 1 h total is a gap like any unreadable
        // window: hold.
        let value = match eval {
            crate::burn::Eval::Breach { burn, .. } if total_1h.is_some() => Some(burn),
            crate::burn::Eval::Clear if total_1h.is_some() => Some(-1.0),
            _ => None,
        };
        let samples = total_1h.map(|r| r * 3600.0).unwrap_or(0.0);
        // SLO_RATIO §4: the card's three stats from the same readings. A
        // gap leaves them None; the tone is neutral, never "good".
        let ratio_1h = ratio(3600);
        let budget_left = ratio_budget.map(|b| crate::burn::budget_left(b, slo.target));
        let burn_1h = ratio_1h.map(|r| crate::burn::burn(r, slo.target));
        let exhausted_in = match (budget_left, burn_1h) {
            (Some(left), Some(b)) if b > 1.0 => {
                crate::burn::exhausted_in(left, b, (slo.window_days as f64) * 86_400.0)
            }
            _ => None,
        };
        let bad_1h = match (ratio_1h, total_1h) {
            (Some(r), Some(t)) => Some(r * t * 3600.0),
            _ => None,
        };
        let view = crate::cache::RatioSloView {
            id: slo.id.clone(),
            objective: slo.objective.clone(),
            tone: match eval {
                crate::burn::Eval::Breach { .. } => "bad".into(),
                crate::burn::Eval::Clear if total_1h.is_some() => "good".into(),
                _ => String::new(),
            },
            budget_left,
            exhausted_in,
            bad_1h,
        };
        let summary = match eval {
            crate::burn::Eval::Breach { pair, burn } if total_1h.is_some() => {
                let p = crate::burn::PAIRS[pair];
                let mut s = format!(
                    "{} is burning its error budget {}× too fast ({} and {})",
                    slo.entity,
                    if burn >= 10.0 {
                        format!("{:.0}", burn)
                    } else {
                        format!("{:.1}", burn)
                    },
                    ratio_window_label(p.long_secs),
                    ratio_window_label(p.short_secs),
                );
                if let Some(secs) = ratio_budget.and_then(|b| {
                    crate::burn::exhausted_in(
                        crate::burn::budget_left(b, slo.target),
                        burn,
                        (slo.window_days as f64) * 86_400.0,
                    )
                }) {
                    s.push_str(&format!(
                        "; at this rate it runs out in {}",
                        fmt_duration(secs as i64)
                    ));
                }
                s
            }
            _ => String::new(),
        };
        (value, samples, summary, slo.objective.clone(), view)
    }

    /// which hosts are being scraped this pass — one instant
    /// query `up{job=~`<host jobs>`}`, issued only when a units rule or a
    /// job rule exists. `None` when not issued, the budget is spent or
    /// the query fails: the units and job rules then hold (a gap, AGENTS
    /// §3), never read a missing row as "has not fired" or "never
    /// succeeded". A host with several `up` rows (two jobs or two
    /// instances) is up only when every row is 1: the minimum wins.
    async fn host_up(
        &self,
        hosts: &[String],
        queries: &mut usize,
        budget: usize,
        now: i64,
    ) -> Option<std::collections::HashMap<String, f64>> {
        let need = self.cfg.units_alerting().next().is_some()
            || self
                .cfg
                .services
                .iter()
                .any(|s| s.jobs.iter().any(|j| j.alert));
        if !need || hosts.is_empty() {
            return None;
        }
        if queries.saturating_add(1) > budget {
            self.warn_once("host_up", "budget", || {
                tracing::warn!(
                    budget,
                    "host up check skipped: the query budget ({budget} per pass) is spent"
                )
            });
            return None;
        }
        let re = self
            .cfg
            .discovery
            .host_jobs
            .iter()
            .map(|j| regex::escape(j))
            .collect::<Vec<_>>()
            .join("|");
        let q = format!("up{{job=~`{re}`}}");
        let hl = self.cfg.discovery.host_label.clone();
        let il = self.cfg.discovery.instance_label.clone();
        let nodename = std::collections::HashMap::new();
        *queries += 1;
        match self.prom.query(&q, now as f64).await {
            Ok(rows) => {
                let mut out: std::collections::HashMap<String, f64> =
                    std::collections::HashMap::new();
                for (labels, v) in rows {
                    let (Some(host), Some(v)) = (
                        host_row_name(&labels, &hl, &il, hosts, &nodename),
                        v.filter(|x| x.is_finite()),
                    ) else {
                        continue;
                    };
                    let kept = out.get(&host).copied().map(|c| c.min(v)).unwrap_or(v);
                    out.insert(host, kept);
                }
                Some(out)
            }
            Err(e) => {
                tracing::warn!(metric = "up", error = %e, "host up check: query failed");
                None
            }
        }
    }

    /// one job's instant queries — last_success plus the
    /// optional bytes / items / verified expressions — one query each,
    /// counted in the budget like the units queries. The service's whole
    /// set is skipped (with a once-per-service warn) when the budget is
    /// already spent; a failed last_success query leaves that job `None`
    /// (a gap: the rule holds, the row is omitted). A failed optional
    /// query only drops its part of the sentence.
    async fn job_samples(
        &self,
        svc: &crate::config::ServiceConfig,
        entity: &str,
        host: Option<&str>,
        host_up: Option<&std::collections::HashMap<String, f64>>,
        queries: &mut usize,
        budget: usize,
        now: i64,
    ) -> Vec<Option<JobSample>> {
        if *queries >= budget {
            self.warn_once(&svc.name, "jobs", || {
                tracing::warn!(service = %svc.name, budget,
                    "job checks skipped: the query budget ({budget} per pass) is spent")
            });
            return (0..svc.jobs.len()).map(|_| None).collect();
        }
        let mut out: Vec<Option<JobSample>> = Vec::new();
        for j in &svc.jobs {
            let last_success = crate::catalog::render(&j.last_success, entity);
            let rows = match self.prom.query(&last_success, now as f64).await {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::warn!(service = %svc.name, job = %j.name, error = %e,
                        "job last_success query failed; the rule holds");
                    out.push(None);
                    continue;
                }
            };
            let mut last = 0.0f64;
            let mut has = false;
            for (_, v) in &rows {
                if let Some(v) = v.filter(|x| x.is_finite()) {
                    last = last.max(v);
                    has = true;
                }
            }
            // no samples: the host stopped scraping, or the metric
            // never existed. A gap unless the service's host is being
            // scraped — then last success 0 ("never") and the job reads
            // overdue, not on time.
            if !has && host.and_then(|h| host_up.and_then(|m| m.get(h)).copied()) != Some(1.0) {
                out.push(None);
                continue;
            }
            out.push(Some(JobSample {
                last: last as i64,
                bytes: self
                    .job_scalar(&j.bytes, entity, queries, budget, now)
                    .await,
                items: self
                    .job_scalar(&j.items, entity, queries, budget, now)
                    .await,
                verified: self
                    .job_scalar(&j.verified, entity, queries, budget, now)
                    .await,
            }));
        }
        out
    }

    /// one optional job expression — `None` when undeclared, the
    /// budget is spent or the query fails.
    async fn job_scalar(
        &self,
        expr: &Option<String>,
        entity: &str,
        queries: &mut usize,
        budget: usize,
        now: i64,
    ) -> Option<f64> {
        let Some(e) = expr else { return None };
        if *queries >= budget {
            return None;
        }
        *queries += 1;
        let rendered = crate::catalog::render(e, entity);
        match self.prom.query(&rendered, now as f64).await {
            Ok(rows) => rows
                .iter()
                .filter_map(|(_, v)| *v)
                .filter(|v| v.is_finite())
                .max_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)),
            Err(err) => {
                tracing::warn!(entity, query = %rendered, error = %err, "job query failed");
                None
            }
        }
    }

    /// the last trigger of every expected timer (any host), keyed
    /// by (host, unit), from one instant query on
    /// `node_systemd_timer_last_trigger_seconds`, with each host's
    /// `node_boot_time_seconds` under (host, [`BOOT`]) from the same query.
    /// `None` (a gap) when no service expects a timer, the budget
    /// is spent or the query fails.
    async fn timer_triggers(
        &self,
        hosts: &[String],
        queries: &mut usize,
        budget: usize,
        now: i64,
    ) -> Option<std::collections::HashMap<(String, String), f64>> {
        let re = self.cfg.expected_timers_regex()?;
        if hosts.is_empty() {
            return None;
        }
        if queries.saturating_add(1) > budget {
            self.warn_once("timer_triggers", "budget", || {
                tracing::warn!(
                    budget,
                    "timer check skipped: the query budget ({budget} per pass) is spent"
                )
            });
            return None;
        }
        let hl = self.cfg.discovery.host_label.clone();
        let il = self.cfg.discovery.instance_label.clone();
        let nodename = std::collections::HashMap::new();
        *queries += 1;
        let q = format!(
            "node_systemd_timer_last_trigger_seconds{{name=~`{re}`}} or node_boot_time_seconds"
        );
        match self.prom.query(&q, now as f64).await {
            Ok(rows) => {
                let mut out = std::collections::HashMap::new();
                for (labels, v) in rows {
                    let boot = labels.get("__name__").map(String::as_str)
                        == Some("node_boot_time_seconds");
                    let (Some(host), Some(name), Some(v)) = (
                        host_row_name(&labels, &hl, &il, hosts, &nodename),
                        if boot {
                            Some(BOOT)
                        } else {
                            labels.get("name").map(String::as_str)
                        },
                        v.filter(|x| x.is_finite()),
                    ) else {
                        continue;
                    };
                    out.insert((host, name.to_string()), v);
                }
                Some(out)
            }
            Err(e) => {
                tracing::warn!(metric = "node_systemd_timer_last_trigger_seconds", error = %e, "timer check: query failed");
                None
            }
        }
    }

    /// the feed is a triage list composed from
    /// structured events — active alerts (threshold/backend classes) from
    /// the current state, resolved events of the last 24 h (collapsed to a
    /// count), deploy events (the same JSONL as the chart ticks) and
    /// entities that went quiet. Grouping, the resolved collapse, the ack
    /// strikethrough (only when actually acked) and the cap 20 are applied
    /// by `narrate::compose_feed`.
    fn build_feed(
        &self,
        entities: &[crate::db::Entity],
        deploys: &[Deploy],
        now: i64,
    ) -> anyhow::Result<Vec<crate::cache::FeedItem>> {
        let mut events = feed_events(
            &self.db,
            &self.cfg,
            self.db.load_alert_states()?,
            deploys,
            now - 86_400,
            now,
        )?;

        let produced = self
            .produced
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        for e in entities.iter().filter(|e| e.status == "stale") {
            // a relayed entity went quiet when its telemetry was last
            // *produced*; its series may still be scraped every minute.
            let (at, note) = match produced
                .get(&e.name)
                .filter(|_| self.cfg.produced_at(&e.name).is_some())
            {
                Some(&t) => (
                    t,
                    format!(
                        "telemetry last produced at {} ({} ago); values shown are from then",
                        crate::narrate::clock(t),
                        fmt_duration((now - t).max(0))
                    ),
                ),
                None => (
                    e.last_seen,
                    format!(
                        "no samples for {}",
                        fmt_duration((now - e.last_seen).max(0))
                    ),
                ),
            };
            events.push(crate::narrate::Event {
                fired_at: None,
                class: crate::narrate::Class::EntityStale,
                entity: e.name.clone(),
                at,
                severity: "warn".into(),
                state: "info".into(),
                summary: String::new(),
                description: String::new(),
                value: None,
                note: Some(note),
            });
        }

        Ok(crate::narrate::compose_feed(events, now))
    }

    fn build_alert_views(
        &self,
        instances: &[Instance],
    ) -> anyhow::Result<std::collections::HashMap<String, crate::cache::AlertStateView>> {
        let mut out = std::collections::HashMap::new();
        for s in self.db.load_alert_states()? {
            let sev = instances
                .iter()
                .find(|i| i.rule.id == s.rule_id && i.entity == s.entity)
                .map(|i| i.severity.as_str())
                .unwrap_or("warn");
            out.insert(
                format!("{}/{}", s.rule_id, s.entity),
                crate::cache::AlertStateView {
                    rule_id: s.rule_id,
                    entity: s.entity,
                    state: s.state,
                    since: s.since,
                    summary: s.summary,
                    description: s.description,
                    value: s.value,
                    severity: sev.into(),
                },
            );
        }
        Ok(out)
    }
}

/// the key, under each host, of its boot time in the timer-trigger map: no
/// unit is named this.
pub(crate) const BOOT: &str = "\0boot";

/// a service's unit problems — matched
/// units that are failed, expected timers that are overdue (past
/// `timer_grace`) or have never fired — as (count, sentence, rows). An
/// expected timer is looked up on every host and the newest trigger wins;
/// a failed unit counts on every host. The sentence names each problem:
/// "shop: mi-publish-site.service failed"; the rows are the
/// separate problem sentences, joined as "…; …" in the sentence (the
/// Units card shows them one per line). A unit failed on a host other
/// than the service's own `home` names that host.
pub(crate) fn units_problems(
    service: &str,
    home: Option<&str>,
    hosts: &[String],
    units: &crate::config::UnitsConfig,
    failed: &std::collections::HashMap<String, Vec<String>>,
    triggers: &std::collections::HashMap<(String, String), f64>,
    now: i64,
) -> (usize, String, Vec<String>) {
    let mut problems: Vec<String> = hosts
        .iter()
        .flat_map(|h| failed.get(h).into_iter().flatten().map(move |n| (h, n)))
        .filter(|(_, n)| {
            units
                .r#match
                .iter()
                .any(|g| crate::config::unit_glob_match(g, n))
        })
        .map(|(h, n)| match home {
            Some(o) if o != h => format!("{n} failed on {h}"),
            _ => format!("{n} failed"),
        })
        .collect();
    problems.sort();
    problems.dedup();
    for (name, every) in &units.expect {
        let e = every.secs();
        // the newest trigger wins (a moved service's old copy may
        // still be listed on its former host).
        let newest = hosts
            .iter()
            .filter_map(|h| triggers.get(&(h.clone(), name.clone())))
            .copied()
            .max_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
            // systemd reports 0 for a timer that has never fired, not 1970.
            .filter(|t| *t > 0.0);
        // a timer reads 0 until it first fires after a boot; while
        // its host has been up less than one interval plus grace, it isn't due.
        let not_due = || {
            hosts.iter().any(|h| {
                triggers.get(&(h.clone(), name.clone())) == Some(&0.0)
                    && triggers
                        .get(&(h.clone(), BOOT.to_string()))
                        .is_some_and(|b| now - (*b as i64) < e + crate::config::timer_grace(e))
            })
        };
        match newest {
            None if not_due() => {}
            None => problems.push(format!("{name} has not fired")),
            Some(ts) => {
                let age = now - ts as i64;
                if age > e + crate::config::timer_grace(e) {
                    problems.push(format!(
                        "{name} last fired {} ago (expected every {})",
                        fmt_duration(age),
                        fmt_duration(e)
                    ));
                }
            }
        }
    }
    let n = problems.len();
    let sentence = if n == 0 {
        format!(
            "{service}'s units on {} are running and its timers are on time",
            hosts.join(", ")
        )
    } else {
        format!("{service}: {}", problems.join("; "))
    };
    (n, sentence, problems)
}

/// review: the timer gap shared by the units rule and the
/// Units card — an expected timer with no trigger on any host is a gap
/// while not every discovered host is being scraped (or the up query
/// failed). A gap never reads as "has not fired".
fn units_timer_gap(
    cfg: &Config,
    e: &crate::db::Entity,
    hosts: &[String],
    triggers: Option<&std::collections::HashMap<(String, String), f64>>,
    host_up: Option<&std::collections::HashMap<String, f64>>,
) -> bool {
    let Some(units) = cfg
        .services
        .iter()
        .find(|s| s.name == e.name)
        .and_then(|s| s.units.as_ref())
    else {
        return false;
    };
    let timer_gap = units.expect.iter().any(|(name, _)| {
        !hosts
            .iter()
            .any(|h| triggers.is_some_and(|tt| tt.contains_key(&(h.clone(), name.clone()))))
    });
    let all_up =
        host_up.is_some_and(|m| !hosts.is_empty() && hosts.iter().all(|h| m.get(h) == Some(&1.0)));
    timer_gap && !all_up
}

/// the entity page's Units card.
/// A service with `[units]` (any `alert` value) shows its matched units
/// and expected timers on its host, from the same data the units rule
/// reads; a host shows its failed units, when the pass runs the
/// fleet-wide query. `None` on a data gap — a skipped or failed query,
/// or an unknown host — so a gap never reads as "all running".
fn units_view(
    cfg: &Config,
    hosts: &[String],
    e: &crate::db::Entity,
    failed: Option<&std::collections::HashMap<String, Vec<String>>>,
    triggers: Option<&std::collections::HashMap<(String, String), f64>>,
    now: i64,
) -> Option<crate::cache::UnitsView> {
    let view = |rows: Vec<String>, failed_n: usize, summary: String| crate::cache::UnitsView {
        status: if rows.is_empty() {
            "all running".to_string()
        } else if failed_n == rows.len() {
            format!("{} failed", rows.len())
        } else if failed_n == 0 && rows.len() == 1 {
            "1 overdue".to_string()
        } else {
            format!("{} problems", rows.len())
        },
        tone: if failed_n > 0 {
            "bad"
        } else if rows.is_empty() {
            "good"
        } else {
            "warn"
        }
        .to_string(),
        rows,
        summary,
    };
    match crate::catalog::EntityKind::parse(&e.kind) {
        Some(crate::catalog::EntityKind::Service) => {
            let units = cfg
                .services
                .iter()
                .find(|s| s.name == e.name)
                .and_then(|s| s.units.as_ref())?
                .clone();
            if units.r#match.is_empty() {
                return None;
            }
            let failed = failed?;
            // No expected timers: the trigger query is not needed.
            let tt = if units.expect.is_empty() {
                &std::collections::HashMap::new()
            } else {
                triggers?
            };
            let (n, _sentence, rows) =
                units_problems(&e.name, e.host.as_deref(), hosts, &units, failed, tt, now);
            // How many of the problems are failed units (the rest are
            // timers) — the same glob match the rule applies, on every
            // host, one per host a unit failed on.
            let failed_n = hosts
                .iter()
                .flat_map(|h| failed.get(h).into_iter().flatten().map(move |nm| (h, nm)))
                .filter(|(_, nm)| {
                    units
                        .r#match
                        .iter()
                        .any(|g| crate::config::unit_glob_match(g, nm))
                })
                .collect::<std::collections::BTreeSet<_>>()
                .len();
            let summary = if n == 0 {
                if units.expect.is_empty() {
                    format!("{}'s units are running", e.name)
                } else {
                    format!("{}'s units are running and its timers are on time", e.name)
                }
            } else {
                String::new()
            };
            Some(view(rows, failed_n, summary))
        }
        Some(crate::catalog::EntityKind::Host) => {
            if !cfg.needs_failed_units() {
                return None;
            }
            let failed = failed?;
            let names = failed.get(&e.name).cloned().unwrap_or_default();
            let rows = names.iter().map(|n| format!("{n} failed")).collect();
            Some(view(rows, names.len(), "No failed units".to_string()))
        }
        _ => None,
    }
}

/// every unit currently in state `failed`, fleet-wide.
/// node_exporter exports each unit once per state, valued 0 or 1.
pub(crate) const FAILED_UNITS_QUERY: &str = "node_systemd_unit_state{state=\"failed\"} == 1";

/// the discovered host a row belongs to — the configured host
/// label's value, else the instance head, mapped through the uname
/// nodename when the head is an IP discovery could not name.
/// `None` when the row names no discovered host.
/// `pub(crate)` so the MCP `units` tool resolves a row's host the
/// same way the poller does.
pub(crate) fn host_row_name(
    labels: &std::collections::BTreeMap<String, String>,
    hl: &Option<String>,
    il: &str,
    hosts: &[String],
    nodename: &std::collections::HashMap<String, String>,
) -> Option<String> {
    let cand = |v: &str| hosts.iter().any(|h| h == v).then(|| v.to_string());
    match hl {
        Some(l) => labels.get(l).and_then(|v| cand(v)),
        None => {
            let i = labels.get(il)?;
            let head = crate::discover::instance_head(i);
            cand(head).or_else(|| nodename.get(i).and_then(|n| cand(n)))
        }
    }
}

/// One deploy event from the JSONL log (D9).
/// the feed's events in `[from, to]` — the alert states
/// given (current ones for the live pass, reconstructed ones for a past
/// cursor), the resolves, deploys and service events of the window. Shared
/// by the live pass and [`feed_at`], so the cursor's feed reads the same.
pub fn feed_events(
    db: &crate::db::Db,
    cfg: &crate::config::Config,
    active: Vec<crate::db::AlertState>,
    deploys: &[Deploy],
    from: i64,
    to: i64,
) -> anyhow::Result<Vec<crate::narrate::Event>> {
    let mut events: Vec<crate::narrate::Event> = Vec::new();

    for s in active {
        if s.state != "firing" && s.state != "acked" {
            continue;
        }
        let rule = cfg.alerts.rules.iter().find(|r| r.id == s.rule_id);
        let backend = s.rule_id == BACKEND_STALE_RULE_ID;
        let unit = rule.and_then(|r| r.unit.clone()).unwrap_or_default();
        let sev = if backend {
            "page".to_string()
        } else {
            rule.map(|r| r.severity)
                .unwrap_or(crate::config::Severity::Warn)
                .as_str()
                .to_string()
        };
        events.push(crate::narrate::Event {
            fired_at: None,
            class: if backend {
                crate::narrate::Class::BackendStale
            } else {
                crate::narrate::Class::Threshold
            },
            entity: s.entity,
            at: s.since,
            severity: sev,
            state: s.state,
            summary: s.summary,
            description: s.description,
            value: s
                .value
                .filter(|v| v.is_finite())
                .map(|v| crate::narrate::fmt_value(v, &unit)),
            note: None,
        });
    }

    // Resolved in the last 24 h, read by time window
    // (a row-count limit let one flapping host push out the rest);
    // compose_feed collapses them to "N resolved since HH:MM" per entity.
    // a resolved page keeps its own row — the
    // thing that woke you stays findable after it cleared — placed at
    // its firing moment, with "fired HH:MM, resolved HH:MM" as `note`.
    // review: one row per resolved page instance — its newest
    // resolve, dated by the resolve, linking its firing — so a flapping
    // page is one line ("resolved 4× in 24 h"), never a flood. Other
    // resolves are counted per entity by compose_feed.
    let mut pages: Vec<(crate::db::AlertEvent, usize)> = Vec::new();
    for e in db.resolved_events_between(from, to)? {
        let backend = e.rule_id == BACKEND_STALE_RULE_ID;
        let page = backend
            || cfg
                .alerts
                .rules
                .iter()
                .any(|r| r.id == e.rule_id && r.severity == crate::config::Severity::Page);
        if page {
            // Newest first: the first seen per instance is its newest resolve.
            match pages
                .iter_mut()
                .find(|(p, _)| p.rule_id == e.rule_id && p.entity == e.entity)
            {
                Some(p) => p.1 += 1,
                None => pages.push((e, 1)),
            }
            continue;
        }
        events.push(crate::narrate::Event {
            fired_at: None,
            class: crate::narrate::Class::Threshold,
            entity: e.entity,
            at: e.at,
            severity: "ok".into(),
            state: "resolved".into(),
            summary: e.summary,
            description: e.description,
            value: None,
            note: None,
        });
    }
    for (e, n) in pages {
        let fired = db
            .last_transition_at(&e.rule_id, &e.entity, "firing", e.at)
            .ok()
            .flatten();
        let mut note = match fired {
            Some(f) => format!(
                "fired {}, resolved {}",
                crate::narrate::clock(f),
                crate::narrate::clock(e.at)
            ),
            None => format!("resolved {}", crate::narrate::clock(e.at)),
        };
        if n > 1 {
            note.push_str(&format!(" · resolved {n}× in 24 h"));
        }
        events.push(crate::narrate::Event {
            fired_at: fired,
            class: if e.rule_id == BACKEND_STALE_RULE_ID {
                crate::narrate::Class::BackendStale
            } else {
                crate::narrate::Class::Threshold
            },
            entity: e.entity,
            at: e.at,
            severity: "page".into(),
            state: "resolved".into(),
            summary: e.summary,
            description: e.description,
            value: None,
            note: Some(note),
        });
    }

    for d in deploys {
        events.push(crate::narrate::Event {
            fired_at: None,
            class: crate::narrate::Class::Deploy,
            entity: d.entity.clone(),
            at: d.at,
            severity: "info".into(),
            state: "info".into(),
            summary: String::new(),
            description: String::new(),
            value: None,
            note: d.note.clone(),
        });
    }

    // run / crash events in the last 24 h, at their own moment;
    // host change events (reboot / kernel / reboot_required),
    // whose sentences live in narrate (read from `at` and `note`).
    for (entity, class, at, status, note) in db.service_events_between(from, to).unwrap_or_default()
    {
        let hhmm = crate::narrate::clock(at);
        let (cls, severity, summary, description, note) = match (class.as_str(), status.as_str()) {
            ("run", "failed") if !note.is_empty() => (
                crate::narrate::Class::Run,
                "warn",
                format!("{entity}'s run failed at stage {note}"),
                format!("finished {hhmm}"),
                None,
            ),
            ("run", "failed") => (
                crate::narrate::Class::Run,
                "warn",
                format!("{entity}'s run failed"),
                format!("finished {hhmm}"),
                None,
            ),
            ("run", "partial") if !note.is_empty() => (
                crate::narrate::Class::Run,
                "warn",
                format!("{entity}'s run finished with {note} partial"),
                format!("finished {hhmm}"),
                None,
            ),
            ("run", "unknown") => (
                crate::narrate::Class::Run,
                "info",
                format!("{entity}'s run finished"),
                format!("finished {hhmm}; its stage status could not be read"),
                None,
            ),
            // review: a partial run without a stage name is partial, not ok.
            ("run", "partial") => (
                crate::narrate::Class::Run,
                "warn",
                format!("{entity}'s run finished partial"),
                format!("finished {hhmm}"),
                None,
            ),
            ("run", _) => (
                crate::narrate::Class::Run,
                "ok",
                format!("{entity}'s run finished ok"),
                format!("finished {hhmm}"),
                None,
            ),
            ("crash", _) => (
                crate::narrate::Class::Run,
                "page",
                format!("{entity}'s run crashed"),
                format!("started {hhmm} and never finished"),
                None,
            ),
            ("reboot", _) => (
                crate::narrate::Class::Reboot,
                "info",
                String::new(),
                String::new(),
                None,
            ),
            ("kernel", _) => (
                crate::narrate::Class::Kernel,
                "info",
                String::new(),
                String::new(),
                Some(note.clone()),
            ),
            ("reboot_required", "cleared") => (
                crate::narrate::Class::RebootRequired,
                "ok",
                String::new(),
                String::new(),
                None,
            ),
            ("reboot_required", _) => (
                crate::narrate::Class::RebootRequired,
                "warn",
                String::new(),
                String::new(),
                None,
            ),
            _ => continue, // deploys are narrated from the deploy list
        };
        events.push(crate::narrate::Event {
            fired_at: None,
            class: cls,
            entity,
            at,
            severity: severity.into(),
            state: "info".into(),
            summary,
            description,
            value: None,
            note,
        });
    }
    Ok(events)
}

/// the feed as it was at `at` — alert states
/// rebuilt from the transitions (the last one per instance at or before
/// `at`, kept when firing or acked, dated by its firing), the 24 h of
/// resolves, deploys and service events before it, composed at `at`.
/// Stale entities are not reconstructed (no history of them is kept).
pub fn feed_at(
    db: &crate::db::Db,
    cfg: &crate::config::Config,
    at: i64,
) -> anyhow::Result<Vec<crate::cache::FeedItem>> {
    // review: one grouped query (each instance's newest transition at
    // or before `at`, with its newest firing's sentence), not a scan of 40
    // days of rows into memory.
    let last: Vec<crate::db::AlertState> = db
        .states_at(at - 40 * 86_400, at)?
        .into_iter()
        .filter(|s| s.2 == "firing" || s.2 == "acked")
        .map(
            |(rule_id, entity, state, fired, summary, description, value)| crate::db::AlertState {
                rule_id,
                entity,
                state,
                since: fired.unwrap_or(at),
                for_secs: 0,
                pending_since: None,
                last_notified: None,
                summary,
                description,
                value,
            },
        )
        .collect();
    let deploys = deploys_between(db, &cfg.data_dir, at - 86_400, at);
    let events = feed_events(db, cfg, last, &deploys, at - 86_400, at)?;
    Ok(crate::narrate::compose_feed(events, at))
}

#[derive(Clone)]
pub struct Deploy {
    pub at: i64,
    pub entity: String,
    pub note: Option<String>,
}

/// The deploys in `[from, to]`: the `deploy` service events plus the
/// `curlew event deploy` JSONL (shared with the MCP fleet_status, so
/// a count never depends on what the capped feed kept).
pub fn deploys_between(
    db: &crate::db::Db,
    data_dir: &std::path::Path,
    from: i64,
    to: i64,
) -> Vec<Deploy> {
    // review: one deploy reported by both sources — the service's own
    // (a service event: metric or status-report build change) and a
    // `curlew event deploy` line — within 10 min counts once. Only across
    // sources: two deploys from one source are two deploys (a redeploy).
    // one-to-one — lines with a note first, then empty-note lines
    // (so a noteless line cannot take a versioned line's partner), each in
    // time order absorbing at most one unused service deploy, a versioned
    // match before an empty-note one, then the earliest (so a chain of
    // redeploys pairs off in order) — and notes compare version tokens
    // (split on whitespace and ( ) , : - + _ / @ = ; " ', a trailing '.' trimmed,
    // a leading "v" before a digit dropped; hex ids of 7+ match by prefix
    // when either holds a letter a–f). Notes match when either is empty or
    // one's tokens all appear in the other's ("v31 (0.31.0)" and "v0.31.0",
    // "web@1.2.3" and "1.2.3"; not "1.2" and "1.2.3"). Known: "1.2.3" also
    // pairs "1.2.3-rc1" and "1.2.3+b" (git describe "v1.2.3-4-gabc1234" and
    // semver "0.31.0+abc1234" must pair "1.2.3" / "0.31.0").
    // pair over [from − 600, to] and trim after, so a pair that
    // straddles `from` counts once (by the service event's time), not twice.
    let (svc, mut jsonl) = deploys_raw(db, data_dir, from.saturating_sub(600), to);
    let tokens = |n: &Option<String>| -> Vec<String> {
        n.as_deref()
            .unwrap_or("")
            .split(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '(' | ')'
                            | ','
                            | ':'
                            | '-'
                            | '+'
                            | '_'
                            | '/'
                            | '@'
                            | '='
                            | ';'
                            | '"'
                            | '\''
                    )
            })
            .map(|t| t.trim_end_matches('.'))
            .filter(|t| !t.is_empty())
            .map(|t| {
                let t = t.to_ascii_lowercase();
                match t.strip_prefix('v') {
                    Some(r) if r.starts_with(|c: char| c.is_ascii_digit()) => r.to_string(),
                    _ => t,
                }
            })
            .collect()
    };
    let same_token = |a: &str, b: &str| {
        let hex = |t: &str| t.len() >= 7 && t.chars().all(|c| c.is_ascii_hexdigit());
        let letter = |t: &str| t.chars().any(|c| matches!(c, 'a'..='f'));
        a == b
            || (hex(a)
                && hex(b)
                && (letter(a) || letter(b))
                && (a.starts_with(b) || b.starts_with(a)))
    };
    let same_note = |a: &Option<String>, b: &Option<String>| {
        let (x, y) = (tokens(a), tokens(b));
        x.iter().all(|t| y.iter().any(|u| same_token(t, u)))
            || y.iter().all(|t| x.iter().any(|u| same_token(t, u)))
    };
    jsonl.sort_by_key(|d| (tokens(&d.note).is_empty(), d.at));
    let mut used = vec![false; svc.len()];
    let mut out = svc.clone();
    for d in jsonl {
        let hit = svc
            .iter()
            .enumerate()
            .filter(|(i, o)| {
                !used[*i]
                    && o.entity == d.entity
                    && (d.at - o.at).abs() <= 600
                    && same_note(&o.note, &d.note)
            })
            .min_by_key(|(_, o)| (tokens(&o.note).is_empty(), o.at))
            .map(|(i, _)| i);
        match hit {
            Some(i) => used[i] = true,
            None => out.push(d),
        }
    }
    out.retain(|d| d.at >= from);
    out.sort_by_key(|d| d.at);
    out
}

fn deploys_raw(
    db: &crate::db::Db,
    data_dir: &std::path::Path,
    from: i64,
    to: i64,
) -> (Vec<Deploy>, Vec<Deploy>) {
    let svc: Vec<Deploy> = db
        .service_events_between(from, to)
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e.1 == "deploy")
        .map(|e| Deploy {
            at: e.2,
            entity: e.0,
            note: (!e.4.is_empty()).then_some(e.4),
        })
        .collect();
    let mut out: Vec<Deploy> = Vec::new();
    let Ok(text) = std::fs::read_to_string(data_dir.join("events.jsonl")) else {
        return (svc, out);
    };
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("kind").and_then(|k| k.as_str()) != Some("deploy") {
            continue;
        }
        let at = match v.get("at").and_then(|a| a.as_i64()) {
            Some(a) if a >= from && a <= to => a,
            _ => continue,
        };
        let entity = match v.get("entity").and_then(|e| e.as_str()) {
            Some(e) if !e.is_empty() => e.to_string(),
            _ => continue,
        };
        let note = v.get("note").and_then(|n| n.as_str()).map(str::to_string);
        out.push(Deploy { at, entity, note });
    }
    (svc, out)
}

/// The chart ticks for one entity: (ts, version-or-"deploy").
fn deploy_ticks(deploys: &[Deploy], entity: &str) -> Vec<(f64, String)> {
    deploys
        .iter()
        .filter(|d| d.entity == entity)
        .map(|d| {
            (
                d.at as f64,
                d.note.clone().unwrap_or_else(|| "deploy".into()),
            )
        })
        .collect()
}

/// "45 m", "3 h", "2 d" — the entity_stale narration.
/// a job's produced bytes as a person reads them
/// ("2.1 GB"); decimal, like the metric names say.
fn fmt_bytes(v: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut x = v.abs();
    let mut i = 0usize;
    while x >= 1000.0 && i < UNITS.len() - 1 {
        x /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{:.0} B", v)
    } else {
        format!("{:.1} {}", x, UNITS[i])
    }
}

/// one job's card row and rule input, from its
/// instant-query data. `None` data is a gap: no row, the rule is held.
/// The rule value is 1 while the job is overdue (last success older than
/// `every` + `timer_grace`) or its last success was not verified,
/// -1 otherwise.
pub(crate) fn judge_job(
    service: &str,
    job: &crate::config::JobConfig,
    s: Option<&JobSample>,
    now: i64,
) -> (Option<crate::cache::JobRow>, Option<(f64, String)>) {
    let Some(s) = s else { return (None, None) };
    let every = job.every.secs();
    let grace = crate::config::timer_grace(every);
    let age = now.saturating_sub(s.last);
    let overdue = age > every + grace;
    let unverified = s.verified.is_some_and(|v| v == 0.0);
    let warn = overdue || unverified;
    let (sentence, rule_sentence) = if overdue {
        // JOBS.md: "overdue by 3 h" is how far past `every`, not the
        // whole age; the rule's sentence carries the whole age.
        (
            format!(
                "{}: overdue by {} (expected every {})",
                job.name,
                fmt_duration(age - every),
                fmt_duration(every)
            ),
            format!(
                "{}'s {} last succeeded {} ago (expected every {})",
                service,
                job.name,
                fmt_duration(age),
                fmt_duration(every)
            ),
        )
    } else if unverified {
        (
            format!("{}: last run not verified", job.name),
            format!("{}'s {}: last run not verified", service, job.name),
        )
    } else {
        let mut parts = vec![format!("last good {} ago", fmt_duration(age))];
        if let Some(b) = s.bytes {
            parts.push(fmt_bytes(b));
        }
        if let Some(i) = s.items {
            parts.push(format!("{} items", i as i64));
        }
        if s.verified.is_some_and(|v| v > 0.0) {
            parts.push("verified".to_string());
        }
        (format!("{}: {}", job.name, parts.join(", ")), String::new())
    };
    (
        Some(crate::cache::JobRow { sentence, warn }),
        Some((if warn { 1.0 } else { -1.0 }, rule_sentence)),
    )
}

/// one job's instant-query data — the unix time of the
/// last success (0 = it never succeeded) and the optional produced
/// quantities.
pub(crate) struct JobSample {
    pub last: i64,
    pub bytes: Option<f64>,
    pub items: Option<f64>,
    pub verified: Option<f64>,
}

/// part 2: `burn::WINDOWS` as query ranges and as sentence words.
pub(crate) const RATIO_WINDOW_STRINGS: [&str; 7] = ["5m", "30m", "1h", "2h", "6h", "1d", "3d"];
const RATIO_WINDOW_LABELS: [&str; 7] = ["5 m", "30 m", "1 h", "2 h", "6 h", "1 d", "3 d"];

/// The sentence name of a burn window in seconds.
fn ratio_window_label(secs: u32) -> &'static str {
    for (i, w) in crate::burn::WINDOWS.iter().enumerate() {
        if *w == secs {
            return RATIO_WINDOW_LABELS[i];
        }
    }
    ""
}

pub(crate) fn fmt_duration(secs: i64) -> String {
    if secs < 5_400 {
        format!("{} m", secs / 60)
    } else if secs < 172_800 {
        format!("{} h", secs / 3_600)
    } else {
        format!("{} d", secs / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use super::{deploy_ticks, Deploy};

    #[test]
    fn deploy_ticks_group_per_entity() {
        let deploys = vec![
            Deploy {
                at: 1,
                entity: "web1".into(),
                note: Some("v1".into()),
            },
            Deploy {
                at: 2,
                entity: "web1".into(),
                note: None,
            },
            Deploy {
                at: 3,
                entity: "scorer".into(),
                note: Some("v2".into()),
            },
        ];
        let t = deploy_ticks(&deploys, "web1");
        assert_eq!(t, vec![(1.0, "v1".into()), (2.0, "deploy".into())]);
        assert_eq!(deploy_ticks(&deploys, "scorer"), vec![(3.0, "v2".into())]);
    }

    #[test]
    fn duration_reads_as_a_sentence() {
        assert_eq!(super::fmt_duration(45 * 60), "45 m");
        assert_eq!(super::fmt_duration(3 * 3_600), "3 h");
        assert_eq!(super::fmt_duration(2 * 86_400), "2 d");
    }
}
