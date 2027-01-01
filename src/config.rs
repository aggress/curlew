use std::path::PathBuf;

use anyhow::Context;
use serde::{Deserialize, Serialize};

/// Duration serialized as a human string ("30s", "15m", "90d").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Dur(i64);

impl TryFrom<String> for Dur {
    type Error = humantime::DurationError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Ok(Dur(humantime::parse_duration(&s)?.as_secs() as i64))
    }
}

impl From<Dur> for String {
    fn from(d: Dur) -> String {
        humantime::format_duration(std::time::Duration::from_secs(d.0 as u64)).to_string()
    }
}

impl Dur {
    pub const fn secs(self) -> i64 {
        self.0
    }
    pub const fn from_secs(s: i64) -> Self {
        Dur(s)
    }
}

/// Curlew configuration. Loaded from a single TOML file, overridable via
/// `CURLEW_*` environment variables for the common knobs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Server bind address for the web UI and API.
    pub bind: String,
    /// Base URL used when constructing Pushover deep links (a LAN or VPN address).
    pub public_url: String,
    /// Where the SQLite state database lives.
    pub data_dir: PathBuf,
    /// Polling cadence for the evaluation pass.
    pub poll: PollConfig,
    pub backends: BackendsConfig,
    pub discovery: DiscoveryConfig,
    pub alerts: AlertsConfig,
    pub pushover: PushoverConfig,
    pub events: EventsConfig,
    pub notifications: NotificationsConfig,
    /// presentation settings.
    pub ui: UiConfig,
    /// the panel catalog — the embedded default, overridden by id.
    pub catalog: CatalogConfig,
    /// window SLOs — "the run finishes ok before a deadline on
    /// at least N of the last M days".
    pub slos: Vec<SloConfig>,
    /// ratio SLOs — "99.5 % of requests succeed over
    /// window_days", evaluated by multiwindow burn rates (src/burn.rs).
    pub ratio_slos: Vec<RatioSloConfig>,
    /// per-service identity and semantics — ingress and
    /// the produced-at clock. Never panels.
    pub services: Vec<ServiceConfig>,
    /// a directory of `*.toml` service
    /// modules, loaded in file-name order. Each is data, never code.
    pub modules_dir: Option<PathBuf>,
    /// the folder unit-capture@.service
    /// writes failed units' journal records to; unset = no journal on alerts.
    pub unit_capture_dir: Option<PathBuf>,
    /// records pushed from other hosts.
    pub units: UnitPushConfig,
    /// the modules loaded from `modules_dir`, remembered so
    /// `doctor` can report one line per module.
    #[serde(default, skip_serializing)]
    pub modules: Vec<LoadedModule>,
    /// the admin socket for `curlew token`.
    #[serde(default)]
    pub agents: AgentsConfig,
    /// host-level built-ins (the unit-failed rule).
    pub hosts: HostsConfig,
    /// the UI's writes are served only on this socket,
    /// behind nginx's sign-in; unset = served on `bind` (dev and tests).
    pub sign_in: Option<SignInConfig>,
}

/// the reverse proxy's forward-auth sets `Remote-User` itself, and only
/// nginx's group can open the socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignInConfig {
    /// The Unix socket the reverse proxy forwards signed-in requests to.
    pub socket: PathBuf,
    /// The one `Remote-User` allowed to write.
    pub user: String,
    /// The signed-in address, named when `bind` refuses a write.
    pub url: String,
}

/// a window SLO over a service's run events
///. A day is good when a run finished ok (no failed or partial
/// stage) before `deadline` local time that day; the budget is in days.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SloConfig {
    /// Stable identifier; the built-in rule is `curlew.slo.<id>`.
    pub id: String,
    /// The service whose `run` events count.
    pub entity: String,
    /// The promise in words, e.g. "nightly run ok before 07:00".
    pub objective: String,
    /// Local "HH:MM" by which the day's run must have finished ok.
    pub deadline: String,
    /// IANA zone `deadline` is in, e.g. "Europe/London".
    pub tz: String,
    /// Which days count: "weekdays" (Mon–Fri, trading days) or "all".
    #[serde(default = "default_slo_days")]
    pub days: String,
    /// Days in the window. Default 30.
    #[serde(default = "default_window_days")]
    pub window_days: u32,
    /// Bad days allowed in the window (29 of 30 = 1).
    #[serde(default = "default_allowed_bad")]
    pub allowed_bad: u32,
    /// Severity of the built-in "budget exhausted" rule.
    #[serde(default = "default_slo_severity")]
    pub severity: Severity,
    /// judge each day by the service's own verdict instead of the
    /// run events: `verdict = { from = "report", good = [...] }`.
    #[serde(default)]
    pub verdict: Option<SloVerdict>,
    /// display only — a line shown with the SLO while the latest
    /// scheduled run's verdict is `when`. Never changes the count.
    #[serde(default)]
    pub note: Option<SloNote>,
}

/// where an SLO's day verdict
/// comes from. A day is good when the latest scheduled run the service
/// reported that day, before the deadline, has a verdict in `good`; no
/// such run (missing or stale) is a bad day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SloVerdict {
    pub from: VerdictFrom,
    /// Verdicts that make a good day. Default
    /// `["ok", "ok_known", "nothing_due", "skipped"]`.
    #[serde(default = "verdict_good_default")]
    pub good: Vec<String>,
}

/// verdict sources. Only the status report today.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VerdictFrom {
    Report,
}

fn verdict_good_default() -> Vec<String> {
    ["ok", "ok_known", "nothing_due", "skipped"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// an SLO's display note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SloNote {
    /// The latest scheduled run's verdict that shows the note.
    pub when: String,
    /// The line shown.
    pub text: String,
}

/// a ratio SLO over request metrics. `errors` and
/// `total` are PromQL error and total counts with `{window}` filled in by
/// Curlew; a pair of windows breaches when both burn above its threshold
/// (SLO_RATIO §3).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RatioSloConfig {
    /// Stable identifier; the built-in rule is `curlew.slo.<id>`.
    pub id: String,
    /// The service the SLO belongs to.
    pub entity: String,
    /// The promise in words, e.g. "99.5% of requests succeed over 30 days".
    pub objective: String,
    /// The good fraction promised, between 0 and 1, e.g. 0.995.
    pub target: f64,
    /// Days the error budget spans.
    pub window_days: u32,
    /// PromQL error count over `{window}`.
    pub errors: String,
    /// PromQL total count over `{window}`.
    pub total: String,
    /// Severity of the built-in "burning its error budget" rule.
    #[serde(default = "default_slo_severity")]
    pub severity: Severity,
}

fn default_slo_days() -> String {
    "weekdays".into()
}
fn default_window_days() -> u32 {
    30
}
fn default_allowed_bad() -> u32 {
    1
}
fn default_slo_severity() -> Severity {
    Severity::Warn
}

/// id prefix of the built-in rule each SLO implies.
pub const SLO_RULE_PREFIX: &str = "curlew.slo.";

/// catalog overrides without a rebuild.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CatalogConfig {
    /// A TOML file of `[[panel]]` entries merged onto the default by id
    /// (replace fields, add a panel, or `enabled = false` to drop one).
    pub path: Option<PathBuf>,
    /// Which mapping set tagged panels come from ("semconv" or "obi").
    pub mapping: String,
}

impl Default for CatalogConfig {
    fn default() -> Self {
        Self {
            path: None,
            mapping: "semconv".into(),
        }
    }
}

/// presentation settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    /// IANA zone for server-rendered times (feed, cards, pill, next run);
    /// the browser shows its own local time, so set this to where you are.
    pub timezone: String,
    /// An absolute folder holding a theme kit (kit.css, kit-theme.js, kit.js, fonts/, birds/, and a SHA256SUMS
    /// that lists and checks them) to use instead of the built-in look. A plain folder is read once, at start. A
    /// folder behind a link a deploy switches needs the SHA256SUMS: a new target is read on the next request, whole
    /// or not at all. At start a kit it can't read refuses it, unless
    /// `theme_fallback` is set. Unset: the built-in look.
    pub theme_dir: Option<std::path::PathBuf>,
    /// The kit's own names for its stylesheet, before-paint script and script, when they aren't kit.*.
    pub theme_names: ThemeNames,
    /// An absolute folder with a kit in Curlew's names, served when `theme_dir`'s can't be read at start.
    pub theme_fallback: Option<std::path::PathBuf>,
    /// The kit's app list, a script served at /theme/apps.js for the top bar's app menu and read per request, so
    /// an edit needs no restart. Used only with `theme_dir`. Unset: no menu.
    #[serde(alias = "house_apps")] // the 0.9 name, accepted for one release
    pub apps: Option<std::path::PathBuf>,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            timezone: "UTC".into(),
            theme_dir: None,
            theme_names: ThemeNames::default(),
            theme_fallback: None,
            apps: None,
        }
    }
}

/// A path inside a kit's folder: relative, with no `..`.
pub fn is_inside(p: &str) -> bool {
    !p.is_empty()
        && std::path::Path::new(p)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// `[ui] theme_names`: paths inside the kit's folder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeNames {
    /// The stylesheet, served at /theme/kit.css.
    pub css: String,
    /// The script run before paint (it picks the theme), served at /theme/kit-theme.js.
    pub before_paint: String,
    /// The script (top bar, menus), served at /theme/kit.js.
    pub js: String,
}

impl Default for ThemeNames {
    fn default() -> Self {
        Self {
            css: "kit.css".into(),
            before_paint: "kit-theme.js".into(),
            js: "kit.js".into(),
        }
    }
}

