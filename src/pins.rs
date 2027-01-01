//! turning a metric into a card.
//!
//! A pinned metric is a catalog panel made in the UI. This module holds the
//! curated host suggestions and the rules that shape a raw metric into a
//! sensible chart from its metadata type — the UI never sends PromQL; it
//! sends a metric name or a suggestion key and the server builds the query.

use crate::catalog::EntityKind;

/// One chart a metric becomes.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Shaped {
    pub title: String,
    pub unit: String,
    /// `{entity}`-templated PromQL (rendered with `catalog::render`).
    pub expr: String,
}

/// A curated host chart.
pub struct Suggestion {
    pub key: &'static str,
    pub title: &'static str,
    pub unit: &'static str,
    /// `{host_match}`-templated PromQL (rendered with `catalog::render`).
    pub expr: &'static str,
    /// The metric this chart needs (the picker filters by what the host exports).
    pub metric: &'static str,
    /// the chart's "which one" — an instant PromQL returning the
    /// deciding series with its labels, the label name to read, and the word
    /// the poller puts in the title ("disk used (fullest: /var)").
    pub which: Option<(&'static str, &'static str, &'static str)>,
    /// One line per value of this label; the headline is the largest line.
    pub per: Option<&'static str>,
}

pub const HOST_SUGGESTIONS: &[Suggestion] = &[
    Suggestion {
        key: "net.rx",
        title: "network in",
        unit: "MB/s",
        expr: r#"sum(rate(node_network_receive_bytes_total{{host_match},device!~"lo|veth.*|docker.*|br-.*"}[5m])) / 1e6"#,
        metric: "node_network_receive_bytes_total",
        which: None,
        per: None,
    },
    Suggestion {
        key: "net.tx",
        title: "network out",
        unit: "MB/s",
        expr: r#"sum(rate(node_network_transmit_bytes_total{{host_match},device!~"lo|veth.*|docker.*|br-.*"}[5m])) / 1e6"#,
        metric: "node_network_transmit_bytes_total",
        which: None,
        per: None,
    },
    Suggestion {
        // The key predates "used" (owner, 31 Oct: used reads better than free); stored pins keep it.
        // Used as df counts it: blocks reserved for root are neither used nor available.
        key: "fs.free",
        title: "disk used (fullest filesystem)",
        unit: "%",
        expr: r#"max by (mountpoint) ((node_filesystem_size_bytes{{host_match},fstype!~"tmpfs|overlay|squashfs|vfat"} - node_filesystem_free_bytes{{host_match},fstype!~"tmpfs|overlay|squashfs|vfat"}) / ((node_filesystem_size_bytes{{host_match},fstype!~"tmpfs|overlay|squashfs|vfat"} - node_filesystem_free_bytes{{host_match},fstype!~"tmpfs|overlay|squashfs|vfat"}) + node_filesystem_avail_bytes{{host_match},fstype!~"tmpfs|overlay|squashfs|vfat"})) * 100"#,
        metric: "node_filesystem_avail_bytes",
        which: Some((
            r#"topk(1, (node_filesystem_size_bytes{{host_match},fstype!~"tmpfs|overlay|squashfs|vfat"} - node_filesystem_free_bytes{{host_match},fstype!~"tmpfs|overlay|squashfs|vfat"}) / ((node_filesystem_size_bytes{{host_match},fstype!~"tmpfs|overlay|squashfs|vfat"} - node_filesystem_free_bytes{{host_match},fstype!~"tmpfs|overlay|squashfs|vfat"}) + node_filesystem_avail_bytes{{host_match},fstype!~"tmpfs|overlay|squashfs|vfat"}))"#,
            "mountpoint",
            "fullest",
        )),
        per: Some("mountpoint"),
    },
    Suggestion {
        key: "load1",
        title: "load (1 min)",
        unit: "",
        expr: r#"max(node_load1{{host_match}})"#,
        metric: "node_load1",
        which: None,
        per: None,
    },
    Suggestion {
        key: "swap",
        title: "swap used",
        unit: "%",
        expr: r#"(1 - sum(node_memory_SwapFree_bytes{{host_match}}) / sum(node_memory_SwapTotal_bytes{{host_match}})) * 100"#,
        metric: "node_memory_SwapTotal_bytes",
        which: None,
        per: None,
    },
    Suggestion {
        key: "psi.mem",
        title: "memory pressure",
        unit: "%",
        expr: r#"max(rate(node_pressure_memory_waiting_seconds_total{{host_match}}[5m])) * 100"#,
        metric: "node_pressure_memory_waiting_seconds_total",
        which: None,
        per: None,
    },
    Suggestion {
        key: "disk.busy",
        title: "disk busy (busiest device)",
        unit: "%",
        expr: r#"max(rate(node_disk_io_time_seconds_total{{host_match}}[5m])) * 100"#,
        metric: "node_disk_io_time_seconds_total",
        which: Some((
            r#"topk(1, rate(node_disk_io_time_seconds_total{{host_match}}[5m]))"#,
            "device",
            "busiest",
        )),
        per: None,
    },
    Suggestion {
        key: "systemd.failed",
        title: "failed systemd units",
        unit: "",
        expr: r#"sum(node_systemd_unit_state{{host_match},state="failed"})"#,
        metric: "node_systemd_unit_state",
        which: None,
        per: None,
    },
    Suggestion {
        key: "clock.offset",
        title: "clock offset",
        unit: "ms",
        expr: r#"max(abs(node_timex_offset_seconds{{host_match}})) * 1000"#,
        metric: "node_timex_offset_seconds",
        which: None,
        per: None,
    },
    Suggestion {
        key: "uptime",
        title: "uptime",
        unit: "h",
        expr: r#"(time() - max(node_boot_time_seconds{{host_match}})) / 3600"#,
        metric: "node_boot_time_seconds",
        which: None,
        per: None,
    },
    Suggestion {
        key: "filefd",
        title: "open files",
        unit: "",
        expr: r#"max(node_filefd_allocated{{host_match}})"#,
        metric: "node_filefd_allocated",
        which: None,
        per: None,
    },
];

pub fn suggestion(key: &str) -> Option<Shaped> {
    HOST_SUGGESTIONS
        .iter()
        .find(|s| s.key == key)
        .map(|s| Shaped {
            title: s.title.to_string(),
            unit: s.unit.to_string(),
            expr: s.expr.to_string(),
        })
}

/// the "which one" data of the suggestion a pin row came from — by
/// suggestion key (a pin's `source`), or by expr when the key was not stored.
pub fn which_for(source: &str, expr: &str) -> Option<(&'static str, &'static str, &'static str)> {
    HOST_SUGGESTIONS
        .iter()
        .find(|s| s.key == source || s.expr == expr)
        .and_then(|s| s.which)
}

/// The label a suggestion's pin draws one line per value of.
pub fn per_for(source: &str, expr: &str) -> Option<&'static str> {
    HOST_SUGGESTIONS
        .iter()
        .find(|s| s.key == source || s.expr == expr)
        .and_then(|s| s.per)
}

