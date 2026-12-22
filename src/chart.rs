//! SVG chart renderer (ARCHITECTURE D11, DESIGN §2).
//!
//! One function emits the mark table for entity cards (first paint, axes on)
//! and for sparklines (home feed/list, axes off). The client re-renders the
//! same marks from the embedded JSON on scrub (`assets/app.js`, `chartSvg`);
//! keep the two in step. Colours are always CSS classes over `var(--…)` so a
//! theme toggle recolors charts with no re-render.

use crate::cache::{downsample, Line, Panel, PanelSeries};
use crate::prom::Sample;

/// Fixed design geometry; the viewBox scales in the browser until the client
/// re-renders at the measured width.
const W: f64 = 600.0;
const H: f64 = 120.0;
/// One day in seconds: the ghost series carries previous-day timestamps and
/// is plotted shifted forward so it sits under the same window.
const DAY: f64 = 86400.0;
/// Width of one 12 px mono glyph in viewBox units (for label fitting).
const GLYPH: f64 = 7.3;

pub struct ChartSpec<'a> {
    pub series: &'a PanelSeries,
    pub unit: &'a str,
    /// ok | warn | bad | "" — semantic line colour.
    pub tone: &'a str,
    /// Window [from, to] and cursor position, unix seconds.
    pub from: f64,
    pub to: f64,
    pub cur: f64,
    /// Draw axis labels (max/min left, times bottom). Off for sparklines.
    pub axes: bool,
    /// Accessible name ("cpu temperature chart, 21:42 to 03:42, now 71.7 °C");
    /// set for entity cards, off for sparklines (they are aria-hidden).
    pub label: Option<String>,
}

/// the base stroke opacity of each line of a
/// label-dimensioned panel — the largest series at 1.0, stepping to 0.35
/// for the last of the top-N (shades of one accent, never new hues); the
/// "other" series draws full ghost. Rounded to 2 dp so Rust, the client
/// and the legend swatch agree.
pub fn line_opacities(lines: &[Line]) -> Vec<f64> {
    let n = lines.iter().filter(|l| l.label != "other").count();
    let mut k = 0usize;
    lines
        .iter()
        .map(|l| {
            if l.label == "other" {
                return 1.0;
            }
            let op = if n <= 1 {
                1.0
            } else {
                (1.0 - 0.65 * k as f64 / (n - 1) as f64).max(0.35)
            };
            k += 1;
            (op * 100.0).round() / 100.0
        })
        .collect()
}

