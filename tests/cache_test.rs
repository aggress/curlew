// Integration tests for the cache layer: downsample() edge cases and the
// Snapshot serde round-trip (the shape /api/snapshot serves).
#[path = "mods/cache.rs"]
mod cache;
#[path = "mods/db.rs"]
mod db;
#[path = "mods/narrate.rs"]
mod narrate;
#[path = "mods/prom.rs"]
mod prom;

use cache::{downsample, Snapshot};
use prom::Sample;

fn pts(n: usize, f: impl Fn(usize) -> f64) -> Vec<Sample> {
    (0..n)
        .map(|i| Sample {
            ts: i as f64,
            v: f(i),
        })
        .collect()
}

#[test]
fn passthrough_when_within_budget() {
    let p = pts(50, |i| i as f64);
    assert_eq!(downsample(&p, 50), p); // n == target
    assert_eq!(downsample(&p, 51), p); // n < target
}

#[test]
fn empty_input() {
    assert!(downsample(&[], 10).is_empty());
    assert!(downsample(&[], 0).is_empty());
}

#[test]
fn single_point() {
    let p = pts(1, |_| 42.0);
    // within budget: passthrough
    assert_eq!(downsample(&p, 1), p);
    assert_eq!(downsample(&p, 10), p);
}

#[test]
fn exactly_two_points() {
    let p = pts(2, |i| i as f64);
    // interior budget collapses to zero buckets -> first + last
    assert_eq!(downsample(&p, 2), p);
    assert_eq!(downsample(&p, 3), p);
}

#[test]
fn output_length_equals_budget() {
    for n in [10, 100, 1000, 1001, 9999] {
        let p = pts(n, |i| (i % 7) as f64);
        for target in [3, 10, 144, 500] {
            let d = downsample(&p, target);
            if n > target {
                assert_eq!(d.len(), target, "n={n} target={target}");
            } else {
                assert_eq!(d.len(), n, "n={n} target={target}");
            }
            // endpoints always preserved
            assert_eq!(d.first().unwrap().ts, p.first().unwrap().ts);
            assert_eq!(d.last().unwrap().ts, p.last().unwrap().ts);
        }
    }
}

#[test]
fn bucket_interior_keeps_peak() {
    // Peak buried in the middle of the series must survive downsampling.
    let p = pts(1000, |i| if i == 333 { 1000.0 } else { 1.0 });
    let d = downsample(&p, 50);
    assert!(d.iter().any(|s| s.v == 1000.0), "peak lost in downsample");
}

#[test]
fn bucket_boundaries_cover_all_interior() {
    // A peak near the very end of the interior (just before the last point)
    // must not fall through a bucket gap.
    let p = pts(100, |i| if i == 98 { 999.0 } else { 0.0 });
    let d = downsample(&p, 10);
    assert!(d.iter().any(|s| s.v == 999.0), "peak near the tail lost");

    let p2 = pts(100, |i| if i == 1 { 999.0 } else { 0.0 });
    let d2 = downsample(&p2, 10);
    assert!(d2.iter().any(|s| s.v == 999.0), "peak near the head lost");
}

