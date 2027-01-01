// Unit tests for the SVG chart renderer. The acceptance bar is that
// the emitted markup contains every mark from DESIGN §2, uses CSS classes
// (never inline colours) so a theme toggle recolors with no re-render, and
// degrades cleanly on empty / non-finite input.
#[path = "mods/cache.rs"]
mod cache;
#[path = "mods/chart.rs"]
mod chart;
#[path = "mods/db.rs"]
mod db;
#[path = "mods/narrate.rs"]
mod narrate;
#[path = "mods/prom.rs"]
mod prom;

use cache::{Panel, PanelSeries};
use chart::{chart, line_opacities, spark, ChartSpec};
use prom::Sample;

fn series(points: Vec<Sample>) -> PanelSeries {
    PanelSeries {
        points,
        threshold: Some(800.0),
        threshold_label: Some("objective 800 ms".into()),
        deploys: vec![(1000.0, "v1.2.3".into())],
        ghost: vec![],
        lines: vec![],
    }
}

fn panel(s: PanelSeries) -> Panel {
    Panel {
        left_out: false,
        id: "p95".into(),
        title: "p95".into(),
        unit: "ms".into(),
        current: Some(900.0),
        tone: "".into(),
        series: s,
    }
}

fn spec(s: &PanelSeries) -> ChartSpec<'_> {
    ChartSpec {
        series: s,
        unit: "ms",
        tone: "",
        from: 0.0,
        to: 2000.0,
        cur: 1500.0,
        axes: true,
        label: None,
    }
}

#[test]
fn ghost_series_plots_previous_day_dashed() {
    // Window is the 2000 s after one day; the live series sits in it and the
    // ghost series carries the same shape one day earlier (ts in 0..2000),
    // so chart() must shift it forward and draw it under the window.
    let day = 86400.0;
    let pts: Vec<Sample> = (0..21)
        .map(|i| Sample {
            ts: day + i as f64 * 100.0,
            v: (i % 10 + 1) as f64,
        })
        .collect();
    let ghost: Vec<Sample> = (0..21)
        .map(|i| Sample {
            ts: i as f64 * 100.0,
            v: (i % 10 + 1) as f64 + 0.5,
        })
        .collect();
    let s = PanelSeries {
        points: pts,
        ghost,
        threshold: None,
        threshold_label: None,
        deploys: vec![],
        lines: vec![],
    };
    let spec = ChartSpec {
        series: &s,
        unit: "",
        tone: "",
        from: day,
        to: day + 2000.0,
        cur: day + 1500.0,
        axes: true,
        label: None,
    };
    let out = chart(&spec);
    assert!(out.contains("class=\"gline\""), "ghost path missing: {out}");
    // the ghost is drawn before (under) the live line and area
    let g = out.find("gline").unwrap();
    let l = out.find("class=\"line\"").unwrap();
    assert!(g < l);

    // Ghost one day further back falls outside the shifted window: no path.
    let s2 = PanelSeries {
        points: s.points.clone(),
        ghost: vec![Sample { ts: -100.0, v: 1.0 }, Sample { ts: -50.0, v: 2.0 }],
        threshold: None,
        threshold_label: None,
        deploys: vec![],
        lines: vec![],
    };
    let out2 = chart(&ChartSpec {
        series: &s2,
        unit: "",
        tone: "",
        from: day,
        to: day + 2000.0,
        cur: day + 1500.0,
        axes: true,
        label: None,
    });
    assert!(
        !out2.contains("gline"),
        "out-of-window ghost must not render: {out2}"
    );

    // Empty ghost (first day of a fresh ring) renders nothing.
    let out3 = chart(&ChartSpec {
        series: &PanelSeries {
            points: s.points,
            ghost: vec![],
            threshold: None,
            threshold_label: None,
            deploys: vec![],
            lines: vec![],
        },
        unit: "",
        tone: "",
        from: day,
        to: day + 2000.0,
        cur: day + 1500.0,
        axes: true,
        label: None,
    });
    assert!(!out3.contains("gline"));
}

