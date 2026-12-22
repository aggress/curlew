// a raw metric becomes a sensible chart by its type; the
// UI never sends PromQL.
#[path = "mods/catalog.rs"]
mod catalog;
#[path = "mods/config.rs"]
mod config;
#[path = "mods/pins.rs"]
mod pins;

use catalog::EntityKind::{Host, Service};

#[test]
fn counters_become_rates_and_units_follow_the_name() {
    let s = pins::shape("node_network_receive_bytes_total", "counter", Host).unwrap();
    assert_eq!(s.unit, "MB/s");
    assert_eq!(
        s.expr,
        "sum(rate(node_network_receive_bytes_total{{host_match}}[5m])) / 1e6"
    );
    let s = pins::shape(
        "node_pressure_memory_waiting_seconds_total",
        "counter",
        Host,
    )
    .unwrap();
    assert_eq!(
        (s.unit.as_str(), s.expr.ends_with("* 100")),
        ("%", true),
        "seconds per second is a share of time"
    );
    let s = pins::shape("node_context_switches_total", "counter", Host).unwrap();
    assert_eq!(s.unit, "/s");
    assert_eq!(s.title, "context switches /s");
}

#[test]
fn gauges_histograms_and_what_is_not_offered() {
    assert_eq!(
        pins::shape("node_memory_Cached_bytes", "gauge", Host)
            .unwrap()
            .unit,
        "GB"
    );
    assert_eq!(
        pins::shape("node_boot_time_seconds", "gauge", Host)
            .unwrap()
            .unit,
        "s"
    );
    assert_eq!(
        pins::shape("mi_source_last_ok_timestamp_seconds", "gauge", Service)
            .unwrap()
            .unit,
        "h ago"
    );
    let h = pins::shape(
        "http_server_request_duration_seconds_bucket",
        "histogram",
        Service,
    )
    .unwrap();
    assert!(h.expr.starts_with("histogram_quantile(0.95, sum by (le) (rate(http_server_request_duration_seconds_bucket{service=\"{entity}\"}"), "{}", h.expr);
    assert!(
        pins::shape("node_uname_info", "gauge", Host).is_none(),
        "info metrics are not charts"
    );
    assert!(pins::shape("node_x", "stateset", Host).is_none());
}

#[test]
fn suggestions_and_families() {
    let s = pins::suggestion("fs.free").unwrap();
    assert_eq!(s.unit, "%");
    assert!(pins::suggestion("nope").is_none());
    assert_eq!(pins::family("node_network_receive_bytes_total"), "network");
    assert_eq!(
        pins::family("mi_source_last_ok_timestamp_seconds"),
        "source"
    );
    assert_eq!(
        pins::humanize("node_network_receive_errs_total"),
        "network receive errs"
    );
    // Every suggestion (and its which-query) renders to plain PromQL for a host.
    for s in pins::HOST_SUGGESTIONS {
        let r = catalog::render(s.expr, "web1");
        assert!(
            !r.contains("{host_match}") && !r.contains("{entity}"),
            "{}: {}",
            s.key,
            r
        );
        if let Some((w, l, _)) = s.which {
            let r = catalog::render(w, "web1");
            assert!(
                !r.contains("{host_match}") && !r.contains("{entity}"),
                "{} which: {}",
                s.key,
                r
            );
            assert!(!l.is_empty());
        }
    }
    // the which data, matched by key and by expr.
    let w = pins::which_for("fs.free", "").unwrap();
    assert_eq!((w.1, w.2), ("mountpoint", "fullest"));
    let s = pins::suggestion("disk.busy").unwrap();
    assert!(pins::which_for("", &s.expr).is_some());
    assert!(pins::which_for("load1", "").is_none());
    assert!(pins::which_for("nope", "").is_none());
}

#[test]
fn humanize_strips_the_suffix_chain() {
    // suffixes are stripped in a chain: "_bytes_total" loses both
    assert_eq!(
        pins::humanize("node_network_receive_bytes_total"),
        "network receive"
    );
    assert_eq!(pins::humanize("node_cpu_temp_celsius"), "cpu temp");
    assert_eq!(pins::humanize("node_x_ratio"), "x");
    // no known prefix: only suffixes and underscores are touched
    assert_eq!(
        pins::humanize("mi_source_published_at"),
        "mi source published at"
    );
}

#[test]
fn family_falls_back_to_the_first_word() {
    assert_eq!(pins::family("up"), "up");
    assert_eq!(pins::family(""), "");
    assert_eq!(pins::family("http_server_requests_total"), "server");
    assert_eq!(pins::family("go_gc_duration_seconds"), "gc");
    // an unknown prefix is not special-cased: first word it is
    assert_eq!(pins::family("foo_bar_baz"), "foo");
}

#[test]
fn shape_handles_ratio_celsius_untyped_and_service_selectors() {
    let r = pins::shape("node_vmstat_oom_kill_ratio", "gauge", Host).unwrap();
    assert_eq!(
        (r.unit.as_str(), r.expr.as_str()),
        ("%", "max(node_vmstat_oom_kill_ratio{{host_match}}) * 100")
    );
    let c = pins::shape("node_cpu_temp_celsius", "gauge", Host).unwrap();
    assert_eq!(
        (c.unit.as_str(), c.expr.as_str()),
        ("°C", "max(node_cpu_temp_celsius{{host_match}})")
    );
    // nothing recognisable: a plain max, no unit
    let u = pins::shape("mi_weird_gauge", "untyped", Service).unwrap();
    assert_eq!(
        (u.unit.as_str(), u.expr.as_str()),
        ("", r#"max(mi_weird_gauge{service="{entity}"})"#)
    );
    assert_eq!(u.title, "mi weird gauge");
    // a service counter is scoped by the service label, not host_match
    let s = pins::shape("scorer_events_total", "counter", Service).unwrap();
    assert_eq!(
        s.expr,
        r#"sum(rate(scorer_events_total{service="{entity}"}[5m]))"#
    );
    // a seconds histogram reads as seconds
    assert_eq!(
        pins::shape(
            "http_server_request_duration_seconds_bucket",
            "histogram",
            Service
        )
        .unwrap()
        .unit,
        "s"
    );
}