/// Render one chart as an inline SVG string. Empty string when the window
/// holds no finite samples.
pub fn chart(spec: &ChartSpec) -> String {
    let pts: Vec<(f64, f64)> = spec
        .series
        .points
        .iter()
        .filter(|p| p.v.is_finite() && p.ts >= spec.from && p.ts <= spec.to)
        .map(|p| (p.ts, p.v))
        .collect();
    if pts.is_empty() || spec.to <= spec.from {
        return String::new();
    }

    // a lines panel scales to its lines (plus the threshold), never
    // to the sum — points is the card value and would squash every line.
    let has_lines = !spec.series.lines.is_empty();
    let data_max: f64 = if has_lines {
        spec.series.lines.iter().fold(f64::NEG_INFINITY, |m, l| {
            m.max(
                l.points
                    .iter()
                    .filter(|p| p.v.is_finite() && p.ts >= spec.from && p.ts <= spec.to)
                    .map(|p| p.v)
                    .fold(f64::NEG_INFINITY, f64::max),
            )
        })
    } else {
        pts.iter()
            .map(|(_, v)| *v)
            .fold(f64::NEG_INFINITY, f64::max)
    };
    let data_min: f64 = if has_lines {
        spec.series.lines.iter().fold(f64::INFINITY, |m, l| {
            m.min(
                l.points
                    .iter()
                    .filter(|p| p.v.is_finite() && p.ts >= spec.from && p.ts <= spec.to)
                    .map(|p| p.v)
                    .fold(f64::INFINITY, f64::min),
            )
        })
    } else {
        pts.iter().map(|(_, v)| *v).fold(f64::INFINITY, f64::min)
    };
    let thr = spec.series.threshold.filter(|t| t.is_finite());
    let (lo, hi) = y_range(data_min, data_max, thr, spec.unit);
    // The y labels sit inside the plot, top-left and bottom-left, over a
    // halo in the card colour (owner, 2026-10-01): no left gutter, so on a
    // phone the plot gets the full width. Same rule in app.js.
    // A zero-based chart labels its data top (the 10 % headroom is not a value).
    let top = if zero_based(spec.unit) { hi / 1.1 } else { hi };
    let (lab_max, lab_min) = (fmt_axis(top, spec.unit), fmt_axis(lo, spec.unit));
    let (pl, pr, pt, pb) = if spec.axes {
        (8.0, 8.0, 8.0, 18.0)
    } else {
        (2.0, 2.0, 4.0, 4.0)
    };
    let span = (spec.to - spec.from).max(1.0);
    let x = |t: f64| pl + ((t - spec.from) / span) * (W - pl - pr);
    let y = |v: f64| pt + (1.0 - (v - lo) / (hi - lo)) * (H - pt - pb);

    let mut line = String::new();
    for (i, (t, v)) in pts.iter().enumerate() {
        line.push_str(&format!(
            "{}{:.1},{:.1} ",
            if i == 0 { 'M' } else { 'L' },
            x(*t),
            y(*v)
        ));
    }
    let area = format!(
        "{line}L{:.1},{:.1} L{:.1},{:.1} Z",
        x(spec.to),
        y(lo),
        x(spec.from),
        y(lo)
    );

    let mut g = String::new();

    // Objective: dashed line, labelled (axes only). The y labels a nearby
    // threshold label replaces (it carries a number).
    let (mut show_max, mut show_min) = (true, true);
    if let Some(thr) = thr.filter(|t| *t >= lo && *t <= hi) {
        let ty = y(thr);
        g.push_str(&format!(
            r#"<line class="obj" x1="{pl:.1}" x2="{re:.1}" y1="{ty:.1}" y2="{ty:.1}"/>"#,
            pl = pl,
            re = W - pr,
        ));
        if spec.axes {
            // The threshold names its number ("comfort line 68.0 °C") and sits
            // at the left, clear of the live cursor at the right edge.
            let label = format!(
                "{} {}",
                spec.series
                    .threshold_label
                    .as_deref()
                    .unwrap_or("objective"),
                fmt_axis(thr, spec.unit)
            );
            let ly = if ty - 3.0 < pt + 12.0 {
                ty + 13.0
            } else {
                ty - 3.0
            };
            show_max = (ly - (pt + 12.0)).abs() >= 14.0;
            show_min = (ly - (H - pb - 4.0)).abs() >= 14.0;
            g.push_str(&format!(
                r#"<text class="objlab" x="{:.1}" y="{:.1}">{}</text>"#,
                pl + 4.0,
                ly,
                esc(&label)
            ));
        }
    }

    // Deploy ticks: dashed verticals; the label sits in the time row at the
    // tick's foot (the owner 1 Nov), so the top of the plot holds only
    // the axis value. Labels never overlap: of two that would, the later
    // stays (the earlier's tick keeps its name as a hover title). A start
    // or end time a label touches is left out.
    let mut labels = String::new();
    let mut placed: Vec<(f64, f64)> = Vec::new();
    let mut ticks: Vec<&(f64, String)> = spec
        .series
        .deploys
        .iter()
        .filter(|(dt, _)| dt.is_finite() && *dt >= spec.from && *dt <= spec.to)
        .collect();
    ticks.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (dt, dl) in ticks {
        let dx = x(*dt);
        let be = H - pb;
        if !spec.axes {
            g.push_str(&format!(
                r#"<line class="deploy" x1="{dx:.1}" x2="{dx:.1}" y1="{pt:.1}" y2="{be:.1}"/>"#
            ));
            continue;
        }
        g.push_str(&format!(
            r#"<line class="deploy" x1="{dx:.1}" x2="{dx:.1}" y1="{pt:.1}" y2="{be:.1}"><title>{} · {}</title></line>"#,
            esc(dl),
            crate::narrate::clock(*dt as i64),
        ));
        // a deploy near the right edge labels to its left.
        let tw = GLYPH * dl.chars().count() as f64;
        let (lx, anchor, l, r) = if dx + 3.0 + tw > W - pr {
            (dx - 3.0, "end", dx - 3.0 - tw, dx - 3.0)
        } else {
            (dx + 3.0, "start", dx + 3.0, dx + 3.0 + tw)
        };
        if placed.iter().any(|b| l < b.1 + 6.0 && r + 6.0 > b.0) {
            continue;
        }
        placed.push((l, r));
        labels.push_str(&format!(
            r#"<text class="deplab" x="{lx:.1}" y="{:.1}" text-anchor="{anchor}">{}</text>"#,
            H - 3.0,
            esc(dl)
        ));
    }
    let time_free = |l: f64, r: f64| !placed.iter().any(|b| l < b.1 + 6.0 && r + 6.0 > b.0);
    let show_from = time_free(x(spec.from), x(spec.from) + GLYPH * 5.0);
    let show_to = time_free(x(spec.to) - GLYPH * 5.0, x(spec.to));

    // Compare ghost: dashed previous-day series, same window. It is
    // neutral context and never moves the y scale. A lines panel skips it:
    // the ghost is the *sum's* history and would mix with per-label lines.
    if !has_lines && !spec.series.ghost.is_empty() {
        let gpts: Vec<(f64, f64)> = spec
            .series
            .ghost
            .iter()
            .filter(|p| p.v.is_finite())
            .map(|p| (p.ts + DAY, p.v))
            .filter(|(t, _)| *t >= spec.from && *t <= spec.to)
            .collect();
        if gpts.len() > 1 {
            let mut gl = String::new();
            for (i, (t, v)) in gpts.iter().enumerate() {
                gl.push_str(&format!(
                    "{}{:.1},{:.1} ",
                    if i == 0 { 'M' } else { 'L' },
                    x(*t),
                    y(*v)
                ));
            }
            g.push_str(&format!("<path class=\"gline\" d=\"{gl}\"/>"));
        }
    }

    if has_lines {
        // the top-N label values as stepped accent
        // shades, "other" as the ghost. No area fill; the summed line is
        // not drawn (it stays the card value and the spark). data-label
        // links each path to its legend item (the client's
        // tap-to-highlight); labels are untrusted, so escaped.
        let ops = line_opacities(&spec.series.lines);
        for (i, l) in spec.series.lines.iter().enumerate() {
            let lpts: Vec<(f64, f64)> = l
                .points
                .iter()
                .filter(|p| p.v.is_finite() && p.ts >= spec.from && p.ts <= spec.to)
                .map(|p| (p.ts, p.v))
                .collect();
            if lpts.is_empty() {
                continue;
            }
            let mut ld = String::new();
            for (j, (t, v)) in lpts.iter().enumerate() {
                ld.push_str(&format!(
                    "{}{:.1},{:.1} ",
                    if j == 0 { 'M' } else { 'L' },
                    x(*t),
                    y(*v)
                ));
            }
            if l.label == "other" {
                g.push_str(&format!(
                    r#"<path class="lother" data-label="{}" data-op="1" d="{ld}"/>"#,
                    esc(&l.label)
                ));
            } else {
                g.push_str(&format!(
                    r#"<path class="lline" data-label="{}" data-op="{:.2}" stroke-opacity="{:.2}" d="{ld}"/>"#,
                    esc(&l.label),
                    ops[i],
                    ops[i]
                ));
            }
        }
    } else {
        g.push_str(&format!("<path class=\"area\" d=\"{area}\"/>"));
        g.push_str(&format!("<path class=\"line\" d=\"{line}\"/>"));
    }

    // Cursor: solid line + dot at the value (last sample at or before cur).
    // A lines panel keeps the cursor line only: there is no summed line to
    // dot, and the sum sits off its scale.
    let cx = x(spec.cur.clamp(spec.from, spec.to));
    g.push_str(&format!(
        r#"<line class="cursor" x1="{:.1}" x2="{:.1}" y1="{pt:.1}" y2="{be:.1}"/>"#,
        cx,
        cx,
        pt = pt,
        be = H - pb
    ));
    if !has_lines {
        let cv = pts
            .iter()
            .rev()
            .find(|(t, _)| *t <= spec.cur)
            .map(|(_, v)| *v)
            .unwrap_or_else(|| pts[0].1);
        g.push_str(&format!(
            r#"<circle class="curdot" cx="{:.1}" cy="{:.1}" r="3.5"/>"#,
            cx,
            y(cv)
        ));
    }

    if spec.axes {
        // a box under each y label, so a line along it can't show
        // between the glyphs.
        let mut ylab = |y: f64, lab: &str| {
            g.push_str(&format!(
                r#"<rect class="ylbg" x="{:.1}" y="{:.1}" width="{:.1}" height="13"/><text class="ax yl" x="{:.1}" y="{y:.1}">{lab}</text>"#,
                pl + 2.0,
                y - 10.0,
                lab.chars().count() as f64 * GLYPH + 4.0,
                pl + 4.0,
            ));
        };
        if show_max {
            ylab(pt + 12.0, &lab_max);
        }
        if show_min {
            ylab(H - pb - 4.0, &lab_min);
        }
        if show_from {
            g.push_str(&format!(
                r#"<text class="ax" x="{:.1}" y="{:.1}">{}</text>"#,
                x(spec.from),
                H - 3.0,
                fmt_time(spec.from)
            ));
        }
        if show_to {
            g.push_str(&format!(
                r#"<text class="ax" x="{:.1}" y="{:.1}" text-anchor="end">{}</text>"#,
                x(spec.to),
                H - 3.0,
                fmt_time(spec.to)
            ));
        }
    }
    g.push_str(&labels);

    let tone_cls = match spec.tone {
        "bad" => " tone-bad",
        "warn" => " tone-warn",
        "good" => " tone-good",
        _ => "",
    };
    // axes charts carry an accessible name; sparklines are
    // decorative (the row's text carries the value) and stay hidden.
    let a11y = if spec.axes {
        match &spec.label {
            Some(l) => format!(" role=\"img\" aria-label=\"{}\"", esc(l)),
            None => " role=\"img\"".to_string(),
        }
    } else {
        " aria-hidden=\"true\"".to_string()
    };
    format!(r#"<svg class="chart{tone_cls}" viewBox="0 0 {W:.0} {H:.0}"{a11y}>{g}</svg>"#)
}

/// Sparkline for home feed items and entity rows: the entity's primary panel,
/// the 24 h ending at `at`, downsampled to ≤ 100 points, axes off.
pub fn spark(panels: &[Panel], at: i64) -> String {
    let Some(p) = panels.iter().find(|p| p.series.points.len() > 1) else {
        return String::new();
    };
    let pts = &p.series.points;
    let t0 = pts.first().expect("len > 1 above").ts;
    let t1 = pts.last().expect("len > 1 above").ts;
    let cur = (at as f64).clamp(t0, t1);
    let to = cur;
    let from = t0.max(to - 86400.0);
    let window: Vec<Sample> = pts
        .iter()
        .filter(|s| s.ts >= from && s.ts <= to)
        .copied()
        .collect();
    let series = PanelSeries {
        points: downsample(&window, 100),
        // The parent's ghost already covers the day before `points`;
        // chart() filters it to the spark's own window.
        ghost: p.series.ghost.clone(),
        threshold: p.series.threshold,
        threshold_label: p.series.threshold_label.clone(),
        deploys: p.series.deploys.clone(),
        // the spark is the summed series only; lines are the
        // main chart's.
        lines: vec![],
    };
    chart(&ChartSpec {
        series: &series,
        unit: &p.unit,
        tone: &p.tone,
        from,
        to,
        cur,
        axes: false,
        label: None,
    })
}

/// Sizes, counts and durations against a budget read from zero; everything
/// else (°C, %, rates, latencies) is a gauge whose change is the story
/// (owner, 2026-10-02). Same list in app.js.
fn zero_based(unit: &str) -> bool {
    matches!(unit, "" | "B" | "KB" | "MB" | "GB" | "TB" | "min")
}

/// The y range: zero-based units from 0 to 10 % over the top (at least 1);
/// gauges fit their data with the threshold included, padded 10 %, never
/// narrower than 5 % of the top or 1 unit (so noise is not magnified), and
/// never below 0 when the data is not.
pub fn y_range(dmin: f64, dmax: f64, thr: Option<f64>, unit: &str) -> (f64, f64) {
    let (mut lo, mut hi) = (dmin, dmax);
    if let Some(t) = thr {
        lo = lo.min(t);
        hi = hi.max(t);
    }
    if !lo.is_finite() || !hi.is_finite() {
        return (0.0, 1.0);
    }
    if zero_based(unit) {
        return (0.0, (hi.max(0.0) * 1.1).max(1.0));
    }
    let min_span = (hi.abs() * 0.05).max(1.0);
    let span = hi - lo;
    if span < min_span {
        let extra = (min_span - span) / 2.0;
        lo -= extra;
        hi += extra;
    }
    let pad = (hi - lo) * 0.1;
    let floor = if dmin >= 0.0 { 0.0 } else { f64::NEG_INFINITY };
    let lo2 = (lo - pad).max(floor);
    (lo2, hi + pad + (lo2 - (lo - pad)))
}

/// Axis value formatting: compact, unit-aware.
fn fmt_axis(v: f64, unit: &str) -> String {
    if unit == "ms" && v >= 1000.0 {
        return format!("{:.1} s", v / 1000.0);
    }
    let s = if v.abs() >= 100.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    };
    if unit.is_empty() {
        s
    } else {
        format!("{s} {unit}")
    }
}

/// Bare HH:MM in the display zone (axis ticks stay bare —
/// the client re-renders in the browser's zone, which matches for a viewer
/// in `[ui] timezone`).
fn fmt_time(ts: f64) -> String {
    crate::narrate::clock_fmt(ts as i64, "%H:%M")
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