#[test]
fn snapshot_serde_roundtrip() {
    let snap = Snapshot {
        generated_at: 1_700_000_000,
        pass_duration_ms: 12,
        pass_queries: 9,
        pass_demand: 11,
        rules_skipped: vec![cache::SkippedRule {
            rule_id: "disk_low".into(),
            entity: "build1".into(),
            summary: "disk_low on build1 was not checked: the query budget (64 per pass) ran out"
                .into(),
        }],
        entities: vec![cache::EntitySnapshot {
            entity: db::Entity {
                name: "web".into(),
                kind: "service".into(),
                host: Some("web1".into()),
                desc: "".into(),
                first_seen: 0,
                last_seen: 1_700_000_000,
                status: "ok".into(),
            },
            panels: vec![cache::Panel {
                left_out: false,
                id: "svc.err".into(),
                title: "error rate".into(),
                unit: "%".into(),
                current: Some(2.5),
                tone: "warn".into(),
                series: cache::PanelSeries {
                    points: vec![Sample { ts: 1.0, v: 1.0 }, Sample { ts: 2.0, v: 2.5 }],
                    threshold: Some(1.0),
                    threshold_label: Some("objective".into()),
                    deploys: vec![(1.5, "v1.2".into())],
                    ghost: vec![],
                    lines: vec![],
                },
            }],
            track: vec![Sample { ts: 1.0, v: 1.0 }],
            stale: false,
            produced_at: None,
            schedule: None,
            slos: vec![],
            ratio_slos: vec![],
            units: None,
            jobs: vec![],
        }],
        feed: vec![narrate::FeedItem {
            id: "threshold:web:1".into(),
            sev: "page".into(),
            at: 1_700_000_000,
            entity: "web".into(),
            title: "web is on fire".into(),
            support: "details".into(),
            link: "/entity/web?at=1".into(),
            acked: false,
            resolved: None,
            needs: false,
        }],
        alert_states: {
            let mut m = std::collections::HashMap::new();
            m.insert(
                "r/web".into(),
                cache::AlertStateView {
                    rule_id: "r".into(),
                    entity: "web".into(),
                    state: "firing".into(),
                    since: 1,
                    summary: "s".into(),
                    description: "d".into(),
                    value: Some(2.5),
                    severity: "page".into(),
                },
            );
            m
        },
        backends: vec![cache::BackendHealth {
            name: "metrics".into(),
            url: "http://127.0.0.1:9090".into(),
            status: cache::BackendStatus::Ok,
            sample_age_secs: Some(3),
            last_check: 1_700_000_000,
            error: None,
        }],
        silences: vec![db::Silence {
            id: 7,
            rule_id: "".into(),
            entity: "web".into(),
            comment: "deploy".into(),
            starts: 1_700_000_000,
            ends: 1_700_003_600,
        }],
    };

    // Serialize, parse back as JSON and verify the exact wire shape the
    // /api/snapshot endpoint serves (Snapshot is serialize-only by design).
    let raw: serde_json::Value = serde_json::to_value(&snap).unwrap();

    assert_eq!(raw["generated_at"], 1_700_000_000);
    assert_eq!(raw["entities"].as_array().unwrap().len(), 1);
    let panel = &raw["entities"][0]["panels"][0];
    assert_eq!(panel["id"], "svc.err");
    assert_eq!(panel["current"], 2.5);
    assert_eq!(panel["tone"], "warn");
    // points serialize as [ts, v] pairs (uPlot-ready)
    assert_eq!(panel["series"]["points"][0], serde_json::json!([1.0, 1.0]));
    assert_eq!(panel["series"]["threshold"], 1.0);
    assert_eq!(panel["series"]["deploys"].as_array().unwrap().len(), 1);
    assert_eq!(panel["series"]["deploys"][0][1], "v1.2");
    // optional fields serialize when present
    assert_eq!(panel["series"]["threshold_label"], "objective");
    assert_eq!(panel["unit"], "%");

    // and are skipped when absent
    let bare = cache::Panel {
        left_out: false,
        id: "x".into(),
        title: "x".into(),
        unit: "".into(),
        current: None,
        tone: "".into(),
        series: cache::PanelSeries {
            points: vec![],
            threshold: None,
            threshold_label: None,
            deploys: vec![],
            ghost: vec![],
            lines: vec![],
        },
    };
    let braw: serde_json::Value = serde_json::to_value(&bare).unwrap();
    assert!(braw.get("current").is_none());
    assert!(braw["series"].get("threshold").is_none());
    assert!(braw["series"].get("threshold_label").is_none());
    assert!(braw["series"].get("deploys").is_none());
    // a panel without top_n_by has no "lines" key at all.
    assert!(braw["series"].get("lines").is_none());
    assert_eq!(raw["feed"][0]["sev"], "page");
    assert_eq!(raw["alert_states"]["r/web"]["state"], "firing");
    assert_eq!(raw["backends"][0]["sample_age_secs"], 3);
    // BackendStatus serializes lowercase
    assert_eq!(raw["backends"][0]["status"], "ok");
    assert_eq!(raw["silences"][0]["id"], 7);
}

