use std::collections::HashMap;
use std::sync::Arc;

use serde::Serialize;

use crate::db::{Entity, Silence};
pub use crate::prom::Sample;

/// one label value's line of a label-dimensioned
/// panel (`top_n_by`); the "other" line (the per-timestamp sum of the
/// series that missed the top N) rides under that label.
#[derive(Debug, Clone, Serialize)]
pub struct Line {
    pub label: String,
    pub points: Vec<Sample>,
}

/// A downsampled series the UI renders. The poller owns all downsampling;
/// the browser never sees more than `max_points` values.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PanelSeries {
    pub points: Vec<Sample>,
    /// Optional threshold line (SLO objective / comfort line).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f64>,
    /// Optional threshold label, e.g. "objective 800 ms".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold_label: Option<String>,
    /// Deploy ticks: (ts, label).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deploys: Vec<(f64, String)>,
    /// compare ghost: the previous day's series (unix ts unchanged,
    /// i.e. 24 h older than `points`); the client plots each sample at
    /// ts + 86400 so the same window aligns under the current one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ghost: Vec<Sample>,
    /// the per-label lines of a `top_n_by` panel (top N by latest
    /// value, largest first, plus "other"); empty for the single-series
    /// panels, which serialise exactly as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<Line>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Panel {
    pub id: String,
    pub title: String,
    pub unit: String,
    /// Current (latest) value for the card header.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<f64>,
    /// ok | warn | bad | "" — semantic colour for the value.
    pub tone: String,
    pub series: PanelSeries,
    /// not queried this pass, the query budget ran out first. The
    /// card stays and says so; it is never drawn as empty.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left_out: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct EntitySnapshot {
    pub entity: Entity,
    /// Layer -> panels. Phase 1: "overview" only.
    pub panels: Vec<Panel>,
    /// 24 h burn/health band for the scrub track (services with SLOs in
    /// phase 2; in phase 1 a generic "activity" series).
    pub track: Vec<Sample>,
    pub stale: bool,
    /// when the entity's telemetry was last produced (unix s), for
    /// services with their own produced-at clock (ARCH D12).
    #[serde(default)]
    pub produced_at: Option<i64>,
    /// the run view of a `scheduled` service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<ScheduleView>,
    /// window SLOs on this entity.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slos: Vec<SloView>,
    /// ratio SLOs on this entity (SLO_RATIO §4: the card's
    /// budget left / exhausted in / bad requests last 1 h).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ratio_slos: Vec<RatioSloView>,
    /// the entity page's Units
    /// card. `None` when the pass's unit data is a gap — a gap never
    /// reads as "all running".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub units: Option<UnitsView>,
    /// the entity page's Jobs card — one row per
    /// declared job. A job whose last_success query failed or was
    /// budget-skipped leaves no row: a gap never reads as "on time".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<JobRow>,
}

/// one Jobs-card row — the job's sentence; `warn`
/// while the job is overdue or its last success was not verified.
#[derive(Debug, Clone, Default, Serialize, serde::Deserialize, PartialEq)]
pub struct JobRow {
    pub sentence: String,
    pub warn: bool,
}

/// what the Units card shows —
/// a service's matched units and expected timers on its host, or the
/// host's failed units. Built from the same data the units rules read.
#[derive(Debug, Clone, Default, Serialize, serde::Deserialize, PartialEq)]
pub struct UnitsView {
    /// "all running", "1 failed", "1 overdue" or "N problems".
    pub status: String,
    /// "good", "bad" (any unit failed) or "warn" (only timers overdue
    /// or never fired).
    pub tone: String,
    /// One sentence per problem; empty when all is well.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<String>,
    /// The one-line all-well sentence ("shop's units are
    /// running and its timers are on time", "No failed units").
    pub summary: String,
}

/// a window SLO's state over its counted days.
#[derive(Debug, Clone, Default, Serialize, serde::Deserialize, PartialEq)]
pub struct SloView {
    pub id: String,
    pub objective: String,
    /// Days counted so far (≤ window; fewer while history accumulates).
    pub counted: u32,
    pub good: u32,
    pub bad: u32,
    pub allowed_bad: u32,
    pub window_days: u32,
    /// First counted local date ("2026-09-25"), when fewer than the window.
    pub since: Option<String>,
    /// Bad local dates, newest first.
    pub bad_days: Vec<String>,
    /// the SLO's display note, while it applies.
    pub note: Option<String>,
}

