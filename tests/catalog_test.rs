// Integration tests for the panel catalog: per-kind panel selection,
// expression rendering, and tone_for threshold mapping.
#[path = "mods/catalog.rs"]
mod catalog;
#[path = "mods/config.rs"]
mod config;

use catalog::{tone_for, Catalog, EntityKind, PanelSpec};

#[test]
fn panels_for_host_and_service() {
    let cat = Catalog::default();
    let host: Vec<&str> = cat
        .panels_for(EntityKind::Host)
        .iter()
        .map(|p| p.id)
        .collect();
    let svc: Vec<&str> = cat
        .panels_for(EntityKind::Service)
        .iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(host, vec!["host.cpu", "host.mem", "host.disk", "host.temp"]);
    assert_eq!(svc, vec!["svc.p95", "svc.err", "svc.rate"]);
    assert!(host.iter().all(|id| id.starts_with("host.")));
    assert!(svc.iter().all(|id| id.starts_with("svc.")));
    // the catalogs are disjoint and complete
    let all = host.iter().chain(svc.iter()).count();
    assert_eq!(all, cat.panels.len());
}

#[test]
fn entity_kind_parse() {
    assert_eq!(EntityKind::parse("host"), Some(EntityKind::Host));
    assert_eq!(EntityKind::parse("service"), Some(EntityKind::Service));
    assert_eq!(EntityKind::parse("widget"), None);
}

#[test]
fn render_expr_substitutes_entity() {
    let cat = Catalog::default();
    let temp = cat.by_id("host.temp").unwrap();
    assert!(temp.render_expr("web1").contains("web1:[0-9]+"));
    assert!(!temp.render_expr("web1").contains("{entity}"));
    let p95 = cat.by_id("svc.p95").unwrap();
    assert!(p95.render_expr("web").contains("service=\"web\""));
    assert!(cat.by_id("nope").is_none());
}

#[test]
fn render_expr_is_inert_for_plain_names() {
    let cat = Catalog::default();
    let cpu = cat.by_id("host.cpu").unwrap();
    // host panels use {host_match}; with no host label configured it
    // renders as the instance selector (changed deliberately from a plain
    // {entity} substitution).
    let e = cpu.render_expr("db1");
    assert!(e.contains("instance=~\"db1:[0-9]+\""), "{e}");
    assert!(
        !e.contains('{') || !e.contains("{entity}") && !e.contains("{host_match}"),
        "{e}"
    );
}

#[test]
fn tone_for_lower_is_better() {
    let cat = Catalog::default();
    let temp = cat.by_id("host.temp").unwrap(); // warn 68, bad 85
    assert_eq!(tone_for(temp, Some(50.0)), "");
    assert_eq!(tone_for(temp, Some(70.0)), "warn");
    assert_eq!(tone_for(temp, Some(90.0)), "bad");
    // exact boundaries are not "over"
    assert_eq!(tone_for(temp, Some(68.0)), "");
    assert_eq!(tone_for(temp, Some(85.0)), "warn");
}

#[test]
fn tone_for_higher_is_better() {
    let cat = Catalog::default();
    let base = cat.by_id("svc.rate").unwrap(); // no bounds
    assert_eq!(tone_for(base, Some(0.0)), "");
    // flipped direction: warn when dropping below the bound
    let spec = PanelSpec {
        id: "t",
        title: "t",
        unit: "",
        kind: EntityKind::Service,
        expr: "x",
        threshold: None,
        threshold_label: None,
        warn_at: Some(10.0),
        bad_at: Some(1.0),
        lower_is_better: false,
        metric: None,
        metric_type: None,
        top_n_by: None,
        top_n: 8,
        top_n_max: false,
        split: false,
        which: None,
    };
    assert_eq!(tone_for(&spec, Some(50.0)), "");
    assert_eq!(tone_for(&spec, Some(5.0)), "warn");
    assert_eq!(tone_for(&spec, Some(0.5)), "bad");
    // bad outranks warn even when both would match
    assert_eq!(tone_for(&spec, Some(0.0)), "bad");
}

