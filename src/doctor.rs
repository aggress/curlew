//! `curlew doctor` — the deploy pre-check. Runs standalone against
//! the metrics backend: no SQLite, no server. Report is a list of ok / warn /
//! fail lines; any fail makes the command exit 1.

use crate::config::Config;
use crate::discover::{instance_head, resolve_hostname};
use crate::prom::PromClient;

/// a line's level. `Ignored` is a FAIL that belongs to another module
/// under `--only-module`: shown, never counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Fail,
    Ignored,
}

impl Level {
    fn word(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Fail => "FAIL",
            Level::Ignored => "ignored",
        }
    }
}

/// one report line with its key (what it is about) and, once
/// attributed, the module it belongs to.
#[derive(Debug, Clone)]
pub struct Item {
    pub level: Level,
    pub text: String,
    pub key: String,
    pub module: Option<String>,
    /// a FAIL about the fleet's data (identity, coverage, freshness), not Curlew's config or release.
    pub data: bool,
}

pub struct Report {
    lines: Vec<String>,
    items: Vec<Item>,
}

impl Report {
    pub fn new() -> Self {
        Self {
            lines: Vec::new(),
            items: Vec::new(),
        }
    }

    fn push(&mut self, level: Level, msg: &str) {
        self.lines.push(format!("  {}: {msg}", level.word()));
        self.items.push(Item {
            level,
            text: msg.to_string(),
            key: key_of(msg),
            module: None,
            data: false,
        });
    }

    pub fn pass(&mut self, msg: &str) {
        self.push(Level::Ok, msg);
    }

    pub fn warn(&mut self, msg: &str) {
        self.push(Level::Warn, msg);
    }

    pub fn fail(&mut self, msg: &str) {
        self.push(Level::Fail, msg);
    }

    /// a FAIL about the fleet's data rather than Curlew's config: it counts, except under `--preflight`.
    pub fn fail_data(&mut self, msg: &str) {
        self.push(Level::Fail, msg);
        if let Some(i) = self.items.last_mut() {
            i.data = true;
        }
    }

    pub fn render(&self) -> String {
        let mut s = String::new();
        for l in &self.lines {
            s.push_str(l);
            s.push('\n');
        }
        s
    }

    /// the raw report lines for the MCP `doctor` tool.
    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn ok(&self) -> bool {
        !self.items.iter().any(|i| i.level == Level::Fail)
    }

    /// `--json`: `ok` and every line with its level, key, module and text.
    pub fn to_json(&self) -> serde_json::Value {
        let lines: Vec<serde_json::Value> = self
            .items()
            .iter()
            .map(|i| {
                let mut o =
                    serde_json::json!({ "level": i.level.word(), "key": i.key, "text": i.text });
                if let Some(m) = &i.module {
                    o["module"] = serde_json::json!(m);
                }
                o
            })
            .collect();
        serde_json::json!({ "ok": self.ok(), "lines": lines })
    }

    /// `--only-module`: a FAIL that belongs to a different module is
    /// shown as `ignored`; every other FAIL, unattributed ones included,
    /// still counts.
    /// `--preflight`: a deploy gates on what the release can break, so a data FAIL is shown as
    /// `ignored` with the reason; config, rule, budget and backend-reach FAILs still count.
    fn ignore_data(&mut self) {
        for (i, line) in self.items.iter_mut().zip(self.lines.iter_mut()) {
            if i.level == Level::Fail && i.data {
                i.level = Level::Ignored;
                *line = format!(
                    "  {}: {} (preflight: the fleet's data, not the release)",
                    i.level.word(),
                    i.text
                );
            }
        }
    }

    fn ignore_other_modules(&mut self, only: &str) {
        for (i, line) in self.items.iter_mut().zip(self.lines.iter_mut()) {
            if i.level == Level::Fail && i.module.as_deref().is_some_and(|m| m != only) {
                i.level = Level::Ignored;
                *line = format!("  {}: {}", i.level.word(), i.text);
            }
        }
    }
}

/// the key of a report line, from the subject every check writes
/// first (`rule <id> on <entity>:`, `service <name>:`, …).
fn key_of(text: &str) -> String {
    let head = text.split(':').next().unwrap_or("");
    if head
        .strip_prefix("rule ")
        .is_some_and(|r| r.contains(" on "))
    {
        return head.to_string();
    }
    if head
        .strip_prefix("service ")
        .is_some_and(|n| !n.contains(' ') && n != "services")
    {
        return head.to_string();
    }
    if head
        .strip_prefix("status report ")
        .is_some_and(|n| !n.is_empty() && !n.contains(' '))
    {
        return head.to_string();
    }
    if let Some(rest) = text.strip_prefix("logs identity: ") {
        return format!(
            "logs identity {}",
            rest.split_whitespace().next().unwrap_or("")
        );
    }
    if text.starts_with("query budget too small") {
        return "query budget too small".into();
    }
    if text.starts_with("metrics backend")
        || text.starts_with("no fresh samples")
        || text.starts_with("sample age probe failed")
        || text.starts_with("series(")
    {
        return "backend metrics".into();
    }
    if text.starts_with("logs backend") {
        return "backend logs".into();
    }
    if text.starts_with("status reports: http client") {
        return "backend reports".into();
    }
    "other".into()
}

/// a `<NAME>_FILE` secret that others can read or write. Only a
/// doctor sharing the service's environment (the MCP tool) sees these
/// variables. Never prints a value.
pub fn secret_file_check(report: &mut Report) {
    use std::os::unix::fs::PermissionsExt;
    for name in [
        "CURLEW_METRICS_AUTH",
        "CURLEW_DEPLOY_TOKEN",
        "CURLEW_PUSHOVER_INFO_APP_TOKEN",
        "CURLEW_PUSHOVER_APP_TOKEN",
        "CURLEW_PUSHOVER_USERS",
    ] {
        let file_var = format!("{name}_FILE");
        let Ok(path) = std::env::var(&file_var) else {
            continue;
        };
        if let Ok(meta) = std::fs::metadata(&path) {
            let mode = meta.permissions().mode() & 0o7777;
            if mode & 0o006 != 0 {
                report.warn(&format!(
                    "{file_var} points at {path}, which others can read or write (mode {mode:o}); chmod o-rw"
                ));
            }
        }
    }
}

/// doctor's options beyond the config.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Judge one module: FAILs that belong to another module are ignored.
    pub only_module: Option<String>,
    /// data FAILs don't count (the deploy preflight).
    pub preflight: bool,
}