#[test]
fn renders_full_mark_table() {
    let pts: Vec<Sample> = (0..21)
        .map(|i| Sample {
            ts: i as f64 * 100.0,
            v: i as f64 * 50.0,
        })
        .collect();
    let s = series(pts);
    let out = chart(&spec(&s));
    assert!(out.starts_with("<svg class=\"chart\""), "{out}");
    assert!(out.contains("viewBox=\"0 0 600 120\""));
    // series + area (and, without lines, nothing else line-shaped)
    assert!(out.contains("class=\"line\""));
    assert!(out.contains("class=\"area\""));
    assert!(
        !out.contains("lline"),
        "a no-lines panel renders exactly as before"
    );
    assert!(!out.contains("lother"));
    // objective line + its label
    assert!(out.contains("class=\"obj\""));
    assert!(out.contains("objective 800 ms"));
    // deploy tick + version label
    assert!(out.contains("class=\"deploy\""));
    assert!(out.contains("v1.2.3"));
    // cursor line + dot
    assert!(out.contains("class=\"cursor\""));
    assert!(out.contains("class=\"curdot\""));
    // axes: two value labels + two time labels
    assert_eq!(out.matches("class=\"ax").count(), 4);
    // closes cleanly
    assert!(out.trim_end().ends_with("</svg>"));
}

#[test]
fn uses_css_classes_not_inline_colours() {
    let pts: Vec<Sample> = (0..21)
        .map(|i| Sample {
            ts: i as f64 * 100.0,
            v: 100.0,
        })
        .collect();
    let out = chart(&spec(&series(pts)));
    // Colours must come from CSS (theme-safe): no stroke/fill hex or rgb.
    assert!(!out.contains("stroke:#"), "inline stroke found");
    assert!(!out.contains("fill:#"), "inline fill found");
    assert!(!out.contains("rgb("));
    assert!(
        !out.contains("var(--"),
        "chart must not hardcode var() either; CSS classes own colour"
    );
}

#[test]
fn tone_becomes_a_root_class() {
    let pts: Vec<Sample> = (0..21)
        .map(|i| Sample {
            ts: i as f64 * 100.0,
            v: 100.0,
        })
        .collect();
    let s = series(pts);
    for (tone, cls) in [
        ("bad", "tone-bad"),
        ("warn", "tone-warn"),
        ("good", "tone-good"),
    ] {
        let out = chart(&ChartSpec {
            series: &s,
            unit: "ms",
            tone,
            from: 0.0,
            to: 2000.0,
            cur: 1500.0,
            axes: false,
            label: None,
        });
        assert!(
            out.starts_with(&format!("<svg class=\"chart {cls}\"")),
            "{out}"
        );
    }
    let out = chart(&ChartSpec {
        series: &s,
        unit: "ms",
        tone: "",
        from: 0.0,
        to: 2000.0,
        cur: 1500.0,
        axes: false,
        label: None,
    });
    assert!(out.starts_with("<svg class=\"chart\""));
}

#[test]
fn empty_or_nan_window_is_empty_string() {
    // no points at all
    assert_eq!(chart(&spec(&series(vec![]))), "");
    // only non-finite samples
    let pts = vec![
        Sample {
            ts: 10.0,
            v: f64::NAN,
        },
        Sample {
            ts: 20.0,
            v: f64::INFINITY,
        },
    ];
    assert_eq!(chart(&spec(&series(pts))), "");
    // window holds nothing
    let pts = vec![Sample { ts: 9000.0, v: 1.0 }];
    assert_eq!(chart(&spec(&series(pts))), "");
    // degenerate window
    let pts = vec![Sample { ts: 100.0, v: 1.0 }];
    assert_eq!(
        chart(&ChartSpec {
            series: &series(pts),
            unit: "ms",
            tone: "",
            from: 100.0,
            to: 100.0,
            cur: 100.0,
            axes: true,
            label: None
        }),
        ""
    );
}