impl UiConfig {
    pub fn tz(&self) -> anyhow::Result<chrono_tz::Tz> {
        self.timezone
            .parse()
            .map_err(|e| anyhow::anyhow!("[ui] timezone {:?}: {e}", self.timezone))
    }
}

/// How a service's telemetry reaches the backend (ARCH D12). It decides
/// which clock Curlew trusts for the entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Ingress {
    /// Prometheus scrapes the service's own listener: scrape time is honest.
    #[default]
    Scrape,
    /// A host-local writer (node_exporter textfile, Pushgateway): scrape
    /// time says nothing about when the numbers were made — `produced_at`
    /// is required.
    Relay,
    /// OTLP / remote-write: samples carry their own timestamps.
    Push,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    /// The service's value of `[discovery] service_label`.
    pub name: String,
    /// How its telemetry reaches the backend: `scrape` (default; scrape time
    /// is the data clock), `relay` (a host-local writer; needs `produced_at`)
    /// or `push` (samples carry their own timestamps).
    #[serde(default)]
    pub ingress: Ingress,
    /// PromQL (`{entity}`-templated) whose value is the unix time the
    /// telemetry was produced, e.g. `max(x_generated_timestamp_seconds{service="{entity}"})`.
    /// When set it is the entity's data clock and its freshness.
    #[serde(default)]
    pub produced_at: Option<String>,
    /// PromQL (`{entity}`-templated) that is 0 when the
    /// service is down, e.g. `mi_daemon_up{service="{entity}"}`. Keep the
    /// `reason` label (do not aggregate it away): it fills the sentence.
    /// Curlew adds a page-severity rule for it — no rule to write.
    #[serde(default)]
    pub alive: Option<String>,
    /// how long `alive` must read 0 before the built-in rule fires
    /// (its `for`); unset = `[alerts] default_for`.
    #[serde(default)]
    pub alive_for: Option<Dur>,
    /// severity of the built-in "telemetry stopped" rule for a
    /// service with a produced-at clock. Default `warn`.
    #[serde(default)]
    pub stale_severity: Option<StaleSeverity>,
    /// events read from timestamp-valued series.
    #[serde(default)]
    pub events: Vec<EventSource>,
    /// what the service's page is built around — requests
    /// (rate / errors / duration; the default) or scheduled runs.
    #[serde(default)]
    pub profile: Profile,
    /// the series a `scheduled` service's page is built from.
    #[serde(default)]
    pub schedule: Option<ScheduleConfig>,
    /// the service's own systemd units on its host;
    /// read by the `units` MCP tool.
    #[serde(default)]
    pub units: Option<UnitsConfig>,
    /// the host of a service known by its units alone
    /// (no series carries its service label). Needs `units`.
    #[serde(default)]
    pub host: Option<String>,
    /// where the service's status
    /// report lines are in the logs backend.
    #[serde(default)]
    pub report: Option<ReportConfig>,
    /// warn templates the service knows about, each with its reason
    /// and ticket — the log twin of the status report's known failures.
    #[serde(default)]
    pub known_logs: Vec<KnownLog>,
    /// the scheduled jobs this service should keep
    /// succeeding; each is a Jobs-card row and, when `alert`, a warn rule.
    #[serde(default)]
    pub jobs: Vec<JobConfig>,
}

/// one job that should succeed every `every` — the
/// module maps the job's own metric names, so no job-specific code. The
/// expressions are `{entity}`-templated PromQL, like the others.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobConfig {
    /// How the card and the rule name it ("nightly backup to web1").
    pub name: String,
    /// How often it should succeed ("24h").
    pub every: Dur,
    /// PromQL whose value is the unix time of the last successful run.
    pub last_success: String,
    /// Optional: what the last success produced, in bytes.
    #[serde(default)]
    pub bytes: Option<String>,
    /// Optional: what it produced, as a count.
    #[serde(default)]
    pub items: Option<String>,
    /// Optional: 1 if the last success was verified, 0 if not.
    #[serde(default)]
    pub verified: Option<String>,
    /// The built-in `curlew.job.<service>.<name>` warn rule. On unless
    /// `false`.
    #[serde(default = "job_alert_default")]
    pub alert: bool,
}

fn job_alert_default() -> bool {
    true
}

/// ids of the per-job rules
/// (`curlew.job.<service>.<name slug>`).
pub const JOB_RULE_PREFIX: &str = "curlew.job.";

/// a job name as a rule-id slug — lowercase, every run of
/// non-alphanumerics one `-` ("nightly backup to web1" →
/// "nightly-backup-to-web1").
pub fn job_slug(name: &str) -> String {
    let mut s = String::with_capacity(name.len());
    let mut prev = true; // a leading '-' would be dropped
    for c in name.chars() {
        if c.is_alphanumeric() {
            s.extend(c.to_lowercase());
            prev = false;
        } else if !prev {
            s.push('-');
            prev = true;
        }
    }
    s.trim_end_matches('-').to_string()
}

/// the id of one job's rule.
pub fn job_rule_id(service: &str, name: &str) -> String {
    format!("{JOB_RULE_PREFIX}{service}.{}", job_slug(name))
}

/// one known log pattern. `match` is the start of the message (or
/// of its template, digits as `#`): "sample.updated_at differs".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KnownLog {
    pub r#match: String,
    /// Why it is known, shown beside the pattern.
    pub reason: String,
    /// A tracking reference, shown as `known (<ticket>)`.
    #[serde(default)]
    pub ticket: Option<String>,
}

/// a service's status report source (contracts/status-report-1.md).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportConfig {
    /// A LogsQL filter that pins the reporter's unit and host, e.g.
    /// `_stream:{host.name="db1"} _SYSTEMD_UNIT:="mi-metrics.service"`.
    pub r#match: String,
    /// How old the newest report may be before it counts as stale (the
    /// heartbeat plus slack). Default 20 m.
    #[serde(default = "report_max_age_default")]
    pub max_age: Dur,
    /// The contract versions the module accepts. Default `["status/1"]`.
    #[serde(default = "report_contract_default")]
    pub contract: Vec<String>,
    /// The `facts.v` versions the module accepts (N and N-1); empty = any.
    #[serde(default)]
    pub facts: Vec<String>,
    /// alerts on fields of the report's `facts`
    /// (`[[service.report.alerts]]`).
    #[serde(default)]
    pub alerts: Vec<FactAlert>,
}

/// an alert on one top-level field of a status report's
/// `facts`, e.g. `fact = "reconciliation_ok"`, `when = "false"`. It becomes
/// the rule `curlew.fact.<service>.<fact>`. A stale or unreadable report,
/// or a missing or mistyped fact, is a data gap: the rule holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FactAlert {
    /// A top-level field of the report's `facts`.
    pub fact: String,
    /// "true" | "false" (a boolean fact), or "> n", ">= n", "< n", "<= n",
    /// "== n", "!= n" (a numeric fact).
    pub when: String,
    /// `page`, `warn` (default) or `info`.
    #[serde(default = "fact_severity_default")]
    pub severity: Severity,
    /// How long `when` must hold before the rule fires; unset = `[alerts] default_for`.
    #[serde(default, rename = "for")]
    pub for_duration: Option<Dur>,
    /// `{{entity}}` and `{{value}}` (the fact's value) are filled in.
    /// Default: `<service>'s <fact> is <value>`.
    #[serde(default)]
    pub summary: String,
    /// One-line supporting detail.
    #[serde(default)]
    pub description: String,
}

/// a fact alert's condition.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FactWhen {
    Is(bool),
    Cmp(&'static str, f64),
}

impl FactWhen {
    /// "true" / "false", or an operator and a number ("> 0", "<= 2.5").
    pub fn parse(s: &str) -> Option<FactWhen> {
        let s = s.trim();
        match s {
            "true" => return Some(FactWhen::Is(true)),
            "false" => return Some(FactWhen::Is(false)),
            _ => {}
        }
        for op in [">=", "<=", "==", "!=", ">", "<"] {
            if let Some(rest) = s.strip_prefix(op) {
                let n: f64 = rest.trim().parse().ok()?;
                return n.is_finite().then_some(FactWhen::Cmp(op, n));
            }
        }
        None
    }

    /// Whether the fact meets the condition; `None` when the value is not
    /// the type the condition reads (a boolean for true/false, a number for
    /// a comparison) — a gap, never "false".
    pub fn test(&self, v: &serde_json::Value) -> Option<bool> {
        match *self {
            FactWhen::Is(b) => v.as_bool().map(|x| x == b),
            FactWhen::Cmp(op, n) => {
                let x = v.as_f64().filter(|x| x.is_finite())?;
                Some(match op {
                    ">" => x > n,
                    ">=" => x >= n,
                    "<" => x < n,
                    "<=" => x <= n,
                    "==" => x == n,
                    _ => x != n,
                })
            }
        }
    }

    /// The type the condition reads, for the report rule's sentence.
    pub fn kind(&self) -> &'static str {
        match self {
            FactWhen::Is(_) => "a boolean",
            FactWhen::Cmp(..) => "a number",
        }
    }
}

fn fact_severity_default() -> Severity {
    Severity::Warn
}

/// the rule id of a fact alert.
pub const FACT_RULE_PREFIX: &str = "curlew.fact.";

pub fn fact_rule_id(service: &str, fact: &str) -> String {
    format!("{FACT_RULE_PREFIX}{service}.{fact}")
}

fn report_max_age_default() -> Dur {
    Dur::from_secs(20 * 60)
}

fn report_contract_default() -> Vec<String> {
    vec!["status/1".into()]
}

/// the contract versions this Curlew reads (§5: N and N-1).
pub const REPORT_CONTRACTS: &[&str] = &["status/1"];