impl Default for Report {
    fn default() -> Self {
        Self::new()
    }
}

/// one ratio SLO query's finite sample count (0 no sample, 1 the
/// one-sample contract, >1 several) or the query error.
async fn ratio_slo_query(prom: &PromClient, expr: &str, end: f64) -> Result<usize, String> {
    match prom.query(expr, end).await {
        Ok(rows) => Ok(rows.iter().filter(|(_, v)| v.is_some()).count()),
        Err(e) => Err(e.to_string()),
    }
}

/// the queries poller::pass() makes before any panel, for the
/// discovered `services`: the freshness probe (always), the host change
/// check's three fleet-wide instant queries (when hosts are
/// discovered) plus, per declared service, its produced-at clock, each event
/// series and — for a scheduled service — each schedule series. Mirrors
/// pass(), so the estimate and the spend stay in step.
fn fixed_queries(cfg: &Config, services: &[String]) -> usize {
    let mut n = 1; // freshness probe, always first
    n += 3; // node_uname_info, node_boot_time_seconds, node_reboot_required
    if cfg.needs_failed_units() {
        n += 1; // the fleet-wide failed-unit query
    }
    if cfg.expected_timers_regex().is_some() {
        n += 1; // the expected timers' last triggers
    }
    for s in &cfg.services {
        if !services.contains(&s.name) {
            continue; // not discovered: pass() never queries it
        }
        if s.produced_at.is_some() {
            n += 1; // produced-at clock
        }
        n += s.events.len(); // one per declared event series
                             // last_success plus each declared optional
                             // expression, per job.
        n += s
            .jobs
            .iter()
            .map(|j| {
                1 + usize::from(j.bytes.is_some())
                    + usize::from(j.items.is_some())
                    + usize::from(j.verified.is_some())
            })
            .sum::<usize>();
        if s.profile == crate::config::Profile::Scheduled {
            if let Some(sc) = s.schedule.as_ref() {
                // last_run plus each declared optional series
                n += 1
                    + usize::from(sc.duration.is_some())
                    + usize::from(sc.next_run.is_some())
                    + usize::from(sc.armed.is_some())
                    + usize::from(sc.stages.is_some())
                    + usize::from(sc.sources.is_some());
            }
        }
    }
    n
}

/// "1 service" / "2 slos" — the module line's counts.
fn count(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

fn ingress_word(i: crate::config::Ingress) -> &'static str {
    match i {
        crate::config::Ingress::Scrape => "scrape",
        crate::config::Ingress::Relay => "relay",
        crate::config::Ingress::Push => "push",
    }
}

/// Run the pre-check. Fails hard only on backend unreachable or the sample-
/// age probe erroring; empty service sets and missing catalog data are
/// warnings (a fresh deployment may legitimately have gaps until the catalog
/// pins the real collector output).
/// BTF on the host doctor runs on (local only). /sys/kernel/btf/vmlinux
/// is what eBPF tooling such as OBI needs; its absence degrades observability
/// options but never the metrics pipeline, so this is a pass/warn, never a fail.
/// one value of VictoriaLogs' /select/logsql/field_values.
#[derive(serde::Deserialize)]
struct LogFieldValues {
    values: Vec<LogFieldHit>,
}

#[derive(serde::Deserialize)]
struct LogFieldHit {
    value: String,
    #[serde(default)]
    hits: u64,
}

/// The owner of a discovered service, bare: "=web1" (host label) or an
/// instance like "web1:9100" -> "web1".
fn bare_host(owner: &str) -> &str {
    owner
        .strip_prefix('=')
        .unwrap_or(owner)
        .split(':')
        .next()
        .unwrap_or("")
}

/// The service may have group access to a log socket that this account lacks.
const LOGS_DENIED: &str = "permission denied";

/// whether a request failed because the OS refused this account (EACCES on a unix socket)
fn denied(e: &reqwest::Error) -> bool {
    let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(e);
    while let Some(s) = src {
        if s.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::PermissionDenied)
        {
            return true;
        }
        src = s.source();
    }
    false
}

/// One field_values call; every failure is a string (LOGS_DENIED for a refused account), never a panic.
async fn logs_field_values(
    client: &reqwest::Client,
    logs_url: &str,
    query: &str,
    field: &str,
    start: i64,
    end: i64,
) -> Result<Vec<LogFieldHit>, String> {
    let start = start.to_string();
    let end = end.to_string();
    let resp = client
        .get(format!("{logs_url}/select/logsql/field_values"))
        .query(&[
            ("query", query),
            ("field", field),
            ("start", start.as_str()),
            ("end", end.as_str()),
        ])
        .send()
        .await
        .map_err(|e| {
            if denied(&e) {
                LOGS_DENIED.to_string()
            } else {
                e.to_string()
            }
        })?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {} from {logs_url}", resp.status()));
    }
    let body: LogFieldValues = resp.json().await.map_err(|e| e.to_string())?;
    Ok(body.values)
}

/// the identity contract for logs. Every Prometheus
/// service must log under the same name, on the host its metrics name, and a
/// log source without metrics is a name mismatch, not a gap.
/// one line per service with a `[report]`: its newest status report
/// over 24 h. None found is a warn (the service may not emit it yet); a
/// contract version the module does not accept is a FAIL (contract §5); a
/// stale report is a warn. A fact alert whose fact is missing from
/// the newest report, or of another type, is a FAIL.
async fn report_checks(report: &mut Report, cfg: &Config, url: &str, now: i64) {
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            report.fail(&format!("status reports: http client: {e}"));
            return;
        }
    };
    for s in &cfg.services {
        let Some(rc) = &s.report else { continue };
        let who = format!("status report {}", s.name);
        match crate::report::fetch_newest(&client, url, &rc.r#match, (now - 86_400) * 1000, (now + 60) * 1000).await {
            Err(e) => report.fail(&format!("{who}: logs query failed: {e}")),
            Ok(None) => report.warn(&format!(
                "{who}: no line matching [report] match in 24 h — not emitting yet, or the match is wrong"
            )),
            Ok(Some((r, t))) => {
                let generated = if r.generated_at > 0 { r.generated_at } else { t };
                let age = (now - generated).max(0);
                if !rc.contract.contains(&r.curlew) {
                    report.fail_data(&format!(
                        "{who}: reports {} but the module accepts {}",
                        r.curlew,
                        rc.contract.join(", ")
                    ));
                } else if !r.service.is_empty() && r.service != s.name {
                    report.fail_data(&format!("{who}: the line names service {:?}", r.service));
                } else if age > rc.max_age.secs() {
                    report.warn(&format!("{who}: {}, newest is {age} s old (max_age {} s)", r.curlew, rc.max_age.secs()));
                } else {
                    let run = r.run.as_ref().map(|x| format!(", last run {}", x.label)).unwrap_or_default();
                    report.pass(&format!("{who}: {}, {age} s old{run}", r.curlew));
                }
                // each fact alert's fact must be in the report,
                // with the type its `when` reads — else the rule can never fire.
                for a in &rc.alerts {
                    let Some(when) = crate::config::FactWhen::parse(&a.when) else { continue };
                    match r.facts.as_ref().and_then(|f| f.get(&a.fact)) {
                        None => report.fail_data(&format!("{who}: alert fact {:?} is not in the newest report", a.fact)),
                        Some(v) if when.test(v).is_none() => report.fail_data(&format!(
                            "{who}: alert fact {:?} is {v}, but `when = {:?}` reads {}",
                            a.fact,
                            a.when,
                            when.kind()
                        )),
                        Some(v) => report.pass(&format!("{who}: alert fact {} = {v} (alerts when {})", a.fact, a.when)),
                    }
                }
            }
        }
    }
}