/// The selector that scopes a metric to one entity of `kind`.
fn selector(kind: EntityKind) -> &'static str {
    match kind {
        EntityKind::Host => "{host_match}",
        EntityKind::Service => r#"service="{entity}""#,
    }
}

/// "node_network_receive_errs_total" -> "network receive errs".
pub fn humanize(metric: &str) -> String {
    let mut s = metric.trim_start_matches("node_").to_string();
    for suf in [
        "_bucket", "_total", "_bytes", "_seconds", "_ratio", "_celsius",
    ] {
        if let Some(t) = s.strip_suffix(suf) {
            s = t.to_string();
        }
    }
    s.replace('_', " ")
}

/// The family a metric is listed under: the word after a known prefix
/// ("node_network_…" -> "network", "mi_source_…" -> "source").
pub fn family(metric: &str) -> String {
    let parts: Vec<&str> = metric.split('_').collect();
    match parts.as_slice() {
        [p, f, ..] if matches!(*p, "node" | "mi" | "process" | "go" | "http" | "prometheus") => {
            f.to_string()
        }
        [f, ..] => f.to_string(),
        [] => String::new(),
    }
}

/// shape a raw metric by its metadata type. None when it
/// does not make a sensible single chart (info/stateset/summary/untyped
/// build info).
pub fn shape(metric: &str, mtype: &str, kind: EntityKind) -> Option<Shaped> {
    let sel = selector(kind);
    let title = humanize(metric);
    let (expr, unit) = if mtype == "info"
        || mtype == "stateset"
        || mtype == "summary"
        || metric.ends_with("_info")
    {
        return None;
    } else if mtype == "histogram" || metric.ends_with("_bucket") {
        let base = metric.trim_end_matches("_bucket");
        let unit = if base.ends_with("_seconds") { "s" } else { "" };
        (
            format!("histogram_quantile(0.95, sum by (le) (rate({base}_bucket{{{sel}}}[5m])))"),
            unit,
        )
    } else if mtype == "counter" || metric.ends_with("_total") {
        let rate = format!("sum(rate({metric}{{{sel}}}[5m]))");
        if metric.ends_with("_bytes_total") {
            (format!("{rate} / 1e6"), "MB/s")
        } else if metric.ends_with("_seconds_total") {
            // seconds per second = a share of time
            (format!("{rate} * 100"), "%")
        } else {
            (rate, "/s")
        }
    } else if metric.ends_with("_timestamp_seconds") {
        (format!("(time() - max({metric}{{{sel}}})) / 3600"), "h ago")
    } else if metric.ends_with("_bytes") {
        (format!("sum({metric}{{{sel}}}) / 1e9"), "GB")
    } else if metric.ends_with("_ratio") {
        (format!("max({metric}{{{sel}}}) * 100"), "%")
    } else if metric.ends_with("_celsius") {
        (format!("max({metric}{{{sel}}})"), "°C")
    } else if metric.ends_with("_seconds") {
        (format!("max({metric}{{{sel}}})"), "s")
    } else {
        (format!("max({metric}{{{sel}}})"), "")
    };
    let title = match unit {
        "/s" => format!("{title} /s"),
        "h ago" => format!("{title} (age)"),
        _ => title,
    };
    Some(Shaped {
        title,
        unit: unit.to_string(),
        expr,
    })
}

#[cfg(test)]
mod suggestion_tests {
    use super::*;

    /// regression: every suggestion and which-query renders to a
    /// selector that closes once — `{{host_match},label!~"…"}` — never
    /// `{host="x"},label…}` (a stray brace sent malformed PromQL to web1).
    #[test]
    fn suggestion_queries_render_to_well_formed_selectors() {
        for s in HOST_SUGGESTIONS {
            let mut exprs = vec![s.expr];
            if let Some((w, _, _)) = s.which {
                exprs.push(w);
            }
            for e in exprs {
                let r = crate::catalog::render(e, "build1");
                assert!(!r.contains("},"), "{}: malformed selector: {r}", s.key);
                assert_eq!(
                    r.matches('{').count(),
                    r.matches('}').count(),
                    "{}: {r}",
                    s.key
                );
                assert!(
                    !r.contains("{{") && !r.contains("}}"),
                    "{}: unrendered braces: {r}",
                    s.key
                );
            }
        }
    }
}