/// ids of the per-service report rules (suffix = service name).
pub const REPORT_RULE_PREFIX: &str = "curlew.report.";

/// one per host a `[[backends.logs_store]]` holds; fires when the
/// host's newest `curlew-logs-beat.service` line is over an hour old.
pub const LOGS_BEAT_RULE_PREFIX: &str = "curlew.logs_beat.";
pub const LOGS_BEAT_UNIT: &str = "curlew-logs-beat.service";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    #[default]
    Requests,
    Scheduled,
}

/// the series a scheduled service is read from. Each
/// is `{entity}`-templated PromQL; names are the service's own (no
/// inference).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleConfig {
    /// Unix time the last run finished.
    pub last_run: String,
    /// Seconds the last run took.
    #[serde(default)]
    pub duration: Option<String>,
    /// The run's time budget (the duration chart's objective line).
    #[serde(default)]
    pub budget: Option<Dur>,
    /// Unix time of the next run.
    #[serde(default)]
    pub next_run: Option<String>,
    /// > 0 when the scheduler is armed.
    #[serde(default)]
    pub armed: Option<String>,
    /// One row per stage (label `stage_label`): 0 ok, 1 skipped, 2 failed, 3 partial.
    #[serde(default)]
    pub stages: Option<String>,
    /// The label naming the stage on `stages` rows. Default `stage`.
    #[serde(default = "default_stage_label")]
    pub stage_label: String,
    /// One row per source (label `source_label`): unix time of its last good fetch.
    #[serde(default)]
    pub sources: Option<String>,
    /// The label naming the source on `sources` rows. Default `source`.
    #[serde(default = "default_source_label")]
    pub source_label: String,
    /// A source is fresh when its last good fetch is younger than this.
    #[serde(default = "default_fresh_within")]
    pub fresh_within: Dur,
}

fn default_stage_label() -> String {
    "stage".into()
}
fn default_source_label() -> String {
    "source".into()
}
fn default_fresh_within() -> Dur {
    Dur::from_secs(36 * 3600)
}

/// a series whose *value* is the moment something
/// happened. A changed value is one event, stored at that value (not at
/// detection), deduplicated on (entity, class, value) — restart-safe.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventSource {
    /// The kind of event the series marks.
    pub class: EventClass,
    /// PromQL (`{entity}`-templated) whose value is a unix time in seconds,
    /// e.g. `max(mi_last_run_finished_timestamp_seconds{service="{entity}"})`.
    pub at: String,
    /// `run` only: PromQL with one row per stage (label `stage`) carrying
    /// its code — 0 ok, 1 skipped, 2 failed, 3 partial. A failed
    /// stage outranks a partial one; the sentence names it.
    #[serde(default)]
    pub status: Option<String>,
    /// `deploy` only: the label on the `at` row that names the version
    /// (default `version`).
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventClass {
    Run,
    Crash,
    Deploy,
}