pub async fn logs_identity(
    report: &mut Report,
    stores: &crate::logs::Stores,
    services: &[(String, Option<String>)],
    start: i64,
    end: i64,
) {
    // Every store's service.name values: a host with a store of its own logs there, not
    // in the default. Host-level lines carry no service.name, and VictoriaLogs counts them under an empty
    // value. They belong to a host, not to an unnamed service, so they are not an identity breach.
    let mut log_services: Vec<LogFieldHit> = Vec::new();
    for st in stores.all() {
        match logs_field_values(&st.http, &st.base, "*", "service.name", start, end).await {
            Ok(v) => {
                for h in v.into_iter().filter(|h| !h.value.trim().is_empty()) {
                    match log_services.iter_mut().find(|x| x.value == h.value) {
                        Some(x) => x.hits += h.hits,
                        None => log_services.push(h),
                    }
                }
            }
            // The service may have extra groups. A permission error leaves this store unchecked.
            Err(e) if e == LOGS_DENIED => {
                report.warn(&format!(
                    "logs backend {}: not checked: this account may not read the logs store",
                    st.url
                ));
                return;
            }
            Err(e) => {
                report.fail_data(&format!("logs backend {}: {e}", st.url));
                return;
            }
        }
    }
    let prom_names: std::collections::BTreeSet<&str> =
        services.iter().map(|(s, _)| s.as_str()).collect();

    for (name, owner) in services {
        let hit = match log_services.iter().find(|h| &h.value == name) {
            Some(h) => h,
            None => {
                report.warn(&format!(
                    "logs identity: {name} has metrics but no log lines in 24 h"
                ));
                continue;
            }
        };
        let mut hosts = Vec::new();
        let mut failed = false;
        for st in stores.all() {
            match logs_field_values(
                &st.http,
                &st.base,
                &format!("service.name:={name}"),
                "host.name",
                start,
                end,
            )
            .await
            {
                Ok(h) => hosts.extend(h),
                Err(e) if e == LOGS_DENIED => {
                    report.warn(&format!(
                        "logs backend {}: not checked: this account may not read the logs store",
                        st.url
                    ));
                    failed = true;
                }
                Err(e) => {
                    report.fail_data(&format!("logs backend {}: {e}", st.url));
                    failed = true;
                }
            }
        }
        if failed {
            continue;
        }
        match owner.as_deref().map(bare_host).filter(|h| !h.is_empty()) {
            Some(prom_host) if hosts.iter().any(|h| h.value == prom_host) => report.pass(&format!(
                "logs identity: {name} in metrics and logs (host {prom_host}, {} lines in 24 h)",
                hit.hits
            )),
            Some(prom_host) => {
                let log_hosts = if hosts.is_empty() {
                    "no host".to_string()
                } else {
                    hosts
                        .iter()
                        .map(|h| h.value.clone())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                report.fail_data(&format!("logs identity: {name} logs come from host {log_hosts}, metrics from {prom_host}"));
            }
            None => report.pass(&format!(
                "logs identity: {name} in metrics and logs (host unknown, {} lines in 24 h)",
                hit.hits
            )),
        }
    }

    for h in &log_services {
        if !prom_names.contains(h.value.as_str()) {
            report.fail_data(&format!(
                "logs identity: {} has logs but no metrics — the names must match (ARCH §2.1)",
                h.value
            ));
        }
    }
}

/// first-paint timing from the mesh. Doctor scrapes its
/// own served pages over the public route and reports the fetch time per
/// page; the budget is 300 ms. Doctor often runs while the service is
/// stopped, so over-budget and unreachable are warnings, never fails.
pub async fn page_timing(report: &mut Report, base: &str, entity: Option<&str>) {
    let base = base.trim_end_matches('/');
    if base.is_empty() {
        report.warn("public_url not set; page timing from the mesh skipped");
        return;
    }
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            report.warn(&format!(
                "page timing: / unreachable at {base}: {e} (is curlew running?)"
            ));
            return;
        }
    };
    let mut paths = vec!["/".to_string()];
    if let Some(e) = entity {
        paths.push(format!("/entity/{e}"));
    }
    for p in paths {
        let url = format!("{base}{p}");
        let started = std::time::Instant::now();
        match client.get(&url).send().await {
            Ok(resp) => {
                let status = resp.status();
                match resp.text().await {
                    Ok(_) if status.is_success() => {
                        let ms = started.elapsed().as_millis() as u64;
                        if ms <= 300 {
                            report.pass(&format!(
                                "page timing: {p} {ms} ms from {base} (budget 300 ms)"
                            ));
                        } else {
                            report.warn(&format!(
                                "page timing: {p} {ms} ms from {base} — over the 300 ms budget"
                            ));
                        }
                    }
                    Ok(_) => report.warn(&format!(
                        "page timing: {p} unreachable at {base}: HTTP {} (is curlew running?)",
                        status.as_u16()
                    )),
                    Err(e) => report.warn(&format!(
                        "page timing: {p} unreachable at {base}: {e} (is curlew running?)"
                    )),
                }
            }
            Err(e) => report.warn(&format!(
                "page timing: {p} unreachable at {base}: {e} (is curlew running?)"
            )),
        }
    }
}