#[test]
fn tone_for_missing_or_non_finite() {
    let cat = Catalog::default();
    let temp = cat.by_id("host.temp").unwrap();
    assert_eq!(tone_for(temp, None), "");
    assert_eq!(tone_for(temp, Some(f64::NAN)), "");
    assert_eq!(tone_for(temp, Some(f64::INFINITY)), "");
}

#[test]
fn default_catalog_specs_are_sane() {
    // Every spec has a resolvable id, a non-empty expr, and thresholds that
    // never contradict the lower_is_better direction (warn <= bad when
    // lower-is-better; bad <= warn otherwise).
    for p in Catalog::default().panels {
        assert!(!p.id.is_empty());
        assert!(!p.expr.is_empty());
        if let (Some(w), Some(b)) = (p.warn_at, p.bad_at) {
            if p.lower_is_better {
                assert!(w <= b, "{}: warn {} > bad {}", p.id, w, b);
            } else {
                assert!(b <= w, "{}: bad {} > warn {}", p.id, b, w);
            }
        }
        if let Some(t) = p.threshold {
            let bound = p.bad_at.unwrap_or(f64::INFINITY);
            assert!(t <= bound, "{}: threshold {} above bad {}", p.id, t, bound);
        }
    }
}

// temperature comes from node_exporter's hwmon collector, filtered to
// the CPU chips; node_cpu_temp_celsius is not a node_exporter metric.
#[test]
fn temperature_panel_reads_hwmon_cpu_chips() {
    let cat = Catalog::default();
    let temp = cat.panels.iter().find(|p| p.id == "host.temp").unwrap();
    let e = temp.render_expr("web1");
    assert!(
        e.starts_with("max by (instance) (node_hwmon_temp_celsius{"),
        "{e}"
    );
    assert!(e.contains("instance=~\"web1:[0-9]+\""), "{e}");
    assert!(
        e.contains("chip=~\"thermal_thermal_zone0|platform_coretemp_0|pci0000:00_0000:00:18_3\""),
        "{e}"
    );
    assert!(
        !e.contains("node_cpu_temp_celsius") && !e.contains("{temp_chips}"),
        "{e}"
    );
}

// --- the catalog is TOML, overridable by id --------------------------

#[test]
fn embedded_catalog_parses_with_every_panel() {
    let ids: Vec<&str> = catalog::build(None, "semconv")
        .unwrap()
        .iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(
        ids,
        vec![
            "host.cpu",
            "host.mem",
            "host.disk",
            "host.temp",
            "svc.p95",
            "svc.err",
            "svc.rate"
        ]
    );
}

#[test]
fn override_replaces_adds_and_removes_by_id() {
    let over = r#"
[[panel]]
id = "host.temp"
threshold = 75.0

[[panel]]
id = "host.disk"
enabled = false

[[panel]]
id = "host.load"
title = "load"
unit = ""
kind = "host"
expr = 'node_load1{{host_match}}'
"#;
    let p = catalog::build(Some(over), "semconv").unwrap();
    let temp = p.iter().find(|x| x.id == "host.temp").unwrap();
    assert_eq!(temp.threshold, Some(75.0), "field replaced");
    assert_eq!(temp.title, "cpu temperature", "other fields kept");
    assert!(
        p.iter().all(|x| x.id != "host.disk"),
        "enabled = false removes"
    );
    let load = p
        .iter()
        .find(|x| x.id == "host.load")
        .expect("new panel added");
    assert!(load
        .render_expr("web1")
        .contains("node_load1{instance=~\"web1:[0-9]+\"}"));
}

#[test]
fn mapping_selects_tagged_panels_and_bad_overrides_are_errors() {
    let over = r#"
[[panel]]
id = "svc.obi.rate"
title = "request rate"
kind = "service"
expr = 'sum(rate(http_server_request_duration_seconds_count{service="{entity}"}[5m]))'
mapping = "obi"
"#;
    assert!(catalog::build(Some(over), "semconv")
        .unwrap()
        .iter()
        .all(|p| p.id != "svc.obi.rate"));
    assert!(catalog::build(Some(over), "obi")
        .unwrap()
        .iter()
        .any(|p| p.id == "svc.obi.rate"));
    // a new panel without its required fields, an unknown key, a bad kind
    assert!(catalog::build(Some("[[panel]]\nid = \"x\"\n"), "semconv").is_err());
    assert!(catalog::build(
        Some("[[panel]]\nid = \"host.cpu\"\ncolour = \"red\"\n"),
        "semconv"
    )
    .is_err());
    assert!(catalog::build(
        Some("[[panel]]\nid = \"y\"\ntitle = \"t\"\nkind = \"db\"\nexpr = \"up\"\n"),
        "semconv"
    )
    .is_err());
}