#[test]
fn non_finite_points_are_dropped_not_rendered() {
    let pts = vec![
        Sample { ts: 0.0, v: 100.0 },
        Sample {
            ts: 100.0,
            v: f64::NAN,
        },
        Sample {
            ts: 200.0,
            v: 200.0,
        },
    ];
    let out = chart(&spec(&series(pts)));
    assert!(!out.contains("NaN"), "{out}");
    assert!(!out.contains("Infinity"), "{out}");
}

#[test]
fn sparkline_has_no_axes_and_is_bounded() {
    let p = panel(series(
        (0..200)
            .map(|i| Sample {
                ts: i as f64 * 40.0,
                v: i as f64,
            })
            .collect(),
    ));
    let out = spark(&[p], 7900);
    assert!(out.starts_with("<svg class=\"chart\""), "{out}");
    assert!(!out.contains("<text"), "sparkline must have no axis text");
    assert!(!out.contains("class=\"ax"));
    // downsampled to <= 100 points: path command count stays bounded
    let d: String = out
        .split("class=\"line\"")
        .nth(1)
        .unwrap()
        .split('"')
        .nth(1)
        .unwrap()
        .chars()
        .filter(|c| *c == 'L' || *c == 'M')
        .collect();
    assert!(d.len() <= 100, "sparkline path has {} segments", d.len());
}

#[test]
fn sparkline_of_empty_panels_is_empty() {
    let p = panel(series(vec![]));
    assert_eq!(spark(&[p], 100), "");
    assert_eq!(spark(&[], 100), "");
}