/// one ratio SLO's card stats, from the pass's
/// `ratio_slo_eval` readings. A gap leaves the numbers None and the tone
/// neutral: a data gap never reads as healthy.
#[derive(Debug, Clone, Default, Serialize, serde::Deserialize, PartialEq)]
pub struct RatioSloView {
    pub id: String,
    pub objective: String,
    /// "bad" (a pair breached), "good" (every window clear) or "" (neutral:
    /// any window unreadable, or the check was budget-skipped).
    pub tone: String,
    /// Share of the budget left over its window (negative when overspent).
    pub budget_left: Option<f64>,
    /// Seconds until the budget runs out at the 1 h burn.
    pub exhausted_in: Option<f64>,
    /// Bad requests in the last hour.
    pub bad_1h: Option<f64>,
}

/// what a scheduled service's card shows.
#[derive(Debug, Clone, Default, Serialize, serde::Deserialize, PartialEq)]
pub struct ScheduleView {
    pub last_run_at: Option<i64>,
    pub duration_s: Option<f64>,
    pub budget_s: Option<f64>,
    pub next_run_at: Option<i64>,
    pub armed: Option<bool>,
    /// (stage, status) in run order as the series lists them: ok | skipped | failed | partial.
    pub stages: Vec<(String, String)>,
    /// (source, age in seconds), stalest first.
    pub sources: Vec<(String, i64)>,
    pub fresh_within_s: i64,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum BackendStatus {
    Ok,
    Stale,
    Down,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackendHealth {
    pub name: String,
    pub url: String,
    pub status: BackendStatus,
    /// Age in seconds of the newest sample, if known.
    pub sample_age_secs: Option<i64>,
    pub last_check: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Feed row, composed per DESIGN §4 in the narration layer (D8).
pub use crate::narrate::FeedItem;

/// a rule instance the pass could not query because the query budget
/// ran out first. Shown on /alerts as a sentence, not only in the log.
#[derive(Debug, Clone, Serialize)]
pub struct SkippedRule {
    pub rule_id: String,
    pub entity: String,
    /// The sentence the UI shows: "…was not checked: the query budget (N per pass) ran out".
    pub summary: String,
}

/// Everything the UI can render without hitting a backend.
#[derive(Debug, Clone, Serialize, Default)]
pub struct Snapshot {
    pub generated_at: i64,
    /// self-metrics (served at /metrics): wall time of the last
    /// completed pass, its duration and its Prometheus query count.
    #[serde(default)]
    pub pass_duration_ms: u64,
    #[serde(default)]
    pub pass_queries: u64,
    /// queries this pass would have issued at full budget — what was
    /// issued plus the panels and rules the cap skipped. The pin cost check
    /// compares against demand, not the capped `pass_queries`.
    #[serde(default)]
    pub pass_demand: u64,
    /// rule instances the budget cap skipped this pass.
    #[serde(default)]
    pub rules_skipped: Vec<SkippedRule>,
    pub entities: Vec<EntitySnapshot>,
    pub feed: Vec<FeedItem>,
    pub alert_states: HashMap<String, AlertStateView>,
    pub backends: Vec<BackendHealth>,
    pub silences: Vec<Silence>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AlertStateView {
    pub rule_id: String,
    pub entity: String,
    pub state: String,
    pub since: i64,
    pub summary: String,
    pub description: String,
    pub value: Option<f64>,
    pub severity: String,
}

/// Shared in-memory cache. The poller replaces the whole snapshot each
/// pass; readers (UI) take an immutable Arc.
#[derive(Clone)]
pub struct Cache {
    inner: Arc<std::sync::RwLock<std::sync::Arc<Snapshot>>>,
    /// the web tells the poller to run a pass now (a pin or hide was
    /// just made), so a new card appears in a second, not on the next tick.
    pub wake: Arc<tokio::sync::Notify>,
}

impl Cache {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(std::sync::RwLock::new(Arc::new(Snapshot::default()))),
            wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub fn publish(&self, snap: Snapshot) {
        *self
            .inner
            .write()
            .expect("poisoned only if another thread panicked") = Arc::new(snap);
    }

    pub fn get(&self) -> Arc<Snapshot> {
        let g = self
            .inner
            .read()
            .expect("poisoned only if another thread panicked");
        Arc::clone(&g)
    }
}

/// LTTB-ish downsampling: keep first/last, bucket-max for the rest. Good
/// enough for monitoring sparklines where peaks matter more than shape.
pub fn downsample(points: &[Sample], max_points: usize) -> Vec<Sample> {
    if points.len() <= max_points {
        return points.to_vec();
    }
    let mut out: Vec<Sample> = Vec::with_capacity(max_points);
    out.push(points[0]);
    let inner = max_points.saturating_sub(2);
    if inner > 0 {
        // Buckets over the interior; keep the per-bucket peak.
        let span = points.len() - 2;
        let bucket = span as f64 / inner as f64;
        for b in 0..inner {
            let lo = 1 + (b as f64 * bucket) as usize;
            let hi = std::cmp::max(lo + 1, 1 + ((b + 1) as f64 * bucket) as usize);
            let slice = &points[lo..std::cmp::min(hi, points.len() - 1)];
            if let Some(p) = slice
                .iter()
                .max_by(|a, b| a.v.partial_cmp(&b.v).unwrap_or(std::cmp::Ordering::Equal))
            {
                out.push(*p);
            }
        }
    }
    out.push(*points.last().expect("non-empty: len > max_points above"));
    out
}

/// the per-timestamp sum of a set of series (same evaluation grid);
/// a non-finite sample is a gap, not data.
pub fn sum_per_ts(series: &[Vec<Sample>]) -> Vec<Sample> {
    fold_per_ts(series, |a, b| a + b)
}

/// The largest value per timestamp across series (a non-finite sample is a gap).
pub fn max_per_ts(series: &[Vec<Sample>]) -> Vec<Sample> {
    fold_per_ts(series, f64::max)
}

fn fold_per_ts(series: &[Vec<Sample>], f: fn(f64, f64) -> f64) -> Vec<Sample> {
    let mut all: Vec<Sample> = series
        .iter()
        .flatten()
        .filter(|s| s.v.is_finite())
        .copied()
        .collect();
    all.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    let mut out: Vec<Sample> = Vec::new();
    for p in all {
        match out.last_mut() {
            Some(l) if l.ts == p.ts => l.v = f(l.v, p.v),
            _ => out.push(p),
        }
    }
    out
}

/// collapse a label-dimensioned panel's series
/// into its lines. At most `cap` series are considered — the `cap` with
/// the largest latest finite value — and the top `top_n` of those are
/// returned as lines, largest first; the rest are summed per timestamp
/// into one line labelled "other" (omitted when there is no rest). Series
/// with no finite sample rank last. The second return reports whether the
/// cap dropped series, so the caller can log it once.
pub fn rank_lines(series: &[(String, Vec<Sample>)], top_n: usize, cap: usize) -> (Vec<Line>, bool) {
    let latest = |pts: &[Sample]| {
        pts.iter()
            .rev()
            .find(|s| s.v.is_finite())
            .map(|s| s.v)
            .unwrap_or(f64::NEG_INFINITY)
    };
    let capped = series.len() > cap;
    let mut kept: Vec<&(String, Vec<Sample>)> = series.iter().collect();
    kept.sort_by(|a, b| latest(&b.1).total_cmp(&latest(&a.1)));
    if capped {
        kept.truncate(cap);
    }
    let mut lines: Vec<Line> = Vec::with_capacity(kept.len().min(top_n).saturating_add(1));
    for (label, pts) in kept.iter().take(top_n) {
        lines.push(Line {
            label: label.clone(),
            points: pts.clone(),
        });
    }
    let rest: Vec<Vec<Sample>> = kept.iter().skip(top_n).map(|(_, p)| p.clone()).collect();
    if !rest.is_empty() {
        lines.push(Line {
            label: "other".into(),
            points: sum_per_ts(&rest),
        });
    }
    (lines, capped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pts(n: usize, fn_: impl Fn(usize) -> f64) -> Vec<Sample> {
        (0..n)
            .map(|i| Sample {
                ts: i as f64,
                v: fn_(i),
            })
            .collect()
    }

    #[test]
    fn downsample_keeps_peaks_and_endpoints() {
        let p = pts(1000, |i| if i == 500 { 1000.0 } else { 1.0 });
        let d = downsample(&p, 50);
        assert_eq!(d.len(), 50);
        assert!(d.iter().any(|s| s.v == 1000.0));
        assert_eq!(d[0].ts, 0.0);
        assert_eq!(d.last().unwrap().ts, 999.0);
    }

    #[test]
    fn downsample_passthrough_when_small() {
        let p = pts(10, |i| i as f64);
        assert_eq!(downsample(&p, 50), p);
    }

    #[test]
    fn rank_lines_caps_sixty_to_fifty_top_eight_plus_other() {
        let series = (0..60)
            .map(|i| (format!("s{i}"), pts(3, |_| 60.0 - i as f64)))
            .collect::<Vec<_>>();
        let (lines, capped) = rank_lines(&series, 8, 50);
        assert!(capped, "60 > cap 50");
        assert_eq!(
            lines.len(),
            9,
            "top 8 plus other, got {:?}",
            lines.iter().map(|l| &l.label).collect::<Vec<_>>()
        );
        for (n, l) in lines.iter().take(8).enumerate() {
            assert_eq!(l.label, format!("s{n}"), "largest latest value first");
            let v = 60.0 - n as f64;
            assert_eq!(
                l.points,
                vec![
                    Sample { ts: 0.0, v },
                    Sample { ts: 1.0, v },
                    Sample { ts: 2.0, v }
                ]
            );
        }
        let other = &lines[8];
        assert_eq!(other.label, "other");
        // other = the 42 series ranked 9..50, values 52…11: sum 1323 at every ts.
        assert_eq!(
            other.points,
            vec![
                Sample { ts: 0.0, v: 1323.0 },
                Sample { ts: 1.0, v: 1323.0 },
                Sample { ts: 2.0, v: 1323.0 }
            ]
        );
    }

    #[test]
    fn rank_lines_no_other_when_top_n_covers_all() {
        let series: Vec<(String, Vec<Sample>)> = (0..3)
            .map(|i| (format!("a{i}"), pts(2, |_| i as f64)))
            .collect();
        let (lines, capped) = rank_lines(&series, 8, 50);
        assert!(!capped);
        assert_eq!(
            lines.iter().map(|l| l.label.clone()).collect::<Vec<_>>(),
            vec!["a2", "a1", "a0"]
        );
    }

    #[test]
    fn rank_lines_other_sums_per_timestamp_and_ignores_gaps() {
        // Two series with disjoint timestamps: "other" holds each one's own ts.
        let series = vec![
            ("big".into(), pts(3, |_| 10.0)),
            (
                "a".into(),
                vec![Sample { ts: 0.0, v: 1.0 }, Sample { ts: 2.0, v: 4.0 }],
            ),
            (
                "b".into(),
                vec![Sample { ts: 0.0, v: 2.0 }, Sample { ts: 1.0, v: 0.5 }],
            ),
        ];
        let (lines, _) = rank_lines(&series, 1, 50);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].label, "big");
        assert_eq!(lines[1].label, "other");
        assert_eq!(
            lines[1].points,
            vec![
                Sample { ts: 0.0, v: 3.0 },
                Sample { ts: 1.0, v: 0.5 },
                Sample { ts: 2.0, v: 4.0 }
            ]
        );
    }

    #[test]
    fn rank_lines_series_without_finite_samples_ranks_last() {
        let series = vec![
            (
                "nan".into(),
                vec![
                    Sample {
                        ts: 0.0,
                        v: f64::NAN,
                    },
                    Sample {
                        ts: 1.0,
                        v: f64::NAN,
                    },
                ],
            ),
            ("ok".into(), pts(2, |_| 1.0)),
        ];
        let (lines, _) = rank_lines(&series, 1, 50);
        assert_eq!(
            lines[0].label, "ok",
            "a finite series outranks an all-NaN one"
        );
        assert_eq!(lines[1].label, "other");
        assert_eq!(
            lines[1].points,
            vec![],
            "the all-NaN series contributes nothing to other"
        );
    }
}