// --- declared metric + type, cross-checked against metadata ----------

#[test]
fn panel_metric_and_type_parse_and_a_bad_type_is_a_load_error() {
    // An override replaces the declared type; the default's metric is kept.
    let p = catalog::build(
        Some("[[panel]]\nid = \"host.cpu\"\ntype = \"gauge\"\n"),
        "semconv",
    )
    .unwrap();
    let cpu = p.iter().find(|x| x.id == "host.cpu").unwrap();
    assert_eq!(
        cpu.metric,
        Some("node_cpu_seconds_total"),
        "default metric kept"
    );
    assert_eq!(
        cpu.metric_type,
        Some(catalog::MetricType::Gauge),
        "type replaced"
    );
    // The default catalog declares unambiguous metrics (host.mem has two).
    let d = catalog::build(None, "semconv").unwrap();
    let disk = d.iter().find(|x| x.id == "host.disk").unwrap();
    assert_eq!(disk.metric, Some("node_disk_written_bytes_total"));
    assert_eq!(disk.top_n_by, Some("device"), "a line per disk");
    assert_eq!(disk.metric_type, Some(catalog::MetricType::Counter));
    let p95 = d.iter().find(|x| x.id == "svc.p95").unwrap();
    // A histogram's metadata is keyed by the base name, not _bucket.
    assert_eq!(p95.metric, Some("http_server_request_duration_seconds"));
    assert_eq!(p95.metric_type, Some(catalog::MetricType::Histogram));
    // Any value other than counter/gauge/histogram is a load error, like a bad kind.
    assert!(catalog::build(
        Some("[[panel]]\nid = \"host.cpu\"\ntype = \"sum\"\n"),
        "semconv"
    )
    .is_err());
    // A metric without a type is fine: the cross-check needs both.
    assert!(catalog::build(
        Some("[[panel]]\nid = \"host.mem\"\nmetric = \"node_memory_MemTotal_bytes\"\n"),
        "semconv"
    )
    .is_ok());
}

// a panel declares its label dimension with top_n_by.
#[test]
fn top_n_by_parses_and_bad_values_are_load_errors() {
    let p = catalog::build(
        Some("[[panel]]\nid = \"host.cpu\"\ntop_n_by = \"mountpoint\"\ntop_n = 4\n"),
        "semconv",
    )
    .unwrap();
    let cpu = p.iter().find(|p| p.id == "host.cpu").unwrap();
    assert_eq!(cpu.top_n_by, Some("mountpoint"));
    assert_eq!(cpu.top_n, 4);
    // default top_n is 8
    let p = catalog::build(
        Some("[[panel]]\nid = \"host.cpu\"\ntop_n_by = \"mountpoint\"\n"),
        "semconv",
    )
    .unwrap();
    assert_eq!(p.iter().find(|p| p.id == "host.cpu").unwrap().top_n, 8);
    // invalid values are load errors, like a bad kind or type
    assert!(catalog::build(
        Some("[[panel]]\nid = \"host.cpu\"\ntop_n_by = \"not a label\"\n"),
        "semconv"
    )
    .is_err());
    assert!(catalog::build(
        Some("[[panel]]\nid = \"host.cpu\"\ntop_n_by = \"9lives\"\n"),
        "semconv"
    )
    .is_err());
    assert!(catalog::build(Some("[[panel]]\nid = \"host.cpu\"\ntop_n = 0\n"), "semconv").is_err());
    // a plain panel stays single-series; disk write is a line per disk (31 Oct)
    let d = catalog::build(None, "semconv").unwrap();
    assert!(d
        .iter()
        .all(|p| (p.id == "host.disk") == p.top_n_by.is_some() && p.top_n == 8));
    // disk write is a card per disk; split without a label is an error
    assert!(d.iter().all(|p| (p.id == "host.disk") == p.split));
    assert!(catalog::build(
        Some("[[panel]]\nid = \"host.cpu\"\nsplit = true\n"),
        "semconv"
    )
    .is_err());
}