pub fn btf_check(report: &mut Report, path: &std::path::Path) {
    if path.exists() {
        report.pass("this host: BTF present (eBPF tooling can run)");
    } else {
        report.warn(&format!(
            "this host: no BTF at {} — eBPF tooling (OBI, profiles) cannot run here; metrics are unaffected",
            path.display()
        ));
    }
}

/// the template `name@.service` of an instance or instance glob.
fn template(g: &str) -> Option<String> {
    let (name, inst) = g.strip_suffix(".service")?.split_once('@')?;
    (!inst.is_empty()).then(|| format!("{name}@.service"))
}

/// unit capture's drop-ins against the `[units]` globs of the
/// services on this host. `systemd_dir` is /etc/systemd/system.
/// - A glob or instance `name@….service` checks the template
///   `name@.service`; `name.*` checks `name.service`; a glob with no `*`
///   checks itself; `.timer` globs are skipped; any other `*`, or a `?` or `[`, warns
///   "unit capture: can't check pattern {glob}".
/// - pass "unit capture: {unit} has its drop-in" when
///   `{systemd_dir}/{unit}.d/zz-unit-capture.conf` exists, else warn
///   "unit capture: {unit} has no zz-unit-capture.conf drop-in, so its failures carry no journal".
/// - Every `*.d/zz-unit-capture.conf` under `systemd_dir` whose unit no glob
///   checks warns "unit capture: {unit} has a drop-in but no module lists it".
/// - All lines sorted by unit or glob, each once; never a fail; an unreadable
///   `systemd_dir` warns "unit capture: can't read {systemd_dir}: {error}".
pub fn capture_dropin_check(report: &mut Report, globs: &[String], systemd_dir: &std::path::Path) {
    let mut units = std::collections::BTreeSet::new();
    let mut lines = std::collections::BTreeMap::new();
    for glob in globs.iter().filter(|g| !g.ends_with(".timer")) {
        let svc = glob
            .strip_suffix(".*")
            .map(|stem| format!("{stem}.service"));
        let glob = svc.as_ref().unwrap_or(glob);
        let tpl = template(glob);
        if glob.contains(['?', '[']) || tpl.as_deref().unwrap_or(glob).contains('*') {
            lines.insert(
                glob.clone(),
                (false, format!("unit capture: can't check pattern {glob}")),
            );
        } else {
            units.insert(tpl.unwrap_or_else(|| glob.clone()));
        }
    }
    let entries = match std::fs::read_dir(systemd_dir) {
        Ok(entries) => entries,
        Err(e) => {
            report.warn(&format!(
                "unit capture: can't read {}: {e}",
                systemd_dir.display()
            ));
            return;
        }
    };
    let has = |unit: &str| {
        systemd_dir
            .join(format!("{unit}.d/zz-unit-capture.conf"))
            .exists()
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(unit) = name.to_str().and_then(|n| n.strip_suffix(".d")) {
            if has(unit)
                && !units.contains(unit)
                && !template(unit).is_some_and(|t| units.contains(&t))
            {
                lines.insert(
                    unit.to_string(),
                    (
                        false,
                        format!("unit capture: {unit} has a drop-in but no module lists it"),
                    ),
                );
            }
        }
    }
    for unit in units {
        let line = if has(&unit) {
            (true, format!("unit capture: {unit} has its drop-in"))
        } else {
            (false, format!("unit capture: {unit} has no zz-unit-capture.conf drop-in, so its failures carry no journal"))
        };
        lines.insert(unit, line);
    }
    for (ok, text) in lines.into_values() {
        if ok {
            report.pass(&text)
        } else {
            report.warn(&text)
        }
    }
}

/// the `[units]` globs that name a unit file in one of `unit_dirs`,
/// so doctor checks drop-ins only for the units on its own host (a
/// service's units span hosts). Globs it can't match (`?`, `[`) are kept, so
/// they still warn.
pub fn local_unit_globs(globs: &[String], unit_dirs: &[&std::path::Path]) -> Vec<String> {
    let files: Vec<String> = unit_dirs
        .iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flat_map(|e| e.flatten().filter_map(|e| e.file_name().into_string().ok()))
        .filter(|f| f.ends_with(".service") || f.ends_with(".timer"))
        .collect();
    globs
        .iter()
        .filter(|g| {
            g.contains(['?', '['])
                || files.iter().any(|f| {
                    crate::config::unit_glob_match(g, f) || template(g).as_ref() == Some(f)
                })
        })
        .cloned()
        .collect()
}

pub async fn run(cfg: &Config) -> anyhow::Result<Report> {
    run_with(cfg, &Options::default()).await
}

/// run, then attribute every line to its module and, with
/// `only_module`, ignore the FAILs of the others.
pub async fn run_with(cfg: &Config, opts: &Options) -> anyhow::Result<Report> {
    let mut report = checks(cfg).await?;
    // with the people door set, a non-loopback bind leaves the
    // direct port open beside it.
    if cfg.sign_in.is_some()
        && !cfg
            .bind
            .parse::<std::net::SocketAddr>()
            .map_or(cfg.bind.starts_with("localhost:"), |a| a.ip().is_loopback())
    {
        report.warn(&format!(
            "bind is {}, not loopback, while [sign_in] is set: Curlew answers directly beside the sign-in",
            cfg.bind
        ));
    }
    attribute(cfg, &mut report);
    if let Some(only) = &opts.only_module {
        if !cfg.modules.iter().any(|m| &m.service == only) {
            report.fail(&format!(
                "only-module {only}: no loaded module has service {only:?}"
            ));
        }
        report.ignore_other_modules(only);
    }
    if opts.preflight {
        report.ignore_data();
    }
    Ok(report)
}