#[test]
fn cache_publish_get_roundtrip() {
    let c = cache::Cache::new();
    assert!(c.get().feed.is_empty());
    let s = Snapshot {
        generated_at: 42,
        ..Default::default()
    };
    c.publish(s);
    assert_eq!(c.get().generated_at, 42);
}

#[test]
fn downsample_two_and_three_points_and_all_nan() {
    // max 2: exactly first and last
    let p = (0..5)
        .map(|i| Sample {
            ts: i as f64,
            v: i as f64,
        })
        .collect::<Vec<_>>();
    let d = cache::downsample(&p, 2);
    assert_eq!(d, vec![p[0], p[4]]);
    // max 3: first, interior peak, last
    let d = cache::downsample(&p, 3);
    assert_eq!(d.len(), 3);
    assert_eq!(d[0], p[0]);
    assert_eq!(d[2], p[4]);
    assert_eq!(d[1].v, 3.0, "interior bucket 1..4 peaks at 3");
    // an all-NaN slice must not panic and keeps the right length
    let nan = vec![
        Sample {
            ts: 0.0,
            v: f64::NAN,
        },
        Sample {
            ts: 1.0,
            v: f64::NAN,
        },
        Sample {
            ts: 2.0,
            v: f64::NAN,
        },
        Sample {
            ts: 3.0,
            v: f64::NAN,
        },
    ];
    let d = cache::downsample(&nan, 2);
    assert_eq!(d.len(), 2);
    assert!(d[0].v.is_nan() && d[1].v.is_nan());
}

#[test]
fn panel_series_json_omits_empty_optionals() {
    use prom::Sample;
    let bare = cache::PanelSeries {
        points: vec![Sample { ts: 1.0, v: 2.0 }],
        threshold: None,
        threshold_label: None,
        deploys: vec![],
        ghost: vec![],
        lines: vec![],
    };
    let v = serde_json::to_value(&bare).unwrap();
    assert_eq!(v.as_object().unwrap().len(), 1, "only points: {v}");
    assert_eq!(v["points"][0], serde_json::json!([1.0, 2.0]));

    let full = cache::PanelSeries {
        points: bare.points.clone(),
        threshold: Some(68.0),
        threshold_label: Some("objective 68 °C".into()),
        deploys: vec![(100.0, "v1.2.3".into())],
        ghost: vec![Sample { ts: 1.0, v: 3.0 }],
        lines: vec![cache::Line {
            label: "web1".into(),
            points: bare.points,
        }],
    };
    let v = serde_json::to_value(&full).unwrap();
    assert_eq!(v["threshold"], 68.0);
    assert_eq!(v["threshold_label"], "objective 68 °C");
    assert_eq!(v["deploys"][0], serde_json::json!([100.0, "v1.2.3"]));
    assert_eq!(v["ghost"][0], serde_json::json!([1.0, 3.0]));
    assert_eq!(v["lines"][0]["label"], "web1");
}

#[test]
fn cache_publish_keeps_an_earlier_readers_snapshot() {
    use cache::Snapshot;
    let c = cache::Cache::new();
    let a = Snapshot {
        pass_queries: 3,
        ..Default::default()
    };
    c.publish(a.clone());
    let g1 = c.get();

    let b = Snapshot {
        pass_queries: 7,
        ..Default::default()
    };
    c.publish(b);
    assert_eq!(g1.pass_queries, 3, "an earlier reader keeps its snapshot");
    assert_eq!(c.get().pass_queries, 7);
}