impl EventClass {
    pub fn as_str(self) -> &'static str {
        match self {
            EventClass::Run => "run",
            EventClass::Crash => "crash",
            EventClass::Deploy => "deploy",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StaleSeverity {
    Page,
    Warn,
    None,
}

/// ids of the rules Curlew adds per service (suffix = service name).
pub const ALIVE_RULE_PREFIX: &str = "curlew.alive.";
pub const RELAY_STALE_RULE_PREFIX: &str = "curlew.relay_stale.";

/// the id of the opt-in built-in host rule that
/// fires per host while any of its systemd units is in state `failed`.
pub const HOST_UNIT_FAILED_RULE: &str = "curlew.host.unit_failed";

/// host-level built-ins. Lives at the top level as
/// `[hosts]` because it keys on every host, not on one service.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
pub struct HostsConfig {
    /// Warn per host while any of its systemd units is failed
    /// (`node_systemd_unit_state{state="failed"}`). Off by default: some
    /// hosts run units that fail on purpose (retries, one-shots).
    pub unit_failed_rule: bool,
}

/// a service's own systemd units, on the service's
/// host (the host label of its rows, as discovery resolves it). Accepted on
/// a `[[services]]` entry as `[services.units]` and on a module as
/// `[service.units]`; read by the `units` MCP tool.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UnitsConfig {
    /// Unit-name globs (a simple `*`), e.g. ["mi-*.service", "mi-*.timer"].
    /// Every unit on the host whose name matches any of them is this
    /// service's.
    pub r#match: Vec<String>,
    /// How often a timer unit should fire, e.g.
    /// `{ "mi-backup.timer" = "24h" }`. A timer last triggered longer ago
    /// than its entry is overdue.
    pub expect: std::collections::BTreeMap<String, Dur>,
    /// the built-in `curlew.units.<service>` warn rule (a matched
    /// unit failed, or an `expect` timer overdue). On unless `false`.
    #[serde(default = "units_alert_default")]
    pub alert: bool,
}

fn units_alert_default() -> bool {
    true
}

/// ids of the per-service units rules (suffix = service name).
pub const UNITS_RULE_PREFIX: &str = "curlew.units.";

/// how late a timer may fire before it is overdue: half its period,
/// at most an hour ("24h" → 25 h, "5m" → 7.5 m).
pub fn timer_grace(expect_secs: i64) -> i64 {
    (expect_secs / 2).min(3_600)
}

/// one unit-name glob as a PromQL regex piece — every char is
/// literal except `*` (any run of characters). Use it inside a backtick
/// string: PromQL rejects `\.` in double quotes.
pub fn unit_glob_regex(glob: &str) -> String {
    glob.split('*')
        .map(|piece| {
            piece
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c.to_string()
                    } else {
                        format!("\\{c}")
                    }
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(".*")
}

/// the unit-name glob — a plain `*` matching any run of characters
/// (no other special); no glob crate.
pub fn unit_glob_match(pattern: &str, name: &str) -> bool {
    let (p, n) = (pattern.as_bytes(), name.as_bytes());
    let (mut pi, mut ni) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while ni < n.len() {
        if pi < p.len() && p[pi] == n[ni] {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// one module file loaded from
/// `modules_dir`, remembered for `doctor`'s report line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadedModule {
    /// The service the module describes (`[module] service`).
    pub service: String,
    /// The file name it was loaded from.
    pub file: String,
    /// the effective id prefix — `prefix` if set, else the
    /// module's `service` — that the module's rule and SLO ids carry.
    pub prefix: String,
    /// 1 when the module carries a `[service]` block, else 0.
    pub services: usize,
    /// The module's `[[slos]]`, appended to the top-level list.
    pub slos: usize,
    /// The module's `[[rules]]`, appended to the alert rules.
    pub rules: usize,
    /// each rule's (id, entity as declared), so doctor can tell which
    /// module a rule line belongs to.
    pub rule_keys: Vec<(String, String)>,
}

impl Config {
    /// add the built-in rules each `[[services]]` entry
    /// implies — `alive = 0` pages, a relay gap notifies at
    /// `stale_severity`. They are ordinary rules from here on (for, ack,
    /// silence, repeat), so there is one alerting path, not two.
    pub fn add_service_rules(&mut self) {
        let mut add = Vec::new();
        for s in &self.services {
            if let Some(alive) = &s.alive {
                add.push(Rule {
                    id: format!("{ALIVE_RULE_PREFIX}{}", s.name),
                    summary: "{{entity}} is down ({{reason}})".into(),
                    description: "its liveness probe reports it is not answering".into(),
                    expr: format!("({alive}) == bool 0"),
                    entity: s.name.clone(),
                    severity: Severity::Page,
                    for_duration: s.alive_for,
                    samples_expr: None,
                    display: None,
                    silence: Default::default(),
                    renotify: None,
                    gap: None,
                    owner: None,
                    unit: None,
                });
            }
            let sev = match s.stale_severity.unwrap_or(StaleSeverity::Warn) {
                StaleSeverity::Page => Some(Severity::Page),
                StaleSeverity::Warn => Some(Severity::Warn),
                StaleSeverity::None => None,
            };
            if let (Some(_), Some(sev)) = (&s.produced_at, sev) {
                // Evaluated by the poller from the produced-at clock, not by
                // a query: `expr` stays empty.
                add.push(Rule {
                    id: format!("{RELAY_STALE_RULE_PREFIX}{}", s.name),
                    summary: "{{entity}}'s telemetry stopped".into(),
                    description: String::new(),
                    expr: String::new(),
                    entity: s.name.clone(),
                    severity: sev,
                    for_duration: Some(Dur::from_secs(0)),
                    samples_expr: None,
                    display: None,
                    silence: Default::default(),
                    renotify: None,
                    gap: None,
                    owner: None,
                    unit: None,
                });
            }
        }
        // a service that declares its units is warned when one of
        // them fails or an expected timer is late (evaluated by the poller
        // from the fleet-wide unit queries, like the host rule).
        for s in &self.services {
            if s.units
                .as_ref()
                .is_some_and(|u| u.alert && !u.r#match.is_empty())
            {
                add.push(Rule {
                    id: format!("{UNITS_RULE_PREFIX}{}", s.name),
                    summary: String::new(),
                    description: String::new(),
                    expr: String::new(),
                    entity: s.name.clone(),
                    severity: Severity::Warn,
                    for_duration: Some(Dur::from_secs(0)),
                    samples_expr: None,
                    display: None,
                    silence: Default::default(),
                    renotify: None,
                    gap: None,
                    // Its service's project's, like a module's rules (16 Dec).
                    owner: Some(s.name.clone()),
                    unit: None,
                });
            }
        }
        // a job that should keep succeeding is warned
        // when it is overdue or its last success was not verified
        // (evaluated by the poller from the job queries, like the units
        // rule).
        for s in &self.services {
            for j in &s.jobs {
                if j.alert {
                    add.push(Rule {
                        id: job_rule_id(&s.name, &j.name),
                        summary: String::new(),
                        description: String::new(),
                        expr: String::new(),
                        entity: s.name.clone(),
                        severity: Severity::Warn,
                        for_duration: Some(Dur::from_secs(0)),
                        samples_expr: None,
                        display: None,
                        silence: Default::default(),
                        renotify: None,
                        gap: None,
                        owner: None,
                        unit: None,
                    });
                }
            }
        }
        // a service with a status report is warned when the report
        // is stale, missing, of a version it does not accept, or says the
        // reporter cannot reach the service.
        // with fact alerts, the report rule fires at the
        // highest of their severities — a page-level fact is not guarded
        // only by a warn when its report goes stale.
        for s in &self.services {
            if let Some(rc) = &s.report {
                let page = rc.alerts.iter().any(|a| a.severity == Severity::Page);
                add.push(Rule {
                    id: format!("{REPORT_RULE_PREFIX}{}", s.name),
                    summary: String::new(),
                    description: String::new(),
                    expr: String::new(),
                    entity: s.name.clone(),
                    severity: if page { Severity::Page } else { Severity::Warn },
                    for_duration: Some(Dur::from_secs(0)),
                    samples_expr: None,
                    display: None,
                    silence: Default::default(),
                    renotify: None,
                    gap: None,
                    owner: None,
                    unit: None,
                });
                for a in &rc.alerts {
                    add.push(Rule {
                        id: fact_rule_id(&s.name, &a.fact),
                        summary: a.summary.clone(),
                        description: a.description.clone(),
                        expr: String::new(),
                        entity: s.name.clone(),
                        severity: a.severity,
                        for_duration: a.for_duration,
                        samples_expr: None,
                        display: None,
                        silence: Default::default(),
                        renotify: None,
                        gap: None,
                        owner: None,
                        unit: None,
                    });
                }
            }
        }
        // the opt-in host rule, expanded over every
        // host. Evaluated by the poller from one fleet-wide query, not an
        // expr — the sentence names the failed units, a scalar cannot.
        if self.hosts.unit_failed_rule {
            add.push(Rule {
                id: HOST_UNIT_FAILED_RULE.into(),
                summary: String::new(),
                description: String::new(),
                expr: String::new(),
                entity: "__host__".into(),
                severity: Severity::Warn,
                for_duration: Some(Dur::from_secs(0)),
                samples_expr: None,
                display: None,
                silence: Default::default(),
                renotify: None,
                gap: None,
                owner: None,
                unit: None,
            });
        }
        // an SLO out of budget is an alert (evaluated by the poller
        // from the run events, like the relay-gap rule — no query).
        for slo in &self.slos {
            add.push(Rule {
                id: format!("{SLO_RULE_PREFIX}{}", slo.id),
                summary: format!(
                    "{{{{entity}}}} is out of its error budget: {}",
                    slo.objective
                ),
                description: String::new(),
                expr: String::new(),
                entity: slo.entity.clone(),
                severity: slo.severity,
                for_duration: Some(Dur::from_secs(0)),
                samples_expr: None,
                unit: None,
                display: None,
                silence: Default::default(),
                renotify: None,
                gap: None,
                owner: None,
            });
        }
        // part 2 (SLO_RATIO §3): a ratio SLO's built-in rule, the
        // same shape as the window SLO's — the poller evaluates it from
        // multiwindow burn rates, not an expr.
        for slo in &self.ratio_slos {
            add.push(Rule {
                id: format!("{SLO_RULE_PREFIX}{}", slo.id),
                summary: String::new(),
                description: String::new(),
                expr: String::new(),
                entity: slo.entity.clone(),
                severity: slo.severity,
                for_duration: Some(Dur::from_secs(0)),
                samples_expr: None,
                unit: None,
                display: None,
                silence: Default::default(),
                renotify: None,
                gap: None,
                owner: None,
            });
        }
        for h in self.backends.logs_store.iter().flat_map(|s| &s.hosts) {
            add.push(Rule {
                id: format!("{LOGS_BEAT_RULE_PREFIX}{h}"),
                summary: String::new(),
                description: String::new(),
                expr: String::new(),
                entity: h.clone(),
                severity: Severity::Warn,
                for_duration: Some(Dur::from_secs(0)),
                samples_expr: None,
                display: None,
                silence: Default::default(),
                renotify: None,
                gap: None,
                owner: None,
                unit: None,
            });
        }
        self.alerts.rules.retain(|r| {
            !r.id.starts_with(ALIVE_RULE_PREFIX)
                && !r.id.starts_with(LOGS_BEAT_RULE_PREFIX)
                && !r.id.starts_with(RELAY_STALE_RULE_PREFIX)
                && !r.id.starts_with(SLO_RULE_PREFIX)
                && r.id != HOST_UNIT_FAILED_RULE
                && !r.id.starts_with(UNITS_RULE_PREFIX)
                && !r.id.starts_with(REPORT_RULE_PREFIX)
                && !r.id.starts_with(FACT_RULE_PREFIX)
                && !r.id.starts_with(JOB_RULE_PREFIX)
        });
        self.alerts.rules.extend(add);
    }

    /// append the rules from `[alerts] rules_dir` (`*.toml`, sorted
    /// by name). A bad file is a load error naming the file.
    pub fn load_rules_dir(&mut self) -> anyhow::Result<()> {
        let Some(dir) = self.alerts.rules_dir.clone() else {
            return Ok(());
        };
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map_err(|e| anyhow::anyhow!("[alerts] rules_dir {}: {e}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "toml"))
            .collect();
        files.sort();
        for f in files {
            let text =
                std::fs::read_to_string(&f).map_err(|e| anyhow::anyhow!("{}: {e}", f.display()))?;
            let parsed: RulesFile =
                toml::from_str(&text).map_err(|e| anyhow::anyhow!("{}: {e}", f.display()))?;
            self.alerts.rules.extend(parsed.rules);
        }
        Ok(())
    }

    /// merge the modules from `modules_dir`
    /// (`*.toml`, sorted by name). A module's `[service]` becomes a
    /// `[[services]]` entry named `[module] service`; its `[[slos]]` and
    /// `[[rules]]` are appended. A bad file is a load error naming the
    /// file, like `rules_dir`.
    pub fn load_modules_dir(&mut self) -> anyhow::Result<()> {
        let Some(dir) = self.modules_dir.clone() else {
            return Ok(());
        };
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map_err(|e| anyhow::anyhow!("modules_dir {}: {e}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "toml"))
            .collect();
        files.sort();
        for f in files {
            let name = f.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            let text = std::fs::read_to_string(&f).map_err(|e| anyhow::anyhow!("{name}: {e}"))?;
            let mut parsed: ModuleFile =
                toml::from_str(&text).map_err(|e| anyhow::anyhow!("{name}: {e}"))?;
            let svc = parsed.module.service.clone();
            if self.modules.iter().any(|m| m.service == svc) {
                anyhow::bail!("{name}: two modules for service {svc:?}");
            }
            if self.services.iter().any(|s| s.name == svc) {
                anyhow::bail!(
                    "{name}: module for service {svc:?} that also has a [[services]] entry — \
                     move it into the module or remove the module"
                );
            }
            // the effective prefix names the module's rule and SLO
            // ids. It is `prefix` if set, else the service's name.
            // Only a declared prefix is checked for its form.
            let prefix = parsed.module.prefix.clone().unwrap_or_else(|| svc.clone());
            if parsed.module.prefix.is_some() && !prefix_valid(&prefix) {
                anyhow::bail!(
                    "{name}: [module] prefix {prefix:?} must be 1-32 of a-z 0-9 - (no dot or underscore)"
                );
            }
            if prefix == "curlew" {
                anyhow::bail!("{name}: prefix {prefix:?} is Curlew's own");
            }
            if let Some(other) = self.modules.iter().find(|m| m.prefix == prefix) {
                anyhow::bail!(
                    "{name}: prefix {prefix:?} is already taken by {}",
                    other.file
                );
            }
            // every rule and SLO id carries the prefix, so a module
            // can't take an id another module or Curlew owns.
            let outside: std::collections::BTreeSet<&str> = parsed
                .rules
                .iter()
                .map(|r| r.id.as_str())
                .chain(parsed.slos.iter().map(|s| s.id.as_str()))
                .chain(parsed.ratio_slos.iter().map(|s| s.id.as_str()))
                .filter(|id| {
                    !id.strip_prefix(prefix.as_str())
                        .is_some_and(|rest| rest.starts_with(['.', '_']))
                })
                .collect();
            if let Some(first) = outside.first() {
                let more = match outside.len() - 1 {
                    0 => String::new(),
                    n => format!(" and {n} more"),
                };
                anyhow::bail!(
                    "{name}: id {first:?}{more} not under prefix {prefix:?} — rename to \
                     {prefix}_… or {prefix}.…, or set [module] prefix"
                );
            }
            // DG round 2: ids and entities end up in ack links and the
            // page's auto-posting form, so none may hold `/ ? # % &`, a control
            // character or an empty dot segment.
            let bad = std::iter::once(svc.as_str())
                .chain(
                    parsed
                        .rules
                        .iter()
                        .flat_map(|r| [r.id.as_str(), r.entity.as_str()]),
                )
                .chain(parsed.slos.iter().map(|s| s.id.as_str()))
                .chain(parsed.ratio_slos.iter().map(|s| s.id.as_str()))
                .find(|id| !id_ok(id));
            if let Some(id) = bad {
                anyhow::bail!(
                    "{name}: {id:?} must be of A-Z a-z 0-9 _ - : @ and dots between them"
                );
            }
            // a module's rules are its own project's; it may opt
            // one out, never name another project.
            for r in &mut parsed.rules {
                match r.owner.as_deref() {
                    None => r.owner = Some(svc.clone()),
                    Some("none") => {}
                    Some(o) => anyhow::bail!(
                        "{name}: rule {:?} owner {o:?}: a module may set only \"none\"; \
                         other owners go in curlew.toml [agents.owners]",
                        r.id
                    ),
                }
            }
            // a rule on a foreign entity says which module it came
            // from, so its line names its owner.
            for r in &mut parsed.rules {
                if r.entity != svc {
                    let from = format!("(rule from the {svc} module)");
                    r.description = if r.description.is_empty() {
                        from
                    } else {
                        format!("{} {from}", r.description)
                    };
                }
            }
            // SLO ids are unique across both kinds, within the
            // module and against what is already loaded.
            let mut seen_ids: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
            let mut ids: Vec<&str> = self
                .slos
                .iter()
                .chain(parsed.slos.iter())
                .map(|s| s.id.as_str())
                .collect();
            ids.extend(
                self.ratio_slos
                    .iter()
                    .chain(parsed.ratio_slos.iter())
                    .map(|s| s.id.as_str()),
            );
            for id in ids {
                if !seen_ids.insert(id) {
                    anyhow::bail!("{name}: slo id {id:?} already defined");
                }
            }
            // A rule is keyed by (id, entity): generated rule files carry one
            // copy of a rule per host under the same id, which is fine.
            // The same (id, entity) twice, here or already loaded, is not.
            let mut seen: std::collections::BTreeSet<(&str, &str)> =
                std::collections::BTreeSet::new();
            for r in &parsed.rules {
                if !seen.insert((r.id.as_str(), r.entity.as_str()))
                    || self
                        .alerts
                        .rules
                        .iter()
                        .any(|x| x.id == r.id && x.entity == r.entity)
                {
                    anyhow::bail!(
                        "{name}: rule id {:?} for entity {:?} already defined",
                        r.id,
                        r.entity
                    );
                }
            }
            let n_services = usize::from(parsed.service.is_some());
            if let Some(ms) = parsed.service {
                if ms.host.is_some() && ms.units.is_none() {
                    anyhow::bail!("{name}: [service] host needs [service.units] (a units-only service, ARCH D17)");
                }
                if let (Some(_), Some(u)) = (&ms.host, &ms.units) {
                    let ok = |g: &String| {
                        !g.is_empty()
                            && g.chars()
                                .all(|c| c.is_ascii_alphanumeric() || "-_.@:*".contains(c))
                    };
                    if u.r#match.is_empty() {
                        anyhow::bail!("{name}: a units-only service needs [service.units] match");
                    }
                    if let Some(g) = u.r#match.iter().find(|g| !ok(g)) {
                        anyhow::bail!(
                            "{name}: [service.units] match {g:?} is not a unit name glob"
                        );
                    }
                }
                self.services.push(ServiceConfig {
                    name: svc.clone(),
                    ingress: ms.ingress,
                    produced_at: ms.produced_at,
                    alive: ms.alive,
                    alive_for: ms.alive_for,
                    stale_severity: ms.stale_severity,
                    events: ms.events,
                    profile: ms.profile,
                    schedule: ms.schedule,
                    units: ms.units,
                    host: ms.host,
                    report: ms.report,
                    known_logs: ms.known_logs,
                    jobs: ms.jobs,
                });
            }
            let n_slos = parsed.slos.len();
            let n_rules = parsed.rules.len();
            let rule_keys = parsed
                .rules
                .iter()
                .map(|r| (r.id.clone(), r.entity.clone()))
                .collect();
            self.slos.extend(parsed.slos);
            self.ratio_slos.extend(parsed.ratio_slos);
            self.alerts.rules.extend(parsed.rules);
            self.modules.push(LoadedModule {
                service: svc,
                file: name.to_string(),
                prefix,
                services: n_services,
                slos: n_slos,
                rules: n_rules,
                rule_keys,
            });
        }
        Ok(())
    }

    /// The produced-at expression for a service, if it has its own clock.
    pub fn produced_at(&self, entity: &str) -> Option<&str> {
        self.services
            .iter()
            .find(|s| s.name == entity)
            .and_then(|s| s.produced_at.as_deref())
    }
}

/// agent-token management. The running service
/// owns the store (systemd DynamicUser) and answers `curlew token` over a
/// Unix socket, mode 0600.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentsConfig {
    /// Where the admin socket lives; unset = `<data_dir>/admin.sock` (for
    /// runs without systemd). a unit with RuntimeDirectory=curlew can set `/run/curlew/admin.sock`.
    pub admin_socket: Option<PathBuf>,
    /// Backend queries per minute a new token may run (default 60).
    pub default_budget_per_min: i64,
    /// Base URL agents use to reach Curlew (e.g. http://web1:8787);
    /// empty = the top-level public_url.
    pub public_url: String,
    /// "rule@entity", rule id, or a module's name -> the project that
    /// owns its alerts ("none" sends nothing). Only curlew.toml sets these.
    pub owners: std::collections::BTreeMap<String, String>,
    /// every TCP route but `/healthz`, `/events/deploy` and
    /// `/mcp` (its own check) needs an agent bearer. Needs `[sign_in]`, where
    /// people come in instead.
    pub require_token: bool,
}

/// `[units] push_tokens = { builder = "<sha256 hex of its token>" }`. A host
/// here pushes its capture records to POST /units/capture; Curlew keeps them in `<data_dir>/unit-capture/<host>/`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UnitPushConfig {
    /// Host name -> the SHA-256 hex of the bearer token it pushes with.
    pub push_tokens: std::collections::BTreeMap<String, String>,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            admin_socket: None,
            default_budget_per_min: 60,
            public_url: String::new(),
            owners: Default::default(),
            require_token: false,
        }
    }
}

impl Config {
    /// where `host`'s capture records are: pushed ones under data_dir, else this host's own folder.
    pub fn capture_dir(&self, host: &str) -> Option<PathBuf> {
        if self.units.push_tokens.contains_key(host) {
            Some(self.data_dir.join("unit-capture").join(host))
        } else {
            self.unit_capture_dir.clone()
        }
    }

    /// Whether any capture records can exist (this host's folder or a pushing host).
    pub fn captures(&self) -> bool {
        self.unit_capture_dir.is_some() || !self.units.push_tokens.is_empty()
    }

    /// who hears this rule's alerts on `entity`: `[agents.owners]` by
    /// "rule@entity", then by rule id, then by the default owner (the
    /// module's name), else the default; curlew.toml's own rules default to
    /// curlew.
    pub fn owner_of<'a>(&'a self, r: &'a Rule, entity: &str) -> &'a str {
        let d = r.owner.as_deref().unwrap_or("curlew");
        let o = &self.agents.owners;
        o.get(&format!("{}@{entity}", r.id))
            .or_else(|| o.get(&r.id))
            .or_else(|| o.get(d))
            .map_or(d, String::as_str)
    }

    pub fn admin_socket(&self) -> PathBuf {
        self.agents
            .admin_socket
            .clone()
            .unwrap_or_else(|| self.data_dir.join("admin.sock"))
    }

    /// the base URL agent-facing hints and MCP tool links use. The
    /// LAN address when `agents.public_url` is set, else the top-level
    /// `public_url` (the tailnet address Pushover deep links keep using);
    /// a trailing '/' is stripped.
    pub fn agent_base_url(&self) -> &str {
        let s = if self.agents.public_url.is_empty() {
            &self.public_url
        } else {
            &self.agents.public_url
        };
        s.trim().trim_end_matches('/')
    }

    /// the base of links a person clicks (MCP results' `link`):
    /// the people door, `[sign_in] url`, when set; else `agent_base_url`.
    pub fn link_base_url(&self) -> &str {
        match &self.sign_in {
            Some(s) => s.url.trim().trim_end_matches('/'),
            None => self.agent_base_url(),
        }
    }
}

/// inbound event transport.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EventsConfig {
    /// Bearer token required by `POST /events/deploy`. Empty disables the
    /// endpoint; the CLI then records to the local JSONL instead.
    pub deploy_token: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8080".into(),
            public_url: String::new(),
            data_dir: PathBuf::from("./data"),
            poll: PollConfig::default(),
            backends: BackendsConfig::default(),
            discovery: DiscoveryConfig::default(),
            alerts: AlertsConfig::default(),
            pushover: PushoverConfig::default(),
            events: EventsConfig::default(),
            notifications: NotificationsConfig::default(),
            services: Vec::new(),
            modules_dir: None,
            unit_capture_dir: None,
            units: UnitPushConfig::default(),
            modules: Vec::new(),
            ui: UiConfig::default(),
            catalog: CatalogConfig::default(),
            slos: Vec::new(),
            ratio_slos: Vec::new(),
            agents: AgentsConfig::default(),
            hosts: HostsConfig::default(),
            sign_in: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PollConfig {
    /// Evaluation pass cadence (default 30s).
    pub cadence: Dur,
    /// Hard cap on PromQL queries issued per evaluation pass.
    pub max_queries_per_pass: usize,
}

impl Default for PollConfig {
    fn default() -> Self {
        Self {
            cadence: Dur::from_secs(30),
            max_queries_per_pass: 64,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BackendsConfig {
    /// Prometheus-compatible metrics API base URL.
    pub metrics: String,
    /// Optional bearer token / basic auth user:pass for the metrics API;
    /// set it with CURLEW_METRICS_AUTH_FILE rather than here.
    pub metrics_auth: Option<String>,
    /// VictoriaLogs / Loki-compatible base URL.
    pub logs: Option<String>,
    /// stores that hold named hosts' lines; a host in none reads `logs`.
    pub logs_store: Vec<LogsStore>,
    /// Tempo-compatible traces base URL.
    pub traces: Option<String>,
}

impl Default for BackendsConfig {
    fn default() -> Self {
        Self {
            metrics: "http://127.0.0.1:9090".into(),
            metrics_auth: None,
            logs: None,
            logs_store: Vec::new(),
            traces: None,
        }
    }
}

/// `[[backends.logs_store]]`. `url` is `http(s)://…` or
/// `unix:/path/to.sock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogsStore {
    pub url: String,
    /// The hosts whose logs this store holds; any other host uses `logs`.
    pub hosts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DiscoveryConfig {
    /// How often to refresh the entity label inventory (default 5m; must
    /// fit within stale_grace/2 — see Config::validate).
    pub refresh: Dur,
    /// Prometheus label that names a service.
    pub service_label: String,
    /// Prometheus label that names the scrape target (instance).
    pub instance_label: String,
    /// Scrape jobs whose instances are hosts (default ["node"]). Anything
    /// else — a Prometheus self-scrape, an IP-addressed target — is not a
    /// host.
    pub host_jobs: Vec<String>,
    /// Grace period before a silent entity is marked stale (default 10m).
    pub stale_grace: Dur,
    /// Days a stale entity stays visible in the main list (default 7).
    pub stale_visible_days: u32,
    /// node_exporter hwmon chips that are the CPU temperature. The
    /// catalog's temperature panel is the max over these chips' sensors.
    /// Default: Raspberry Pi SoC, Intel coretemp and AMD k10temp.
    pub temp_chips: Vec<String>,
    /// the label that names a host on host-job series (e.g. `host`,
    /// set by the scrape config). When set, host entities are named by it
    /// and `{host_match}` renders as `<label>="<host>"`; a Prometheus that
    /// scrapes its own node_exporter as `localhost:9100` then still yields
    /// the right host name. Default: none (instance head).
    pub host_label: Option<String>,
}

pub fn default_temp_chips() -> Vec<String> {
    vec![
        "thermal_thermal_zone0".into(),
        "platform_coretemp_0".into(),
        "pci0000:00_0000:00:18_3".into(),
    ]
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            refresh: Dur::from_secs(5 * 60),
            service_label: "service".into(),
            instance_label: "instance".into(),
            host_jobs: vec!["node".into()],
            stale_grace: Dur::from_secs(10 * 60),
            stale_visible_days: 7,
            temp_chips: default_temp_chips(),
            host_label: None,
        }
    }
}

/// what an ack does to repeat notifications. `suppress`
/// (default) holds repeats until resolve; `continue` re-notifies the acked
/// alert on the repeat interval — whichever the owner prefers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum OnAck {
    #[default]
    Suppress,
    Continue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AlertsConfig {
    /// Default `for_duration` for threshold alerts (default 2m).
    pub default_for: Dur,
    /// Minimum samples in the rate window before an alert may fire.
    pub min_samples: f64,
    /// Re-notify interval for unacked firing alerts (default 4h).
    pub repeat_interval: Dur,
    /// ack repeat semantics (default `suppress`).
    pub on_ack: OnAck,
    /// Backend newest-sample age that raises `curlew_backend_stale` (default 5m).
    pub backend_stale_after: Dur,
    /// Retention for alert_events (default 90d).
    pub event_retention: Dur,
    /// Threshold rules.
    pub rules: Vec<Rule>,
    /// a directory of `*.toml` rule files (`[[rules]]`, the same
    /// schema), merged after `rules` in file-name order. Lets another repo
    /// own its rules without editing curlew.toml.
    pub rules_dir: Option<PathBuf>,
}

/// a module's rule or SLO id, or a rule's entity: no character a URL
/// path or query would read, and no empty dot segment (`..`).
fn id_ok(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-:@".contains(&b))
        && !id.split('.').any(str::is_empty)
}

/// a prefix is 1-32 of a-z 0-9 -, starting with an alphanumeric.
/// No dot (that separates namespaces) and no underscore.
fn prefix_valid(p: &str) -> bool {
    let b = p.as_bytes();
    (1..=32).contains(&b.len())
        && b.iter().enumerate().all(|(i, c)| match c {
            b'-' => i != 0,
            c => c.is_ascii_lowercase() || c.is_ascii_digit(),
        })
}

/// one file in `[alerts] rules_dir`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesFile {
    #[serde(default)]
    rules: Vec<Rule>,
}

/// one file in `modules_dir`. A module is data
/// (TOML plus PromQL), loaded and validated at start, never executed.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModuleFile {
    module: ModuleHead,
    #[serde(default)]
    service: Option<ModuleService>,
    #[serde(default)]
    slos: Vec<SloConfig>,
    #[serde(default)]
    ratio_slos: Vec<RatioSloConfig>,
    #[serde(default)]
    rules: Vec<Rule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModuleHead {
    /// The entity the module describes; it names the merged `[[services]]`
    /// entry.
    service: String,
    /// A free label (e.g. the generator's version); not parsed further.
    #[allow(dead_code)] // read by the status-report version check
    #[serde(default)]
    version: Option<String>,
    /// the id namespace this module's rule and SLO ids carry
    /// (others are refused). Default: the module's `service`.
    #[serde(default)]
    prefix: Option<String>,
}

/// The module's `[service]` block: the same fields as a `[[services]]`
/// entry, minus `name` (the name is `[module] service`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModuleService {
    #[serde(default)]
    ingress: Ingress,
    #[serde(default)]
    produced_at: Option<String>,
    #[serde(default)]
    alive: Option<String>,
    #[serde(default)]
    alive_for: Option<Dur>,
    #[serde(default)]
    stale_severity: Option<StaleSeverity>,
    #[serde(default)]
    events: Vec<EventSource>,
    #[serde(default)]
    profile: Profile,
    #[serde(default)]
    schedule: Option<ScheduleConfig>,
    /// the module's `[service.units]` section — the
    /// same shape as a `[[services]]` entry's.
    #[serde(default)]
    units: Option<UnitsConfig>,
    /// `[service] host`, for a units-only service.
    #[serde(default)]
    host: Option<String>,
    /// the module's `[service.report]` section.
    #[serde(default)]
    report: Option<ReportConfig>,
    /// the module's `[[service.known_logs]]`.
    #[serde(default)]
    known_logs: Vec<KnownLog>,
    /// the module's `[[service.jobs]]`.
    #[serde(default)]
    jobs: Vec<JobConfig>,
}

impl Default for AlertsConfig {
    fn default() -> Self {
        Self {
            default_for: Dur::from_secs(2 * 60),
            min_samples: 20.0,
            repeat_interval: Dur::from_secs(4 * 3600),
            on_ack: OnAck::default(),
            backend_stale_after: Dur::from_secs(5 * 60),
            event_retention: Dur::from_secs(90 * 24 * 3600),
            rules_dir: None,
            rules: Vec::new(),
        }
    }
}

/// A phase-1 threshold rule. `expr` is evaluated as an instant query; the
/// alert is true when the scalar result is non-nil and `> 0` (or matches
/// `condition`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// Stable identifier, e.g. "scorer.http.5xx".
    pub id: String,
    /// Human narration template, e.g. "scorer is returning 5xx errors"
    /// with {{value}} interpolation.
    pub summary: String,
    /// One-line supporting detail template.
    pub description: String,
    /// PromQL instant expression.
    pub expr: String,
    /// Entity this rule keys on (service or host name).
    pub entity: String,
    /// Severity: "page", "warn" or "info" (info is Pushover
    /// priority −1, never repeats, never a primary action).
    pub severity: Severity,
    /// Optional override of the default for_duration.
    #[serde(default, rename = "for")]
    pub for_duration: Option<Dur>,
    /// Optional PromQL that yields the sample count in the rate window, e.g.
    /// `sum(increase(<total>[5m]))`. When present the poller feeds the real
    /// count into the low-traffic guard; when absent the guard is skipped
    /// (the guard is explicit, not faked).
    #[serde(default)]
    pub samples_expr: Option<String>,
    /// Display unit for {{value}} in summary/description, e.g. "°C", "s",
    /// "%" (unit-aware formatting).
    #[serde(default)]
    pub unit: Option<String>,
    /// PromQL (`{entity}`-templated) for the quantity a
    /// person cares about — the temperature, not `temp − 68`. It fills
    /// `{{value}}` and the card; the rule's `expr` still decides. Without
    /// it the sentence shows the rule's own value, and doctor warns.
    #[serde(default)]
    pub display: Option<String>,
    /// `never` refuses silences for this rule (the web form, and any
    /// wildcard silence is ignored at evaluation) and keeps an ack from
    /// holding repeats: for a tripwire that must always page.
    #[serde(default)]
    pub silence: SilencePolicy,
    /// `on_display_change` sends a fresh push when the `display`
    /// value changes while the alert is firing or acked (a second deploy
    /// inside the first one's alert). Off by default. Use it only with a
    /// count or step display: a continuous one pages on every change.
    /// `{ on_label_change = "<label>" }` pages again when the deciding
    /// row's `<label>` changes while firing or acked (one page per date);
    /// the sentences must name `{{<label>}}`.
    #[serde(default)]
    pub renotify: Option<Renotify>,
    /// `hold` says an empty result is expected at times (the input
    /// is written only by some runs), so doctor warns instead of failing.
    /// The poller holds through an empty result either way.
    #[serde(default)]
    pub gap: Option<GapPolicy>,
    /// The project told of this rule's alerts by `curlew relay`. A
    /// module's rules default to the module; a module may set only "none".
    #[serde(default)]
    pub owner: Option<String>,
}

/// how doctor treats a rule's empty result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GapPolicy {
    Hold,
}