/// which module a line belongs to. A rule line belongs to the module
/// that added the rule — matched on (id, entity as declared, before
/// `__host__`/`__service__` expansion) — or, for a built-in `curlew.` rule,
/// to the module whose service is its entity. Service, status-report and
/// logs-identity lines belong to the module of the service they name.
fn attribute(cfg: &Config, report: &mut Report) {
    let services: Vec<String> = cfg.services.iter().map(|s| s.name.clone()).collect();
    let module_of_service = |name: &str| {
        cfg.modules
            .iter()
            .find(|m| m.service == name)
            .map(|m| m.service.clone())
    };
    for item in &mut report.items {
        let k = item.key.as_str();
        item.module = if let Some(r) = k.strip_prefix("rule ") {
            let (id, entity) = r.split_once(" on ").unwrap_or((r, ""));
            // An entity that is a service may be a host too: try both
            // wildcards, so an ambiguity finds two owners and counts.
            let mut declared = vec![entity, "__host__"];
            if services.iter().any(|s| s == entity) {
                declared.push("__service__");
            }
            let owners: std::collections::BTreeSet<&str> = cfg
                .modules
                .iter()
                .filter(|m| {
                    m.rule_keys
                        .iter()
                        .any(|(i, e)| i == id && declared.contains(&e.as_str()))
                })
                .map(|m| m.service.as_str())
                .collect();
            match owners.len() {
                1 => owners.into_iter().next().map(String::from),
                0 if id.starts_with("curlew.") => module_of_service(entity),
                _ => None,
            }
        } else if let Some(n) = k
            .strip_prefix("service ")
            .or_else(|| k.strip_prefix("status report "))
            .or_else(|| k.strip_prefix("logs identity "))
        {
            module_of_service(n)
        } else {
            None
        };
    }
}