#[test]
fn tone_for_boundaries_are_strict_and_bad_wins() {
    let spec = |warn_at: Option<f64>, bad_at: Option<f64>| PanelSpec {
        id: "x",
        title: "x",
        unit: "",
        kind: EntityKind::Host,
        expr: "up",
        threshold: None,
        threshold_label: None,
        warn_at,
        bad_at,
        lower_is_better: true,
        metric: None,
        metric_type: None,
        top_n_by: None,
        top_n: 8,
        top_n_max: false,
        split: false,
        which: None,
    };
    let s = spec(Some(70.0), Some(90.0));
    assert_eq!(tone_for(&s, Some(70.0)), "", "exactly warn is not over");
    assert_eq!(
        tone_for(&s, Some(90.0)),
        "warn",
        "exactly bad: not over bad, but over warn"
    );
    assert_eq!(tone_for(&s, Some(70.0001)), "warn");
    // past both bounds the bad tone wins
    assert_eq!(tone_for(&s, Some(95.0)), "bad");
    // warn only: no bad bound
    assert_eq!(tone_for(&spec(Some(5.0), None), Some(5.1)), "warn");
    assert_eq!(tone_for(&spec(None, Some(9.0)), Some(9.5)), "bad");
}

#[test]
fn metric_type_and_entity_kind_parse_roundtrip() {
    for (s, t) in [
        ("counter", catalog::MetricType::Counter),
        ("gauge", catalog::MetricType::Gauge),
        ("histogram", catalog::MetricType::Histogram),
    ] {
        assert_eq!(catalog::MetricType::parse(s), Some(t));
        assert_eq!(t.as_str(), s);
    }
    assert_eq!(catalog::MetricType::parse("summary"), None);
    assert_eq!(catalog::MetricType::parse("histo"), None);
    assert_eq!(catalog::MetricType::parse("Counter"), None, "case-exact");
    assert_eq!(EntityKind::parse("host"), Some(EntityKind::Host));
    assert_eq!(EntityKind::parse("service"), Some(EntityKind::Service));
    assert_eq!(EntityKind::parse("HOST"), None);
}

#[test]
fn panels_for_filters_by_kind_and_by_id_looks_up() {
    let cat = Catalog::default();
    let hosts = cat.panels_for(EntityKind::Host);
    let services = cat.panels_for(EntityKind::Service);
    assert!(hosts.iter().all(|p| p.kind == EntityKind::Host));
    assert!(services.iter().all(|p| p.kind == EntityKind::Service));
    assert!(hosts.iter().any(|p| p.id == "host.temp"));
    assert!(!hosts.iter().any(|p| p.id == "svc.p95"));
    assert!(!services.iter().any(|p| p.id == "host.temp"));
    assert!(cat.by_id("svc.err").is_some());
    assert!(cat.by_id("nope").is_none());
}

#[test]
fn a_new_panel_omitted_lower_is_better_defaults_true_and_keeps_top_n_8() {
    let p = catalog::build(
        Some("[[panel]]\nid = \"host.extra\"\ntitle = \"extra\"\nkind = \"host\"\nexpr = \"up\"\n"),
        "semconv",
    )
    .unwrap();
    let extra = p.iter().find(|x| x.id == "host.extra").unwrap();
    assert!(extra.lower_is_better, "default is lower-is-better");
    assert_eq!(extra.top_n, 8);
    assert_eq!(extra.unit, "", "no unit given: empty");
    // and an explicit lower_is_better = false sticks
    let p = catalog::build(
        Some(
            "[[panel]]\nid = \"host.extra\"\ntitle = \"extra\"\nkind = \"host\"\nexpr = \"up\"\nlower_is_better = false\n",
        ),
        "semconv",
    )
    .unwrap();
    assert!(
        !p.iter()
            .find(|x| x.id == "host.extra")
            .unwrap()
            .lower_is_better
    );
}