/// extra notifications a rule opts into.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Renotify {
    OnDisplayChange,
    OnLabelChange(String),
}

/// whether a rule's alerts may be silenced. `allow` is the default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SilencePolicy {
    #[default]
    Allow,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Page,
    Warn,
    /// informational — silent Pushover priority,
    /// optionally its own Pushover application, never repeated, never a
    /// primary action, never changes entity status; the only severity a
    /// route's quiet window applies to.
    Info,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Page => "page",
            Severity::Warn => "warn",
            Severity::Info => "info",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PushoverConfig {
    /// Pushover app token. Empty disables Pushover delivery.
    pub app_token: String,
    /// Pushover user keys every message goes to (`CURLEW_PUSHOVER_USERS_FILE` holds them comma-separated).
    pub users: Vec<String>,
    /// Pushover device for "page" severity.
    pub device: String,
    /// Pushover priority for `page` severity.
    pub page_priority: i32,
    /// API endpoint (tests point this at a local recorder).
    pub api_url: String,
    /// a second Pushover application for `info` severity (its own
    /// sound/quiet settings on the phone). Empty = use `app_token`.
    pub info_app_token: String,
}

impl Default for PushoverConfig {
    fn default() -> Self {
        Self {
            app_token: String::new(),
            users: Vec::new(),
            device: "all".into(),
            page_priority: 0,
            api_url: "https://api.pushover.net/1/messages.json".into(),
            info_app_token: String::new(),
        }
    }
}