async fn checks(cfg: &Config) -> anyhow::Result<Report> {
    let prom = PromClient::new(&cfg.backends.metrics, cfg.backends.metrics_auth.clone());
    let mut report = Report::new();
    report.pass(&format!("metrics backend: {}", cfg.backends.metrics));

    // one line per loaded module; the checks
    // below see the merged config, so a module's expressions are checked
    // like anything declared in curlew.toml.
    for m in &cfg.modules {
        report.pass(&format!(
            "module {} (file {}): {}, {}, {}",
            m.service,
            m.file,
            count(m.services, "service", "services"),
            count(m.slos, "slo", "slos"),
            count(m.rules, "rule", "rules")
        ));
    }

    // who hears of each rule's alerts.
    // A "rule@entity" key names one entity: a concrete rule's own, or any
    // host of a `__host__` rule (the rest of its hosts keep the rule's owner).
    let mut owners: std::collections::BTreeMap<&str, Vec<String>> = Default::default();
    for r in &cfg.alerts.rules {
        let at = format!("{}@{}", r.id, r.entity);
        let id = if cfg.agents.owners.contains_key(&at) {
            at
        } else {
            r.id.clone()
        };
        owners
            .entry(cfg.owner_of(r, &r.entity))
            .or_default()
            .push(id);
    }
    for (key, owner) in &cfg.agents.owners {
        let Some((id, entity)) = key.split_once('@') else {
            continue;
        };
        let rules = cfg.alerts.rules.iter().filter(|r| r.id == id);
        if rules.clone().any(|r| r.entity == entity) {
            continue;
        }
        if rules.clone().any(|r| r.entity == "__host__") {
            owners.entry(owner).or_default().push(key.clone());
        } else {
            report.warn(&format!(
                "[agents.owners] {key:?} matches no rule {id:?} on entity {entity:?}: it changes nothing"
            ));
        }
    }
    for (owner, ids) in owners {
        report.pass(&format!("rules owned by {owner}: {}", ids.join(", ")));
    }

    // 1. Reachability + sample age.
    if !prom.healthy().await {
        report.fail("metrics backend not reachable");
        return Ok(report);
    }
    match prom
        .query(
            crate::poller::FRESHNESS_PROBE,
            chrono::Utc::now().timestamp() as f64,
        )
        .await
    {
        Ok(rows) => match rows
            .first()
            .and_then(|(_, v)| *v)
            .filter(|v| v.is_finite() && *v >= 0.0)
        {
            Some(age) => report.pass(&format!("sample age {age:.0}s (newest scrape)")),
            None => report.fail_data(&format!(
                "no fresh samples ({} returned nothing)",
                crate::poller::FRESHNESS_PROBE
            )),
        },
        Err(e) => report.fail(&format!("sample age probe failed: {e}")),
    }

    // Discovery window is time-bounded exactly like discovery passes;
    // /api/v1/series honours start/end exactly.
    let now = chrono::Utc::now().timestamp();
    let start = (now - cfg.discovery.stale_grace.secs()) as f64;
    let end = now as f64;

    // 2. Services.
    let svc_sel = format!("{{{}=~\".+\"}}", cfg.discovery.service_label);
    let mut services: Vec<(String, Option<String>)> = Vec::new();
    match prom
        .series(std::slice::from_ref(&svc_sel), start, end)
        .await
    {
        Ok(sets) => {
            let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            for set in &sets {
                if let (Some(s), i) = (
                    set.get(&cfg.discovery.service_label),
                    set.get(&cfg.discovery.instance_label),
                ) {
                    if seen.insert(s.clone()) {
                        // a host label names the owning host ("=web1").
                        let owner = match cfg.discovery.host_label.as_ref().and_then(|l| set.get(l))
                        {
                            Some(h) => Some(format!("={h}")),
                            None => i.cloned(),
                        };
                        services.push((s.clone(), owner));
                    }
                }
            }
            if services.is_empty() {
                report.warn(&format!(
                    "no {} values in window",
                    cfg.discovery.service_label
                ));
            } else {
                let names: Vec<&str> = services.iter().map(|(s, _)| s.as_str()).collect();
                report.pass(&format!(
                    "{} services: {}",
                    cfg.discovery.service_label,
                    names.join(", ")
                ));
            }
        }
        Err(e) => report.fail(&format!("series({svc_sel}): {e}")),
    }

    // 3. Hosts + identity mapping (instance head -> short hostname).
    let mut hosts: Vec<String> = Vec::new();
    for job in &cfg.discovery.host_jobs {
        let sel = format!("{{job=\"{job}\"}}");
        match prom.series(std::slice::from_ref(&sel), start, end).await {
            Ok(sets) => {
                let mut insts: Vec<String> = Vec::new();
                for set in sets {
                    // with a host label, the label is the name.
                    if let Some(h) = cfg.discovery.host_label.as_ref().and_then(|l| set.get(l)) {
                        let tag = format!("={h}");
                        if !insts.contains(&tag) {
                            let i = set
                                .get(&cfg.discovery.instance_label)
                                .cloned()
                                .unwrap_or_default();
                            report.pass(&format!(
                                "host identity: {i} -> {h} ({} label)",
                                cfg.discovery.host_label.as_deref().unwrap_or("")
                            ));
                            hosts.push(h.clone());
                            insts.push(tag);
                        }
                        continue;
                    }
                    if let Some(i) = set.get(&cfg.discovery.instance_label) {
                        let head = instance_head(i);
                        if !insts.iter().any(|h| h == head) {
                            insts.push(head.to_string());
                        }
                    }
                }
                if insts.is_empty() {
                    report.warn(&format!("no instances from host job {job}"));
                }
                for inst in insts {
                    if inst.starts_with('=') {
                        continue; // named by the host label above
                    }
                    let name = resolve_hostname(&prom, &inst).await;
                    hosts.push(name.clone());
                    let how = if name == inst {
                        "as-is"
                    } else {
                        "node_uname_info"
                    };
                    report.pass(&format!("host identity: {inst} -> {name} ({how})"));
                }
            }
            Err(e) => report.fail(&format!("series({sel}): {e}")),
        }
    }

    // 4. Catalog coverage per entity: which panels return data (an
    //    acceptance check reads this line against the real collector).
    let catalog = crate::catalog::Catalog::current();
    for (name, kind) in hosts
        .iter()
        .map(|h| (h.as_str(), "host"))
        .chain(services.iter().map(|(s, _)| (s.as_str(), "service")))
    {
        // a scheduled service has no request panels; check that each
        // of its schedule series answers instead.
        let sched = cfg
            .services
            .iter()
            .find(|s| s.name == name && s.profile == crate::config::Profile::Scheduled)
            .and_then(|s| s.schedule.as_ref());
        if let Some(sc) = sched {
            let named = [
                ("last_run", Some(&sc.last_run)),
                ("duration", sc.duration.as_ref()),
                ("next_run", sc.next_run.as_ref()),
                ("armed", sc.armed.as_ref()),
                ("stages", sc.stages.as_ref()),
                ("sources", sc.sources.as_ref()),
            ];
            let mut with_data = Vec::new();
            let mut missing = Vec::new();
            for (k, e) in named.iter().filter_map(|(k, e)| e.map(|e| (*k, e))) {
                match prom.query(&crate::catalog::render(e, name), end).await {
                    Ok(rows) if rows.iter().any(|(_, v)| v.is_some()) => with_data.push(k),
                    _ => missing.push(k),
                }
            }
            if missing.is_empty() {
                report.pass(&format!(
                    "schedule coverage {name} (scheduled): {}/{} series return data",
                    with_data.len(),
                    with_data.len()
                ));
            } else {
                report.warn(&format!(
                    "schedule coverage {name} (scheduled): no data for {}",
                    missing.join(", ")
                ));
            }
            continue;
        }
        let panels = catalog.panels_for(
            crate::catalog::EntityKind::parse(kind).unwrap_or(crate::catalog::EntityKind::Host),
        );
        let mut with_data: Vec<&str> = Vec::new();
        let mut missing: Vec<&str> = Vec::new();
        for p in &panels {
            let expr = p.render_expr(name);
            match prom.query(&expr, end).await {
                Ok(rows) => {
                    if rows.iter().any(|(_, v)| v.is_some()) {
                        with_data.push(p.id);
                    } else {
                        missing.push(p.id);
                    }
                }
                Err(_) => missing.push(p.id),
            }
        }
        if missing.is_empty() {
            report.pass(&format!(
                "catalog coverage {name} ({kind}): {}/{} panels return data",
                with_data.len(),
                panels.len()
            ));
        } else {
            report.warn(&format!(
                "catalog coverage {name} ({kind}): no data for {}",
                missing.join(", ")
            ));
        }
    }

    // 4a. Catalog type cross-check (ARCH §2.2): a panel that
    //     declares `metric` + `type` is compared with the backend's
    //     /api/v1/metadata; a mismatch is a warning (the poller degrades
    //     the panel to a plain line). Metadata is optional in
    //     Prometheus-compatible backends: an unreadable endpoint skips the
    //     check with one line, a metric absent from it is not a mismatch.
    let declared: Vec<&crate::catalog::PanelSpec> = catalog
        .panels
        .iter()
        .filter(|p| p.metric.is_some() && p.metric_type.is_some())
        .collect();
    if !declared.is_empty() {
        match prom.metadata_all().await {
            Ok(meta) => {
                let mut matched = 0usize;
                let mut mismatched = 0usize;
                for p in &declared {
                    let metric = p.metric.expect("filtered is_some() above");
                    let expected = p.metric_type.expect("filtered is_some() above");
                    if let Some(backend) = meta.get(metric).map(|m| m.r#type.as_str()) {
                        if backend == expected.as_str() {
                            matched += 1;
                        } else {
                            mismatched += 1;
                            report.warn(&format!(
                                "panel {}: metric {metric} is {backend} in the backend, the catalog declares {}",
                                p.id, expected.as_str()
                            ));
                        }
                    }
                }
                if mismatched == 0 {
                    report.pass(&format!(
                        "panel types: {matched} of {} declared metric types match /api/v1/metadata",
                        declared.len()
                    ));
                }
            }
            Err(e) => report.warn(&format!(
                "metadata unavailable ({e}); panel type cross-check skipped"
            )),
        }
    }

    // 4b. Relay contract per service (ARCH D12/D14).
    //     A service's clock must be honest: a scrape target of its
    //     own, or a produced-at gauge that advances.
    for (name, inst) in &services {
        let svc_cfg = cfg.services.iter().find(|s| &s.name == name);
        let ingress = svc_cfg.map(|s| s.ingress).unwrap_or_default();
        let who = format!("service {name}");
        match svc_cfg.and_then(|s| s.produced_at.as_deref()) {
            None => {
                // Scrape-dated: it needs its own target, or a stuck relay
                // (a textfile re-served by node_exporter) would look live.
                let own = format!(
                    "count(up{{job=\"{name}\"}}) or count(up{{{label}=\"{name}\"}})",
                    label = cfg.discovery.service_label
                );
                let has_target = matches!(prom.query(&own, end).await, Ok(rows) if rows.iter().any(|(_, v)| v.is_some_and(|v| v > 0.0)));
                if has_target {
                    report.pass(&format!(
                        "{who}: {} ingress, own scrape target",
                        ingress_word(ingress)
                    ));
                } else {
                    report.fail(&format!(
                        "{who}: no scrape target of its own (no up{{job=\"{name}\"}}) but no produced_at — \
                         a stuck relay would look live; declare [[services]] ingress = \"relay\" with produced_at"
                    ));
                }
            }
            Some(expr) => {
                let expr = crate::catalog::render(expr, name);
                let at = |t: f64| {
                    let prom = &prom;
                    let expr = expr.clone();
                    async move { prom.query(&expr, t).await }
                };
                // look back over stale_grace, not a fixed 3 min, so a
                // producer on a 5-min timer is "advancing" at every phase.
                let window = cfg.discovery.stale_grace.secs() as f64;
                match (at(end - window).await, at(end).await) {
                    (Ok(before), Ok(now_rows)) => {
                        let v = |rows: &[(
                            std::collections::BTreeMap<String, String>,
                            Option<f64>,
                        )]| {
                            rows.iter()
                                .filter_map(|(_, v)| *v)
                                .filter(|v| v.is_finite())
                                .fold(None, |a: Option<f64>, v| Some(a.map_or(v, |a| a.max(v))))
                        };
                        match (v(&before), v(&now_rows), now_rows.len()) {
                            (_, None, _) => report.fail_data(&format!("{who}: produced_at returned no sample")),
                            (_, Some(_), n) if n > 1 => report.fail(&format!("{who}: produced_at returned {n} samples — wrap with max()")),
                            (Some(a), Some(b), _) if b <= a => report.fail_data(&format!(
                                "{who}: produced_at did not advance in {window:.0} s (stale_grace; last produced {:.0} s ago) — the relay is stuck",
                                end - b
                            )),
                            (_, Some(b), _) if end - b > cfg.discovery.stale_grace.secs() as f64 => report.fail_data(&format!(
                                "{who}: produced {:.0} s ago, older than stale_grace", end - b
                            )),
                            (_, Some(b), _) => report.pass(&format!(
                                "{who}: {} ingress, produced {:.0} s ago and advancing", ingress_word(ingress), end - b
                            )),
                        }
                    }
                    (Err(e), _) | (_, Err(e)) => {
                        report.fail(&format!("{who}: produced_at query failed: {e}"))
                    }
                }
            }
        }
        // each declared job's last_success must return
        // exactly one sample — never exported yet, or several, is a warn,
        // not a silent ok.
        for j in svc_cfg.map(|s| &s.jobs).unwrap_or(&Vec::new()) {
            let expr = crate::catalog::render(&j.last_success, name);
            match prom.query(&expr, end).await {
                Ok(rows) if rows.len() == 1 => report.pass(&format!(
                    "{who}: job {:?} last_success returns one sample",
                    j.name
                )),
                Ok(rows) if rows.is_empty() => report.warn(&format!(
                    "{who}: job {:?} last_success returned no sample (not exported yet?)",
                    j.name
                )),
                Ok(rows) => report.warn(&format!(
                    "{who}: job {:?} last_success returned {} samples — wrap with max()",
                    j.name,
                    rows.len()
                )),
                Err(e) => report.warn(&format!(
                    "{who}: job {:?} last_success query failed: {e}",
                    j.name
                )),
            }
        }
        if let Some(alive) = svc_cfg.and_then(|s| s.alive.as_deref()) {
            let expr = crate::catalog::render(alive, name);
            match prom.query(&expr, end).await {
                Ok(rows) if rows.is_empty() => {
                    report.fail_data(&format!("{who}: alive returned no sample"))
                }
                Ok(rows) => {
                    let reasons: std::collections::BTreeSet<&String> =
                        rows.iter().filter_map(|(m, _)| m.get("reason")).collect();
                    if reasons.len() > 10 {
                        report.warn(&format!(
                            "{who}: alive has {} reason values — keep the set bounded",
                            reasons.len()
                        ));
                    } else {
                        report.pass(&format!("{who}: alive answers ({} row(s))", rows.len()));
                    }
                }
                Err(e) => report.fail(&format!("{who}: alive query failed: {e}")),
            }
        }
        match inst.as_deref() {
            Some(i) => {
                let h = match i.strip_prefix('=') {
                    Some(h) => h.to_string(),
                    None => resolve_hostname(&prom, instance_head(i)).await,
                };
                if hosts.contains(&h) {
                    report.pass(&format!("{who}: on host {h}"));
                } else {
                    report.warn(&format!(
                        "{who}: instance host {h} is not a known host (host_jobs)"
                    ));
                }
            }
            None => report.warn(&format!("{who}: no instance label; no host join")),
        }
    }

    // 5. Rule lint (ARCH §4.1 one-sample contract): every rule
    //    instance must return exactly one sample for its entity in both
    //    states. No sample is indistinguishable from a data gap (the alert
    //    could never resolve); several are a silent max.
    let svc_names: Vec<String> = services.iter().map(|(s, _)| s.clone()).collect();
    let instances = crate::alert::expand_rules(&cfg.alerts.rules, &hosts, &svc_names);

    // 5a. (Seen on web1: 58 rules, cap 64, every pass skipped all 16
    //     host panels): the poller reserves one query per rule instance
    //     before any panel, so the reserve plus the fixed per-pass queries
    //     must fit max_queries_per_pass — else panels (and then rules) are
    //     skipped every pass and only a once-per-key log line says why.
    // Doctor can't know which rules hold now: none, plus the headroom. Each
    // alert holding while panels are tight costs one more.
    let reserve = crate::alert::rule_reserve(&instances, |_| false);
    let fixed = fixed_queries(cfg, &svc_names);
    // a ratio SLO's built-in rule costs the nine
    // queries of its multiwindow burn check, peak, not the average.
    let total = reserve + fixed + 9 * cfg.ratio_slos.len();
    let cap = cfg.poll.max_queries_per_pass;
    let panels = hosts.len() * catalog.panels_for(crate::catalog::EntityKind::Host).len()
        + services.len()
            * catalog
                .panels_for(crate::catalog::EntityKind::Service)
                .len();
    let needed = total + panels;
    if total > cap {
        report.fail(&format!(
            "query budget too small: rules need {total} queries per pass, max_queries_per_pass is {cap}; set it to at least {needed} so the {panels} panels fit"
        ));
    } else if needed > cap {
        report.warn(&format!(
            "query budget tight: rules need {total} of {cap} queries per pass; set max_queries_per_pass to at least {needed} for the {panels} panels to fit"
        ));
    } else {
        report.pass(&format!(
            "query budget: rules need {total} of {cap} queries per pass; the {panels} panels fit"
        ));
    }

    for inst in &instances {
        if inst.rule.expr.is_empty() {
            continue; // built-in relay-gap rule: no query to lint
        }
        let expr = crate::catalog::render(&inst.rule.expr, &inst.entity);
        let who = format!("rule {} on {}", inst.rule.id, inst.entity);
        if let Some(crate::config::Renotify::OnLabelChange(l)) = &inst.rule.renotify {
            if !crate::poller::named_labels(&inst.rule.summary, &inst.rule.description).contains(l)
            {
                report.fail(&format!(
                    "{who}: renotify on_label_change = {l:?}, but neither sentence names {{{{{l}}}}}"
                ));
            }
        }
        match prom.query(&expr, end).await {
            // a rule marked gap = "hold" expects an empty result at
            // times; the poller holds through it, so it is a warning.
            Ok(rows) if rows.is_empty() && inst.rule.gap == Some(crate::config::GapPolicy::Hold) => report.warn(&format!(
                "{who}: returned no sample, held by design (gap = \"hold\"); its input is absent now: {expr}"
            )),
            Ok(rows) if rows.is_empty() => report.fail(&format!(
                "{who}: returned no sample — healthy must be 0, not empty (use `bool` or `or vector(0)`)"
            )),
            Ok(rows) => {
                let (v, n) = crate::poller::rule_value(&rows, &inst.entity, &cfg.discovery.service_label);
                if n == 0 {
                    report.fail(&format!("{who}: {} rows, none labelled for the entity", rows.len()));
                } else if n > 1 {
                    // several rows for one entity (per mountpoint,
                    // stage, …) are fine: the worst decides and
                    // its labels name it in the sentence. Report, not fail.
                    let v = v.map(|v| format!("{v}")).unwrap_or_else(|| "NaN".into());
                    report.pass(&format!("{who}: {n} rows, the worst decides ({v})"));
                } else {
                    let v = v.map(|v| format!("{v}")).unwrap_or_else(|| "NaN".into());
                    report.pass(&format!("{who}: one sample ({v})"));
                    // Only a sentence that shows {{value}} needs the quantity.
                    let shows_value = inst.rule.summary.contains("{{value}}") || inst.rule.description.contains("{{value}}");
                    if inst.rule.display.is_none() && shows_value {
                        // without it the sentence shows the
                        // rule's own value (e.g. a margin over a threshold).
                        report.warn(&format!(
                            "{who}: no `display` — its sentence will show the rule value ({v}), not the quantity"
                        ));
                    }
                }
            }
            Err(e) => report.fail(&format!("{who}: query failed: {e}")),
        }
    }

    // 5b. Ratio SLOs (SLO_RATIO §3): each ratio SLO's nine queries once,
    //     rendered exactly as the poller renders them. A bad query warns —
    //     the poller holds through it — and never fails the pre-check.
    for slo in &cfg.ratio_slos {
        let q = |w: &str| {
            let e = crate::catalog::render(&slo.errors, &slo.entity).replace("{window}", w);
            let t = crate::catalog::render(&slo.total, &slo.entity).replace("{window}", w);
            format!("({e}) / ({t})")
        };
        let mut exprs: Vec<(String, String)> = crate::poller::RATIO_WINDOW_STRINGS
            .iter()
            .map(|w| (format!("the {w} window"), q(w)))
            .collect();
        exprs.push((
            "the 1h total".to_string(),
            crate::catalog::render(&slo.total, &slo.entity).replace("{window}", "1h"),
        ));
        let budget_w = format!("{}d", slo.window_days);
        exprs.push((format!("the {budget_w} budget window"), q(&budget_w)));
        let mut all_ok = true;
        for (what, expr) in exprs {
            match ratio_slo_query(&prom, &expr, end).await {
                Ok(1) => {}
                Ok(0) => {
                    report.warn(&format!("ratio SLO {}: {what} returns no sample", slo.id));
                    all_ok = false;
                }
                Ok(n) => {
                    report.warn(&format!(
                        "ratio SLO {}: {what} returns {n} samples; wrap it in sum()",
                        slo.id
                    ));
                    all_ok = false;
                }
                Err(e) => {
                    report.warn(&format!("ratio SLO {}: {what} query failed: {e}", slo.id));
                    all_ok = false;
                }
            }
        }
        if all_ok {
            report.pass(&format!(
                "ratio SLO {}: its 9 queries each return one sample",
                slo.id
            ));
        }
    }

    // The identity-contract set comparison (ARCH §2.1, §6) over the last
    // 24 h: metrics services vs the log backend's service.name values.
    let stores = crate::logs::Stores::new(&cfg.backends, std::time::Duration::from_secs(10));
    match stores.any() {
        true => {
            // a units-only service has no series of its own; its module names it and its host.
            let mut named = services.clone();
            for s in &cfg.services {
                if let (Some(h), Some(_)) = (&s.host, &s.units) {
                    if !named.iter().any(|(n, _)| n == &s.name) {
                        named.push((s.name.clone(), Some(format!("={h}"))));
                    }
                }
            }
            logs_identity(&mut report, &stores, &named, now - 86_400, now).await
        }
        false => {
            report.warn("logs backend not configured; identity-contract check for logs skipped")
        }
    }
    // each [report] match finds a
    // status report line, of a version the module accepts, fresh enough.
    if let Some(url) = cfg.backends.logs.as_deref() {
        report_checks(&mut report, cfg, url, now).await;
    }
    if cfg.backends.traces.is_none() {
        report.warn("traces backend not configured; identity-contract check for traces deferred");
    }

    // first-paint timing over the mesh route; the first
    // discovered service is the entity page, else the first host.
    let page_entity = services
        .first()
        .map(|(s, _)| s.as_str())
        .or_else(|| hosts.first().map(|h| h.as_str()));
    // doctor sends no bearer, so behind require_token its GETs are refused (and before the bind they
    // counted as a direct reader).
    if cfg.agents.require_token {
        report.pass("page timing skipped: require_token is on and doctor sends no agent bearer");
    } else {
        page_timing(&mut report, &cfg.public_url, page_entity).await;
    }

    // unit capture's drop-ins, where this Curlew reads its records.
    if cfg.unit_capture_dir.is_some() {
        let globs: Vec<String> = cfg
            .services
            .iter()
            .filter_map(|s| s.units.as_ref())
            .flat_map(|u| u.r#match.clone())
            .collect();
        let etc = std::path::Path::new("/etc/systemd/system");
        let dirs = [
            etc,
            std::path::Path::new("/usr/lib/systemd/system"),
            std::path::Path::new("/lib/systemd/system"),
        ];
        capture_dropin_check(&mut report, &local_unit_globs(&globs, &dirs), etc);
    }

    // BTF presence on the host this doctor runs on.
    btf_check(&mut report, std::path::Path::new("/sys/kernel/btf/vmlinux"));

    // last, so it never crowds out the lines above in a summary.
    secret_file_check(&mut report);

    Ok(report)
}