// axes charts carry an accessible name; sparklines are
// decorative and hidden from the accessibility tree.
#[test]
fn charts_are_named_and_sparklines_are_hidden() {
    let pts: Vec<Sample> = (0..21)
        .map(|i| Sample {
            ts: i as f64 * 100.0,
            v: i as f64 * 5.0,
        })
        .collect();
    let s = series(pts.clone());
    // Axes on, with a label: role=img + aria-label.
    let labeled = ChartSpec {
        series: &s,
        unit: "\u{b0}C",
        tone: "",
        from: 0.0,
        to: 2000.0,
        cur: 1500.0,
        axes: true,
        label: Some("cpu temperature chart, 21:42 to 03:42, now 71.7 \u{b0}C".into()),
    };
    let out = chart(&labeled);
    assert!(
        out.contains(
            r#"role="img" aria-label="cpu temperature chart, 21:42 to 03:42, now 71.7 °C""#
        ),
        "{out}"
    );
    // Axes on, no label: the old role stays.
    let out = chart(&spec(&s));
    assert!(
        out.contains(r#"role="img""#) && !out.contains("aria-label"),
        "{out}"
    );
    // Axes off (sparkline): hidden instead, no role.
    let out = chart(&ChartSpec {
        series: &s,
        unit: "\u{b0}C",
        tone: "",
        from: 0.0,
        to: 2000.0,
        cur: 1500.0,
        axes: false,
        label: None,
    });
    assert!(out.contains(r#"aria-hidden="true""#), "{out}");
    assert!(
        !out.contains("role="),
        "sparkline must not claim a role: {out}"
    );
    // spark() itself: the feed's decorative line.
    let p = panel(series(pts));
    let out = spark(&[p], 1500);
    assert!(out.contains(r#"aria-hidden="true""#), "{out}");
    assert!(
        !out.contains("role="),
        "sparkline must not claim a role: {out}"
    );
}

// --- label-dimensioned panels draw lines, not the summed line ------

fn line_series() -> PanelSeries {
    // Summed series plus 3 lines + "other"; the lines' latest values are
    // 90, 50, 10 (descending) so the shade order is unambiguous.
    use crate::cache::Line;
    let mk = |base: f64| {
        (0..21)
            .map(|i| Sample {
                ts: i as f64 * 100.0,
                v: base + i as f64,
            })
            .collect()
    };
    PanelSeries {
        points: mk(150.0),
        threshold: None,
        threshold_label: None,
        deploys: vec![],
        ghost: vec![],
        lines: vec![
            Line {
                label: "/mnt/data".into(),
                points: mk(90.0),
            },
            Line {
                label: "/home".into(),
                points: mk(50.0),
            },
            Line {
                label: "a <b> & \"c\"".into(),
                points: mk(10.0),
            },
            Line {
                label: "other".into(),
                points: mk(4.0),
            },
        ],
    }
}

#[test]
fn lines_panel_draws_shaded_lines_not_the_summed_line() {
    let s = line_series();
    let out = chart(&spec(&s));
    // 4 paths: 3 accent lines + the ghost "other"…
    let llines = out.match_indices("class=\"lline\"").count();
    let lother = out.match_indices("class=\"lother\"").count();
    assert_eq!(llines, 3, "{out}");
    assert_eq!(lother, 1, "'other' is one ghost path: {out}");
    // …and the single-series marks are gone: no area, no summed line.
    assert!(
        !out.contains("class=\"area\""),
        "no area fill under multiple lines"
    );
    assert!(
        !out.contains("class=\"line\""),
        "the summed line is not drawn"
    );
    // Shades step from 1.0 down to 0.35, largest first (n=3 → 1.00/0.68/0.35).
    let ops: Vec<String> =
        regex::Regex::new(r#"class="lline" data-label="[^"]*" data-op="([-0-9.]+)""#)
            .unwrap()
            .captures_iter(&out)
            .map(|c| c[1].to_string())
            .collect();
    assert_eq!(ops, vec!["1.00", "0.68", "0.35"], "{ops:?}");
    // Labels are untrusted: the path attribute is escaped…
    assert!(
        out.contains("data-label=\"a &lt;b&gt; &amp; &quot;c&quot;\""),
        "unescaped label: {out}"
    );
    // …while the rest of the mark table (cursor, axes) is intact. The
    // sum's cursor dot goes with the summed line: it sits off the lines'
    // scale.
    assert!(out.contains("class=\"cursor\""));
    assert!(!out.contains("curdot"), "{out}");
    assert_eq!(out.matches("class=\"ax").count(), 4);
    assert!(out.trim_end().ends_with("</svg>"));
}

#[test]
fn lines_panel_scales_to_the_lines_too() {
    // A line sits far above the summed series (siblings negative); the y
    // scale must follow the line, or it would clip.
    use crate::cache::Line;
    let s = PanelSeries {
        points: (0..21)
            .map(|i| Sample {
                ts: i as f64 * 100.0,
                v: 1.0,
            })
            .collect(),
        threshold: None,
        threshold_label: None,
        deploys: vec![],
        ghost: vec![],
        lines: vec![Line {
            label: "/".into(),
            points: (0..21)
                .map(|i| Sample {
                    ts: i as f64 * 100.0,
                    v: 900.0,
                })
                .collect(),
        }],
    };
    let out = chart(&spec(&s));
    // The line's top sits at 900 → maxv 990 → its first point's y is well
    // above the middle; with the old points-only scale it would clip at 11.
    let y: f64 = regex::Regex::new(r#"class="lline"[^>]*d="M[-0-9.]+,([-0-9.]+)"#)
        .unwrap()
        .captures(&out)
        .unwrap()
        .get(1)
        .unwrap()
        .as_str()
        .parse()
        .unwrap();
    assert!(y < 60.0, "line at 900 must sit near the top, got y={y}");
}

/// review: the y scale (and its axis label) follows the lines, not
/// the sum, and the sum's ghost is not drawn over per-label lines.
#[test]
fn lines_panel_scales_to_the_lines_not_the_sum() {
    use crate::cache::Line;
    let day = 86400.0;
    let s = PanelSeries {
        // The sum tops out at 340; with the old points-inclusive scale the
        // axis would read 340 and squash the 140 line near the bottom.
        points: (0..21)
            .map(|i| Sample {
                ts: day + i as f64 * 100.0,
                v: 320.0 + i as f64,
            })
            .collect(),
        threshold: None,
        threshold_label: None,
        deploys: vec![],
        // The sum's previous-day series, inside the window once shifted:
        // it must not be drawn for a lines panel.
        ghost: (0..21)
            .map(|i| Sample {
                ts: i as f64 * 100.0,
                v: 330.0,
            })
            .collect(),
        lines: vec![
            Line {
                label: "/mnt/data".into(),
                points: (0..21)
                    .map(|i| Sample {
                        ts: day + i as f64 * 100.0,
                        v: 140.0,
                    })
                    .collect(),
            },
            Line {
                label: "other".into(),
                points: (0..21)
                    .map(|i| Sample {
                        ts: day + i as f64 * 100.0,
                        v: 10.0,
                    })
                    .collect(),
            },
        ],
    };
    let out = chart(&ChartSpec {
        series: &s,
        unit: "GB",
        tone: "",
        from: day,
        to: day + 2000.0,
        cur: day + 1500.0,
        axes: true,
        label: None,
    });
    let texts: Vec<String> = regex::Regex::new(r#"<text class="ax[^"]*"[^>]*>([^<]*)</text>"#)
        .unwrap()
        .captures_iter(&out)
        .map(|c| c[1].to_string())
        .collect();
    // The axis max is the largest line value, not the sum's 340.
    assert!(
        texts.contains(&"140 GB".to_string()),
        "axis labels: {texts:?}"
    );
    assert!(
        !texts.iter().any(|t| t.contains("340")),
        "the sum leaked into the scale: {texts:?}"
    );
    // And the sum's ghost is not drawn over the per-label lines.
    assert!(!out.contains("class=\"gline\""), "{out}");
}

#[test]
fn single_top_n_line_is_full_opacity_and_no_other() {
    use crate::cache::Line;
    let s = PanelSeries {
        points: (0..21)
            .map(|i| Sample {
                ts: i as f64 * 100.0,
                v: 5.0,
            })
            .collect(),
        threshold: None,
        threshold_label: None,
        deploys: vec![],
        ghost: vec![],
        lines: vec![Line {
            label: "/".into(),
            points: (0..21)
                .map(|i| Sample {
                    ts: i as f64 * 100.0,
                    v: 5.0,
                })
                .collect(),
        }],
    };
    let out = chart(&spec(&s));
    assert_eq!(out.match_indices("class=\"lline\"").count(), 1, "out={out}");
    assert!(!out.contains("lother"), "no rest, no 'other'");
    assert!(out.contains("stroke-opacity=\"1.00\""), "{out}");
}

/// the legend and the paths share one shade table.
#[test]
fn line_opacities_step_from_one_to_point_three_five() {
    use crate::cache::Line;
    let mk = |label: &str| Line {
        label: label.into(),
        points: vec![],
    };
    assert_eq!(line_opacities(&[mk("a")]), vec![1.0]);
    // Three top-N lines + "other": the shades count the top-N only.
    assert_eq!(
        line_opacities(&[mk("a"), mk("b"), mk("c"), mk("other")]),
        vec![1.0, 0.68, 0.35, 1.0]
    );
    assert_eq!(
        line_opacities(&[mk("a"), mk("b"), mk("c"), mk("d"), mk("other")]),
        vec![1.0, 0.78, 0.57, 0.35, 1.0]
    );
    let nine: Vec<Line> = (0..9).map(|i| mk(&format!("m{i}"))).collect();
    let ops = line_opacities(&nine);
    assert_eq!(ops[0], 1.0);
    assert_eq!(*ops.last().unwrap(), 0.35);
    assert!(
        ops.windows(2).all(|w| w[0] > w[1]),
        "strictly stepping: {ops:?}"
    );
}

// --- labels stay inside the chart ---------------------------------

/// (x, anchor, text) for every <text class="cls" ...> in the SVG.
fn texts(svg: &str, cls: &str) -> Vec<(f64, String, String)> {
    let re = regex::Regex::new(&format!(
        r#"<text class="{cls}" x="([-0-9.]+)" y="[-0-9.]+"(?: text-anchor="(\w+)")?>([^<]*)</text>"#
    ))
    .unwrap();
    re.captures_iter(svg)
        .map(|c| {
            (
                c[1].parse().unwrap(),
                c.get(2).map_or("start".into(), |m| m.as_str().into()),
                c[3].to_string(),
            )
        })
        .collect()
}

/// (left, right, baseline) boxes for every <text class="cls">.
fn boxes(svg: &str, cls: &str) -> Vec<(f64, f64, f64)> {
    let re = regex::Regex::new(&format!(
        r#"<text class="{cls}" x="([-0-9.]+)" y="([-0-9.]+)"(?: text-anchor="(\w+)")?>([^<]*)</text>"#
    ))
    .unwrap();
    re.captures_iter(svg)
        .map(|c| {
            let x: f64 = c[1].parse().unwrap();
            let w = 6.7 * c[4].chars().count() as f64;
            let end = c.get(3).is_some_and(|m| m.as_str() == "end");
            (
                if end { x - w } else { x },
                if end { x } else { x + w },
                c[2].parse().unwrap(),
            )
        })
        .collect()
}

#[test]
fn y_labels_fit_the_gutter_and_deploy_labels_stay_inside() {
    // A percentage chart: "110.0 %"-class labels used to be clipped to ".0 %".
    let s = PanelSeries {
        points: (0..20)
            .map(|i| Sample {
                ts: i as f64 * 100.0,
                v: 100.0,
            })
            .collect(),
        threshold: None,
        threshold_label: None,
        // A deploy right at the live edge.
        deploys: vec![(1990.0, "v1.2.3-long".into())],
        ghost: vec![],
        lines: vec![],
    };
    let mut sp = spec(&s);
    sp.unit = "%";
    let svg = chart(&sp);
    let axes = texts(&svg, "ax");
    assert!(!axes.is_empty(), "{svg}");
    for (x, anchor, text) in &axes {
        let w = 6.7 * text.chars().count() as f64;
        let left = if anchor == "end" { x - w } else { *x };
        assert!(left >= 0.0, "axis label {text:?} starts at {left}: {svg}");
    }
    let dep = texts(&svg, "deplab");
    assert_eq!(dep.len(), 1, "{svg}");
    let (x, anchor, text) = &dep[0];
    let w = 6.7 * text.chars().count() as f64;
    let right = if anchor == "end" { *x } else { x + w };
    assert!(
        right <= 600.0,
        "deploy label runs off the right edge: {svg}"
    );
    assert_eq!(anchor, "end", "a deploy at the edge labels to its left");
}

// --- the deploy label sits in the time row --------------------------

#[test]
fn deploy_label_sits_in_the_time_row_clear_of_the_axis_value() {
    // The owner's build1 screenshot, 31 Oct: a reboot near the left edge drew
    // "reboot" over the axis max ("1reboot"). It now sits at the tick's foot,
    // and the start time it would touch is left out.
    let s = PanelSeries {
        points: (0..20)
            .map(|i| Sample {
                ts: i as f64 * 100.0,
                v: (i % 5) as f64,
            })
            .collect(),
        threshold: Some(4.0),
        threshold_label: Some("typical".into()),
        deploys: vec![(60.0, "reboot".into())],
        ghost: vec![],
        lines: vec![],
    };
    let mut sp = spec(&s);
    sp.unit = "MB/s";
    let svg = chart(&sp);
    let d = boxes(&svg, "deplab");
    assert_eq!(d.len(), 1, "{svg}");
    assert_eq!(d[0].2, 117.0, "in the time row: {svg}");
    for o in boxes(&svg, "ax") {
        assert!(
            !(d[0].0 < o.1 && d[0].1 > o.0 && (d[0].2 - o.2).abs() < 11.0),
            "touches {o:?}: {svg}"
        );
    }
    assert_eq!(
        texts(&svg, "ax")
            .iter()
            .filter(|t| t.2.contains(':'))
            .count(),
        1,
        "start time left out: {svg}"
    );
}

#[test]
fn gauges_fit_their_data_sizes_start_at_zero() {
    // Critique 2026-10-02 (P0): 61 -> 72 °C with a 68 °C threshold fits the
    // range, so the climb is visible; never below 0 for non-negative data.
    let (lo, hi) = chart::y_range(61.0, 72.0, Some(68.0), "°C");
    assert!(
        lo > 55.0 && lo < 61.0 && hi > 72.0 && hi < 75.0,
        "({lo}, {hi})"
    );
    // A flat 0.77 % cpu is not magnified: at least 1 unit of span, floored at 0.
    let (lo, hi) = chart::y_range(0.70, 0.90, None, "%");
    assert!(lo >= 0.0 && hi - lo >= 1.0, "({lo}, {hi})");
    // Sizes and counts read from zero with 10 % headroom.
    assert_eq!(chart::y_range(80.0, 140.0, None, "GB"), (0.0, 140.0 * 1.1));
    assert_eq!(chart::y_range(3.0, 5.0, None, ""), (0.0, 5.5));
    // The threshold is always inside the range.
    let (lo, hi) = chart::y_range(10.0, 20.0, Some(800.0), "ms");
    assert!(lo <= 10.0 && hi >= 800.0);
}

#[test]
fn y_range_gauges_pad_hold_thresholds_and_the_zero_floor() {
    // flat data is padded to at least 5% of the top, keeping both values
    let (lo, hi) = chart::y_range(99.5, 100.0, None, "°C");
    assert!(lo <= 99.5 && hi >= 100.0, "{lo}..{hi}");
    assert!((5.0..=7.0).contains(&(hi - lo)), "got {lo}..{hi}");
    // the threshold extends the range in either direction
    let (lo, hi) = chart::y_range(10.0, 20.0, Some(5.0), "");
    assert!(lo <= 5.0, "low threshold: {lo}..{hi}");
    let (lo, hi) = chart::y_range(10.0, 20.0, Some(50.0), "");
    assert!(hi >= 50.0, "high threshold: {lo}..{hi}");
    // all-non-negative data never dips below zero
    let (lo, hi) = chart::y_range(0.0, 3.0, None, "°C");
    assert!(lo >= 0.0, "{lo}..{hi}");
    // negative gauge data may go below zero (the empty unit is zero-based)
    let (lo, hi) = chart::y_range(-2.0, 2.0, None, "°C");
    assert!(lo < 0.0 && hi > 2.0, "{lo}..{hi}");
    // non-finite input is a clean default range
    assert_eq!(chart::y_range(f64::NAN, 5.0, None, ""), (0.0, 1.0));
    assert_eq!(chart::y_range(1.0, f64::INFINITY, None, ""), (0.0, 1.0));
}

#[test]
fn y_range_zero_based_units_start_at_zero_with_headroom() {
    assert_eq!(chart::y_range(0.0, 50.0, None, "MB"), (0.0, 50.0 * 1.1));
    // a tiny top still gets at least 1
    assert_eq!(chart::y_range(0.0, 0.4, None, "GB"), (0.0, 1.0));
    // all-negative data on a zero-based unit floors at 0..1
    assert_eq!(chart::y_range(-5.0, -2.0, None, "B"), (0.0, 1.0));
    // a threshold above the data still gets its headroom
    assert_eq!(
        chart::y_range(0.0, 50.0, Some(60.0), "MB"),
        (0.0, 60.0 * 1.1)
    );
}

#[test]
fn spark_uses_the_first_multi_point_panel_and_clamps_the_cursor() {
    let one = panel(series(vec![Sample { ts: 1000.0, v: 5.0 }]));
    let many = panel(series(
        (0..200)
            .map(|i| Sample {
                ts: i as f64 * 100.0,
                v: 1.0 + (i % 7) as f64,
            })
            .collect(),
    ));
    // a one-point panel is skipped, the next multi-point one is used
    assert!(
        spark(std::slice::from_ref(&one), 10_000).is_empty(),
        "no multi-point panel"
    );
    let svg = spark(&[one, many.clone()], 10_000);
    assert!(!svg.is_empty());
    assert!(
        svg.contains("aria-hidden=\"true\""),
        "sparks are hidden: {svg}"
    );
    // `at` inside the data: the cursor sits at the window's right edge
    assert!(svg.contains("x1=\"598.0\""), "cursor at the end: {svg}");
    // `at` beyond the data clamps to the last sample
    let svg = spark(&[many], 200_000);
    assert!(svg.contains("x1=\"598.0\""), "clamped cursor: {svg}");
}

#[test]
fn line_labels_are_escaped_in_the_markup() {
    use cache::Line;
    let s = PanelSeries {
        points: vec![Sample { ts: 0.0, v: 1.0 }, Sample { ts: 1000.0, v: 2.0 }],
        threshold: None,
        threshold_label: None,
        deploys: vec![],
        ghost: vec![],
        lines: vec![
            Line {
                label: "<script>&\"x\"".into(),
                points: vec![Sample { ts: 0.0, v: 1.0 }, Sample { ts: 1000.0, v: 2.0 }],
            },
            Line {
                label: "other".into(),
                points: vec![Sample { ts: 0.0, v: 3.0 }],
            },
        ],
    };
    let svg = chart(&spec(&s));
    assert!(
        svg.contains(r#"data-label="&lt;script&gt;&amp;&quot;x&quot;""#),
        "label escaped: {svg}"
    );
    assert!(!svg.contains("<script>"), "no raw label: {svg}");
}

// --- Deploy labels never overlap each other, and sit over the lines --------

#[test]
fn close_deploy_labels_keep_the_later_one_and_draw_over_the_lines() {
    // Two reboots minutes apart (the owner's screenshot, 24 Oct). One
    // row, so the later label stays; both ticks keep their name as a title.
    let s = PanelSeries {
        points: (0..20)
            .map(|i| Sample {
                ts: i as f64 * 100.0,
                v: 30.0 + (i % 3) as f64,
            })
            .collect(),
        threshold: Some(68.0),
        threshold_label: Some("comfort line".into()),
        deploys: vec![(1300.0, "reboot".into()), (1360.0, "kernel 7.0".into())],
        ghost: vec![],
        lines: vec![],
    };
    let mut sp = spec(&s);
    sp.unit = "°C";
    let svg = chart(&sp);
    let all = texts(&svg, "deplab");
    assert_eq!(all.len(), 1, "{svg}");
    assert_eq!(all[0].2, "kernel 7.0", "{svg}");
    assert!(
        svg.contains("<title>reboot · ") && svg.contains("<title>kernel 7.0 · "),
        "{svg}"
    );
    let last_mark = ["class=\"line\"", "class=\"deploy\"", "class=\"cursor\""]
        .iter()
        .filter_map(|m| svg.rfind(m))
        .max()
        .unwrap();
    assert!(
        svg.find("class=\"deplab\"").unwrap() > last_mark,
        "deploy labels are drawn under a line: {svg}"
    );
}

#[test]
fn y_labels_sit_on_a_backing_box() {
    // yesterday's dashed line runs along the min label (build1, 26
    // Oct); the halo only rims each glyph, so the dashes showed between them.
    let s = PanelSeries {
        points: (0..20)
            .map(|i| Sample {
                ts: i as f64 * 100.0,
                v: 8.5 + (i % 5) as f64,
            })
            .collect(),
        threshold: None,
        threshold_label: None,
        deploys: vec![],
        ghost: (0..20)
            .map(|i| Sample {
                ts: i as f64 * 100.0,
                v: 8.5,
            })
            .collect(),
        lines: vec![],
    };
    let mut sp = spec(&s);
    sp.unit = "%";
    let svg = chart(&sp);
    let labels = svg.matches("class=\"ax yl\"").count();
    assert_eq!(labels, 2, "{svg}");
    assert_eq!(svg.matches("class=\"ylbg\"").count(), labels, "{svg}");
    // 12 px mono, 7.3 px a glyph: "12.9 %" is 6 glyphs, 4 px of margin.
    assert!(
        svg.contains(r#"class="ylbg" x="10.0" y="10.0" width="47.8""#),
        "{svg}"
    );
    let first_box = svg.find("class=\"ylbg\"").unwrap();
    let last_line = ["class=\"line\"", "class=\"gline\""]
        .iter()
        .filter_map(|m| svg.rfind(m))
        .max()
        .unwrap();
    assert!(
        first_box > last_line,
        "the boxes are drawn over the lines: {svg}"
    );
}