/// delivery channels beyond Pushover and their routing.
/// Pushover is the primary channel; webhook/slack/email are opt-in. The
/// route is the exact rule id, else the exact entity name, else the
/// default list. A configured webhook also serves as the fallback when a
/// Pushover delivery fails.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotificationsConfig {
    /// Channels for anything no route matches. Default: pushover only.
    pub default_channels: Vec<String>,
    pub webhook: Option<WebhookConfig>,
    pub slack: Option<SlackConfig>,
    pub email: Option<EmailConfig>,
    /// Route key: exact rule id, else exact entity name, else
    /// `severity:<page|warn|info>`.
    pub routes: std::collections::BTreeMap<String, RouteConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteConfig {
    /// Channels the route sends to: `pushover`, `webhook`, `slack`, `email`.
    pub channels: Vec<String>,
    /// `info` notifications on this route that fall inside the
    /// window are queued until the window ends — never dropped. Pages and
    /// warnings ignore it (ARCH §4.2).
    #[serde(default)]
    pub quiet: Option<QuietWindow>,
}

/// A daily local-time window, e.g. 23:00–07:00 Europe/London. `from` > `to`
/// wraps midnight.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuietWindow {
    /// Local "HH:MM" the window starts.
    pub from: String,
    /// Local "HH:MM" it ends.
    pub to: String,
    /// IANA zone name; DST is honoured.
    pub tz: String,
}

