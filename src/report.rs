//! the Curlew status report reader (docs/contracts/status-report-1.md).
//!
//! A service's reporter writes one JSON line (`"curlew": "status/N"`) to its
//! journal; the collector ships it to the logs backend. Curlew reads the
//! newest matching line, parses it leniently (unknown fields ignored), and
//! records the run it carries when `run.id` changes. Nothing here connects to
//! the service (ARCH D12), and the report is data, never authority.

use serde::{Deserialize, Serialize};

/// The whole line is capped at 16 KB by the contract (§1); anything longer
/// was split by journald and cannot be one report.
pub const MAX_LINE: usize = 16 * 1024;

/// Statuses that mean a source did not actually run this time (§3); the
/// failed-set comparison skips them when looking for the previous run.
const NOT_RUN: [&str; 3] = ["nothing_due", "skipped", "blocked"];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Report {
    pub curlew: String,
    pub service: String,
    pub generated_at: i64,
    pub snapshot_at: Option<i64>,
    pub build: Option<Build>,
    pub reporter: Option<Reporter>,
    pub run: Option<Run>,
    pub facts: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Build {
    pub version: String,
    pub sha: String,
    /// A human release name ("v32") shown with the version. Display
    /// text only: Curlew never parses a service's version scheme (D16).
    pub release: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Reporter {
    pub reachable: bool,
}

impl Default for Reporter {
    fn default() -> Self {
        Self { reachable: true }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Run {
    pub id: String,
    pub label: String,
    pub scheduled: bool,
    /// When the run began (unix seconds; optional).
    pub started_at: Option<i64>,
    /// When the run finished (unix seconds; optional); SLO
    /// events are dated by this rather than by the sighting.
    pub finished_at: Option<i64>,
    pub stages: Vec<Stage>,
    pub sources: Vec<Source>,
    pub verdict: Option<Verdict>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stage {
    pub name: String,
    pub status: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Source {
    pub name: String,
    pub status: String,
    pub failed_count: u64,
    pub truncated: bool,
    pub items: Vec<Item>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct Item {
    pub item: String,
    pub class: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Verdict {
    pub status: String,
    pub unknown_failures: u64,
    pub known_version: String,
}

/// Why a line is not a usable report.
#[derive(Debug, Clone, PartialEq)]
pub enum ParseError {
    /// Over the 16 KB cap: journald split it.
    TooLong(usize),
    /// Not a JSON object, or no `curlew` field of the form `status/N`.
    NotAReport,
}

/// `status/N` → N, for any well-formed contract version.
pub fn contract_version(v: &str) -> Option<u32> {
    v.strip_prefix("status/").and_then(|n| n.parse().ok())
}

/// Parse one log message as a report. Lenient: unknown fields are ignored and
/// a field of the wrong type falls back to its default rather than failing
/// the line; only a missing or malformed `curlew` field rejects it.
pub fn parse(msg: &str) -> Result<Report, ParseError> {
    if msg.len() > MAX_LINE {
        return Err(ParseError::TooLong(msg.len()));
    }
    let v: serde_json::Value =
        serde_json::from_str(msg.trim()).map_err(|_| ParseError::NotAReport)?;
    let obj = v.as_object().ok_or(ParseError::NotAReport)?;
    let version = obj.get("curlew").and_then(|c| c.as_str()).unwrap_or("");
    if contract_version(version).is_none() {
        return Err(ParseError::NotAReport);
    }
    // Field by field, so one odd field never loses the rest of the report.
    let field = |k: &str| obj.get(k).cloned().unwrap_or(serde_json::Value::Null);
    let opt =
        |k: &str| -> Option<serde_json::Value> { obj.get(k).filter(|x| !x.is_null()).cloned() };
    Ok(Report {
        curlew: version.to_string(),
        service: field("service").as_str().unwrap_or("").to_string(),
        generated_at: field("generated_at").as_i64().unwrap_or(0),
        snapshot_at: field("snapshot_at").as_i64(),
        build: opt("build").and_then(|b| serde_json::from_value(b).ok()),
        reporter: opt("reporter").and_then(|b| serde_json::from_value(b).ok()),
        run: opt("run").and_then(|b| serde_json::from_value(b).ok()),
        facts: opt("facts").filter(|f| f.is_object()),
    })
}

/// A source's failed set against the last run where that source actually
/// ran (§4): keyed by (item, class), so a known item failing for a new
/// reason is new, and an item that leaves and later returns is new again.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SourceDiff {
    pub source: String,
    pub status: String,
    pub failed_count: u64,
    pub truncated: bool,
    /// Failed now, not in the previous run where the source ran.
    pub new: Vec<Item>,
    /// Failed in that previous run, not now.
    pub gone: Vec<Item>,
    /// Failed in both.
    pub same: usize,
    /// The label of the run compared against, if any.
    pub against: Option<String>,
}

/// Compare `run` with the earlier runs (`earlier`, newest first). A source
/// that did not run this time (`nothing_due`, `skipped`, `blocked`) has no
/// diff; a source with no earlier run is compared against nothing, so all
/// its items are new.
pub fn failed_set_diff(run: &Run, earlier: &[Run]) -> Vec<SourceDiff> {
    use std::collections::BTreeSet;
    let mut out = Vec::new();
    for s in &run.sources {
        if NOT_RUN.contains(&s.status.as_str()) {
            continue;
        }
        let prev = earlier.iter().find_map(|r| {
            r.sources
                .iter()
                .find(|p| p.name == s.name && !NOT_RUN.contains(&p.status.as_str()))
                .map(|p| (r.label.clone(), p))
        });
        let now: BTreeSet<&Item> = s.items.iter().collect();
        let before: BTreeSet<&Item> = prev
            .as_ref()
            .map(|(_, p)| p.items.iter().collect())
            .unwrap_or_default();
        out.push(SourceDiff {
            source: s.name.clone(),
            status: s.status.clone(),
            failed_count: s.failed_count,
            truncated: s.truncated,
            new: now.difference(&before).map(|i| (*i).clone()).collect(),
            gone: before.difference(&now).map(|i| (*i).clone()).collect(),
            same: now.intersection(&before).count(),
            against: prev.map(|(l, _)| l),
        });
    }
    out
}

/// Fetch the newest report line over [from, to) (unix ms) for a module's
/// `[report] match` LogsQL filter. `Ok(None)` when no line in the window
/// parses as a report; `Err` when the backend did not answer (a gap).
pub async fn fetch_newest(
    client: &reqwest::Client,
    base: &str,
    filter: &str,
    from: i64,
    to: i64,
) -> Result<Option<(Report, i64)>, String> {
    let (Some(from_s), Some(to_s)) = (bound(from), bound(to)) else {
        return Err("time bounds out of range".into());
    };
    // The newest lines first; the first that parses wins, so an ordinary log
    // line from the same unit never hides the report.
    let query = format!("({filter}) _time:[{from_s}, {to_s}) | sort by (_time desc)");
    let url = format!("{}/select/logsql/query", base.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .query(&[("query", query.as_str()), ("limit", "20")])
        .send()
        .await
        .map_err(|e| format!("logs request failed: {e}"))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| format!("logs body read failed: {e}"))?;
    if !status.is_success() {
        return Err(format!("logs backend returned {status}"));
    }
    for raw in body.lines() {
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(raw.trim()) else {
            continue;
        };
        let Some(msg) = obj.get("_msg").and_then(|m| m.as_str()) else {
            continue;
        };
        let t = obj
            .get("_time")
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp())
            .unwrap_or(0);
        if let Ok(r) = parse(msg) {
            return Ok(Some((r, t)));
        }
    }
    Ok(None)
}

fn bound(ts_ms: i64) -> Option<String> {
    chrono::DateTime::from_timestamp_millis(ts_ms)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"{"curlew":"status/1","service":"shop","generated_at":1790650000,"snapshot_at":1790649700,"build":{"version":"32.29.43","sha":"67dc437028ab","release":"v32"},"reporter":{"reachable":true},"run":{"id":"attempt-4812","label":"2026-09-29","scheduled":true,"started_at":1790649400,"finished_at":1790649700,"stages":[{"name":"ingest","status":"partial"},{"name":"score","status":"blocked"}],"sources":[{"name":"edgar_text","status":"partial","failed_count":2,"truncated":false,"items":[{"item":"P_old","class":"config"},{"item":"VSNT_old","class":"config"}]},{"name":"eodhd_fundamentals","status":"failed","failed_count":1,"truncated":false,"items":[{"item":"*","class":"http_5xx"}]}],"verdict":{"status":"partial","unknown_failures":2,"known_version":"2026-09-29"}},"facts":{"v":"mi/1","stale_names":3,"waiting_orders":23}}"#;

    #[test]
    fn parses_the_contract_example() {
        let r = parse(EXAMPLE).unwrap();
        assert_eq!(r.curlew, "status/1");
        assert_eq!(r.service, "shop");
        assert_eq!(r.snapshot_at, Some(1790649700));
        let build = r.build.as_ref().unwrap();
        assert_eq!(build.version, "32.29.43");
        assert_eq!(build.sha, "67dc437028ab");
        assert_eq!(build.release, "v32");
        // release is optional: a line without it still parses.
        let bare = parse(
            r#"{"curlew":"status/1","service":"s","generated_at":1,"build":{"version":"1.0"}}"#,
        )
        .unwrap();
        assert_eq!(bare.build.as_ref().unwrap().release, "");
        let run = r.run.unwrap();
        assert_eq!(run.id, "attempt-4812");
        assert!(run.scheduled);
        assert_eq!(run.started_at, Some(1790649400));
        assert_eq!(run.finished_at, Some(1790649700));
        assert_eq!(run.sources[1].items[0].item, "*");
        assert_eq!(run.verdict.unwrap().status, "partial");
        assert_eq!(r.facts.unwrap()["v"], "mi/1");
    }

    #[test]
    fn lenient_on_unknown_and_odd_fields() {
        let r = parse(r#"{"curlew":"status/2","generated_at":5,"new_field":1,"run":"not an object","facts":[1]}"#).unwrap();
        assert_eq!(r.curlew, "status/2");
        assert_eq!(r.generated_at, 5);
        assert!(r.run.is_none(), "a malformed run is dropped, not fatal");
        assert!(r.facts.is_none(), "facts must be an object");
        assert!(r.reporter.is_none());
    }

    #[test]
    fn rejects_non_reports_and_long_lines() {
        assert_eq!(
            parse("scheduled pipeline run finished"),
            Err(ParseError::NotAReport)
        );
        assert_eq!(parse(r#"{"curlew":"v1"}"#), Err(ParseError::NotAReport));
        assert_eq!(
            parse(r#"{"event":"mi.health"}"#),
            Err(ParseError::NotAReport)
        );
        let long = format!(
            r#"{{"curlew":"status/1","pad":"{}"}}"#,
            "x".repeat(MAX_LINE)
        );
        assert!(matches!(parse(&long), Err(ParseError::TooLong(_))));
    }

    fn run(label: &str, sources: &[(&str, &str, &[(&str, &str)])]) -> Run {
        Run {
            id: label.into(),
            label: label.into(),
            scheduled: true,
            sources: sources
                .iter()
                .map(|(n, st, items)| Source {
                    name: (*n).into(),
                    status: (*st).into(),
                    failed_count: items.len() as u64,
                    truncated: false,
                    items: items
                        .iter()
                        .map(|(i, c)| Item {
                            item: (*i).into(),
                            class: (*c).into(),
                        })
                        .collect(),
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn diff_against_the_last_run_where_the_source_ran() {
        let d3 = run(
            "d3",
            &[(
                "edgar",
                "partial",
                &[
                    ("P_old", "config"),
                    ("NEW", "http_5xx"),
                    ("VSNT_old", "parse"),
                ],
            )],
        );
        // d2: edgar had nothing due — skipped when looking back.
        let d2 = run("d2", &[("edgar", "nothing_due", &[])]);
        let d1 = run(
            "d1",
            &[(
                "edgar",
                "partial",
                &[("P_old", "config"), ("VSNT_old", "config"), ("GONE", "io")],
            )],
        );
        let diff = failed_set_diff(&d3, &[d2, d1]);
        assert_eq!(diff.len(), 1);
        let e = &diff[0];
        assert_eq!(e.against.as_deref(), Some("d1"));
        assert_eq!(e.same, 1, "P_old/config in both");
        let new: Vec<(&str, &str)> = e
            .new
            .iter()
            .map(|i| (i.item.as_str(), i.class.as_str()))
            .collect();
        assert_eq!(
            new,
            vec![("NEW", "http_5xx"), ("VSNT_old", "parse")],
            "a known item failing for a new reason is new"
        );
        let gone: Vec<&str> = e.gone.iter().map(|i| i.item.as_str()).collect();
        assert_eq!(gone, vec!["GONE", "VSNT_old"]);
    }

    #[test]
    fn contract_version_accepts_only_status_slash_uint() {
        assert_eq!(contract_version("status/1"), Some(1));
        assert_eq!(contract_version("status/0"), Some(0));
        assert_eq!(contract_version("status/01"), Some(1));
        assert_eq!(contract_version("status/x"), None);
        assert_eq!(contract_version("status/"), None);
        assert_eq!(contract_version("2"), None);
        assert_eq!(contract_version("status"), None);
        assert_eq!(contract_version("status/-1"), None);
        assert_eq!(contract_version("status/99999999999"), None);
    }

    #[test]
    fn diff_new_source_is_all_new_even_with_other_history() {
        let earlier = run("d1", &[("other", "failed", &[("P_old", "config")])]);
        let now = run("d2", &[("fresh", "failed", &[("X", "io")])]);
        let diff = failed_set_diff(&now, &[earlier]);
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].source, "fresh");
        assert_eq!(diff[0].against, None, "no earlier run has this source");
        assert_eq!(diff[0].new.len(), 1);
        assert!(diff[0].gone.is_empty() && diff[0].same == 0);
    }

    #[test]
    fn diff_item_that_leaves_and_returns_is_new_again() {
        let d1 = run("d1", &[("s", "failed", &[("X", "io")])]);
        // d2: the source ran but X recovered.
        let d2 = run("d2", &[("s", "ok", &[])]);
        let d3 = run("d3", &[("s", "failed", &[("X", "io")])]);
        let diff = failed_set_diff(&d3, &[d2, d1]);
        assert_eq!(diff[0].against.as_deref(), Some("d2"));
        let new: Vec<(&str, &str)> = diff[0]
            .new
            .iter()
            .map(|i| (i.item.as_str(), i.class.as_str()))
            .collect();
        assert_eq!(new, vec![("X", "io")], "a returning failure is new again");
        assert!(diff[0].gone.is_empty() && diff[0].same == 0);
    }

    #[test]
    fn diff_skips_sources_that_did_not_run_and_handles_no_history() {
        let now = run(
            "d2",
            &[("a", "blocked", &[]), ("b", "failed", &[("*", "http_5xx")])],
        );
        let diff = failed_set_diff(&now, &[]);
        assert_eq!(diff.len(), 1, "blocked has no diff");
        assert_eq!(diff[0].source, "b");
        assert_eq!(diff[0].against, None);
        assert_eq!(diff[0].new.len(), 1);
    }
}