impl QuietWindow {
    fn parts(&self) -> anyhow::Result<(chrono::NaiveTime, chrono::NaiveTime, chrono_tz::Tz)> {
        let t = |v: &str| {
            chrono::NaiveTime::parse_from_str(v, "%H:%M")
                .map_err(|e| anyhow::anyhow!("quiet time {v:?} is not HH:MM: {e}"))
        };
        let tz: chrono_tz::Tz = self
            .tz
            .parse()
            .map_err(|e| anyhow::anyhow!("quiet tz {:?}: {e}", self.tz))?;
        Ok((t(&self.from)?, t(&self.to)?, tz))
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        let (f, t, _) = self.parts()?;
        if f == t {
            anyhow::bail!("quiet window {}–{} is empty", self.from, self.to);
        }
        Ok(())
    }

    /// When `now` (unix seconds) is inside the window, the unix time the
    /// window ends; else None.
    pub fn end_if_inside(&self, now: i64) -> Option<i64> {
        use chrono::TimeZone;
        let (from, to, tz) = self.parts().ok()?;
        let local = tz.timestamp_opt(now, 0).single()?;
        let tod = local.time();
        let inside = if from < to {
            tod >= from && tod < to
        } else {
            tod >= from || tod < to
        };
        if !inside {
            return None;
        }
        // The next local `to` after now (today or tomorrow).
        let mut day = local.date_naive();
        if tod >= to {
            day = day.succ_opt()?;
        }
        let end = tz.from_local_datetime(&day.and_time(to)).earliest()?;
        Some(end.timestamp())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
pub struct WebhookConfig {
    /// POST target; receives a JSON document describing the event.
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
pub struct SlackConfig {
    /// Incoming-webhook URL (the channel is fixed by the hook itself).
    pub webhook_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EmailConfig {
    /// MTA argv, default `["sendmail", "-t", "-i"]`: `-t` reads the
    /// recipients from the headers. The message is piped on stdin as
    /// RFC-822 headers plus a plain-text body. No shell is involved.
    pub command: Vec<String>,
    /// The `From:` header.
    pub from: String,
    /// The `To:` header.
    pub to: String,
}

impl Default for EmailConfig {
    fn default() -> Self {
        Self {
            command: vec!["sendmail".into(), "-t".into(), "-i".into()],
            from: String::new(),
            to: String::new(),
        }
    }
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            default_channels: vec!["pushover".to_string()],
            webhook: None,
            slack: None,
            email: None,
            routes: std::collections::BTreeMap::new(),
        }
    }
}

/// a secret from the environment: the value of `name`, else the
/// file named by `name_FILE` (readable only by Curlew's user, or a systemd
/// credential). One trailing "\n" (or "\r\n") is stripped; nothing else is
/// trimmed, and a value of more than one line is refused. An error names the
/// variable and the path, never the value.
pub fn env_secret(
    name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> anyhow::Result<Option<String>> {
    let file_var = format!("{name}_FILE");
    match (env(name), env(&file_var)) {
        (Some(_), Some(_)) => anyhow::bail!("{name} and {file_var} are both set; keep one"),
        (Some(value), None) => Ok(Some(value)),
        (None, Some(path)) => {
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {name} from {path}"))?;
            let value = raw
                .strip_suffix('\n')
                .map(|s| s.strip_suffix('\r').unwrap_or(s))
                .unwrap_or(&raw);
            if value.is_empty() {
                anyhow::bail!("{name}: value in {path} is empty");
            }
            if value.contains(['\n', '\r']) {
                anyhow::bail!("{name}: value in {path} spans more than one line");
            }
            Ok(Some(value.to_string()))
        }
        (None, None) => Ok(None),
    }
}

impl Config {
    #[allow(dead_code)] // the binary calls load_with; the tests call load
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        Self::load_with(path, None)
    }

    /// `load`, with `modules_dir` overridden (doctor `--modules-dir`).
    /// Modules are merged and validated during the load, so the override
    /// can't be applied afterwards.
    pub fn load_with(
        path: &std::path::Path,
        modules_dir: Option<&std::path::Path>,
    ) -> anyhow::Result<Self> {
        Self::load_env(path, modules_dir, &|k: &str| std::env::var(k).ok())
    }

    /// `load_with`, with the environment lookup injected so tests
    /// set no process variable.
    pub fn load_env(
        path: &std::path::Path,
        modules_dir: Option<&std::path::Path>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> anyhow::Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut cfg: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if let Some(d) = modules_dir {
            cfg.modules_dir = Some(d.to_path_buf());
        }
        // Env overrides for the common knobs.
        if let Some(v) = env("CURLEW_BIND") {
            cfg.bind = v;
        }
        if let Some(v) = env("CURLEW_PUBLIC_URL") {
            cfg.public_url = v;
        }
        if let Some(v) = env("CURLEW_DATA_DIR") {
            cfg.data_dir = v.into();
        }
        if let Some(v) = env("CURLEW_METRICS_URL") {
            cfg.backends.metrics = v;
        }
        // each secret may come from the plain env var or from
        // a file named by <NAME>_FILE.
        // the newest secret has no plain-variable past to keep.
        if env("CURLEW_METRICS_AUTH").is_some() {
            anyhow::bail!(
                "CURLEW_METRICS_AUTH is not read; unset it and use CURLEW_METRICS_AUTH_FILE"
            );
        }
        if let Some(v) = env_secret("CURLEW_METRICS_AUTH", env)? {
            cfg.backends.metrics_auth = Some(v);
        }
        if let Some(v) = env_secret("CURLEW_DEPLOY_TOKEN", env)? {
            cfg.events.deploy_token = v;
        }
        if let Some(v) = env_secret("CURLEW_PUSHOVER_INFO_APP_TOKEN", env)? {
            cfg.pushover.info_app_token = v;
        }
        if let Some(v) = env_secret("CURLEW_PUSHOVER_APP_TOKEN", env)? {
            cfg.pushover.app_token = v;
        }
        if let Some(v) = env_secret("CURLEW_PUSHOVER_USERS", env)? {
            cfg.pushover.users = v
                .split(',')
                .map(|s| -> String { s.trim().into() })
                .filter(|s| !s.is_empty())
                .collect();
        }
        cfg.load_rules_dir()?;
        cfg.load_modules_dir()?;
        cfg.validate()?;
        cfg.add_service_rules();
        Ok(cfg)
    }

    /// the services whose units raise the built-in units rule.
    pub fn units_alerting(&self) -> impl Iterator<Item = (&ServiceConfig, &UnitsConfig)> {
        self.services.iter().filter_map(|s| {
            s.units
                .as_ref()
                .filter(|u| u.alert && !u.r#match.is_empty())
                .map(|u| (s, u))
        })
    }

    /// whether a pass runs the fleet-wide failed-unit query.
    pub fn needs_failed_units(&self) -> bool {
        self.hosts.unit_failed_rule || self.units_alerting().next().is_some()
    }

    /// the PromQL regex over every expected timer of an alerting
    /// service, or `None` when no pass needs the trigger query.
    pub fn expected_timers_regex(&self) -> Option<String> {
        let names: std::collections::BTreeSet<&String> = self
            .units_alerting()
            .flat_map(|(_, u)| u.expect.keys())
            .collect();
        (!names.is_empty()).then(|| {
            names
                .into_iter()
                .map(|n| unit_glob_regex(n))
                .collect::<Vec<_>>()
                .join("|")
        })
    }

    /// Invariant the stale machinery relies on: last_seen advances
    /// only on discovery refresh, so a healthy entity must never look stale
    /// between refreshes — refresh must fit well inside the grace period.
    fn validate(&self) -> anyhow::Result<()> {
        self.ui.tz()?;
        if self
            .ui
            .theme_dir
            .as_deref()
            .is_some_and(|p| !p.is_absolute())
        {
            anyhow::bail!("[ui] theme_dir must be an absolute path");
        }
        if self
            .ui
            .theme_fallback
            .as_deref()
            .is_some_and(|p| !p.is_absolute())
        {
            anyhow::bail!("[ui] theme_fallback must be an absolute path");
        }
        let n = &self.ui.theme_names;
        if let Some(bad) = [&n.css, &n.before_paint, &n.js]
            .into_iter()
            .find(|p| !is_inside(p))
        {
            anyhow::bail!("[ui] theme_names: {bad:?} is not a path inside the kit's folder");
        }
        if let Some(p) = &self.ui.apps {
            std::fs::File::open(p)
                .map_err(|e| anyhow::anyhow!("[ui] apps {}: {e}", p.display()))?;
        }
        if let Some(s) = &self.sign_in {
            if !s.socket.is_absolute() || s.user.is_empty() || s.url.is_empty() {
                anyhow::bail!("[sign_in] needs an absolute socket path, a user and a url");
            }
        } else if self.agents.require_token {
            // S1: without the people door, a token on every route locks people out.
            anyhow::bail!("[agents] require_token needs [sign_in]");
        }
        // the host names a folder, so it is a plain name, and never this host's own.
        let me = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
        for (host, hash) in &self.units.push_tokens {
            let name_ok = (1..=63).contains(&host.len())
                && host
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
            if !name_ok || host == me.trim() {
                anyhow::bail!(
                    "[units] push_tokens: {host:?} must be another host's name (a-z, 0-9, -)"
                );
            }
            if hash.len() != 64
                || !hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                anyhow::bail!(
                    "[units] push_tokens.{host} must be the token's sha256, 64 lowercase hex"
                );
            }
        }
        let mut seen = std::collections::HashSet::new();
        for st in &self.backends.logs_store {
            let ok = st.url.starts_with("http://")
                || st.url.starts_with("https://")
                || st
                    .url
                    .strip_prefix("unix:")
                    .is_some_and(|p| p.starts_with('/'));
            if !ok || st.hosts.is_empty() {
                anyhow::bail!(
                    "[[backends.logs_store]] {:?}: needs an http(s):// or unix:/ url and at least one host",
                    st.url
                );
            }
            if let Some(h) = st.hosts.iter().find(|h| !seen.insert(h.as_str())) {
                anyhow::bail!("[[backends.logs_store]]: host {h:?} is in two stores");
            }
        }
        for slo in &self.slos {
            chrono::NaiveTime::parse_from_str(&slo.deadline, "%H:%M").map_err(|e| {
                anyhow::anyhow!(
                    "[[slos]] {:?}: deadline {:?} is not HH:MM: {e}",
                    slo.id,
                    slo.deadline
                )
            })?;
            slo.tz
                .parse::<chrono_tz::Tz>()
                .map_err(|e| anyhow::anyhow!("[[slos]] {:?}: tz {:?}: {e}", slo.id, slo.tz))?;
            if !matches!(slo.days.as_str(), "weekdays" | "all") {
                anyhow::bail!("[[slos]] {:?}: days must be weekdays or all", slo.id);
            }
            // a report verdict needs the service's [report].
            if slo.verdict.is_some()
                && !self
                    .services
                    .iter()
                    .any(|s| s.name == slo.entity && s.report.is_some())
            {
                anyhow::bail!(
                    "[[slos]] {:?}: verdict from = \"report\" needs a [report] section on service {:?}",
                    slo.id,
                    slo.entity
                );
            }
        }
        // the ratio SLOs' fields, wherever declared.
        for s in &self.ratio_slos {
            if !(s.target > 0.0 && s.target < 1.0) {
                anyhow::bail!(
                    "[[ratio_slos]] {:?}: target must be strictly between 0 and 1",
                    s.id
                );
            }
            if s.window_days < 1 {
                anyhow::bail!("[[ratio_slos]] {:?}: window_days must be at least 1", s.id);
            }
            if !s.errors.contains("{window}") {
                anyhow::bail!("[[ratio_slos]] {:?}: errors must contain {{window}}", s.id);
            }
            if !s.total.contains("{window}") {
                anyhow::bail!("[[ratio_slos]] {:?}: total must contain {{window}}", s.id);
            }
        }
        for s in &self.services {
            if s.ingress == Ingress::Relay && s.produced_at.is_none() {
                anyhow::bail!(
                    "[[services]] {:?}: ingress = \"relay\" needs produced_at — scrape time says nothing \
                     about when a relayed file was written (ARCH D12)",
                    s.name
                );
            }
            // a module may only accept contract
            // versions this Curlew reads; anything else is a load error.
            if let Some(r) = &s.report {
                if r.r#match.trim().is_empty() {
                    anyhow::bail!("[[services]] {:?}: [report] match is empty", s.name);
                }
                if r.contract.is_empty() {
                    anyhow::bail!(
                        "[[services]] {:?}: [report] contract lists no version",
                        s.name
                    );
                }
                for v in &r.contract {
                    if !REPORT_CONTRACTS.contains(&v.as_str()) {
                        anyhow::bail!(
                            "[[services]] {:?}: [report] contract {v:?} is not one this Curlew reads ({})",
                            s.name,
                            REPORT_CONTRACTS.join(", ")
                        );
                    }
                }
                if self.backends.logs.is_none() {
                    anyhow::bail!("[[services]] {:?}: [report] needs [backends] logs", s.name);
                }
                // each fact alert names a fact once, with a `when`
                // this Curlew can read.
                let mut seen = std::collections::HashSet::new();
                for a in &r.alerts {
                    // No '.': the rule id curlew.fact.<svc>.<fact> must name one
                    // (service, fact) pair.
                    if a.fact.trim().is_empty()
                        || a.fact.contains(char::is_whitespace)
                        || a.fact.contains('.')
                    {
                        anyhow::bail!("[[services]] {:?}: a report alert needs a top-level fact name without spaces or '.' ({:?})", s.name, a.fact);
                    }
                    if !seen.insert(a.fact.as_str()) {
                        anyhow::bail!(
                            "[[services]] {:?}: report alert on {:?} is declared twice",
                            s.name,
                            a.fact
                        );
                    }
                    if FactWhen::parse(&a.when).is_none() {
                        anyhow::bail!(
                            "[[services]] {:?}: report alert on {:?}: when {:?} is not true, false or a comparison like \"> 0\"",
                            s.name, a.fact, a.when
                        );
                    }
                }
            }
            if let Some(k) = s.known_logs.iter().find(|k| k.r#match.trim().is_empty()) {
                anyhow::bail!(
                    "[[services]] {:?}: a known_logs entry has an empty match (reason {:?})",
                    s.name,
                    k.reason
                );
            }
            // a job needs a name to be named in its
            // sentence and a last_success to be watched.
            let mut job_names: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
            for j in &s.jobs {
                if j.name.trim().is_empty() {
                    anyhow::bail!("[[services]] {:?}: a job has an empty name", s.name);
                }
                if !job_names.insert(&j.name) {
                    anyhow::bail!(
                        "[[services]] {:?}: job {:?} is declared twice",
                        s.name,
                        j.name
                    );
                }
                if j.last_success.trim().is_empty() {
                    anyhow::bail!(
                        "[[services]] {:?}: job {:?} has an empty last_success",
                        s.name,
                        j.name
                    );
                }
            }
        }
        for (key, route) in &self.notifications.routes {
            if let Some(q) = &route.quiet {
                q.validate()
                    .map_err(|e| anyhow::anyhow!("[notifications.routes.{key:?}] {e}"))?;
            }
            if let Some(sev) = key.strip_prefix("severity:") {
                if !matches!(sev, "page" | "warn" | "info") {
                    anyhow::bail!(
                        "[notifications.routes.{key:?}]: severity must be page, warn or info"
                    );
                }
            }
        }
        if self.discovery.stale_grace.secs() < 2 * self.discovery.refresh.secs() {
            anyhow::bail!(
                "[discovery] stale_grace ({}s) must be at least 2x refresh ({}s): \
                 last_seen only advances on discovery refresh",
                self.discovery.stale_grace.secs(),
                self.discovery.refresh.secs()
            );
        }
        Ok(())
    }
}
