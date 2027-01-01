// PromQL template rendering (catalog::render, catalog::temp_chips_regex):
// multiple {entity} slots, entities that need no escaping today, no
// placeholder, and the set-once temp chips with escaping.
#[path = "mods/catalog.rs"]
mod catalog;
#[path = "mods/config.rs"]
mod config;

#[test]
fn render_substitutes_every_entity_slot() {
    let e = catalog::render(
        "rate(x_bucket{service=\"{entity}\"}[5m]) / rate(x_count{service=\"{entity}\"}[5m])",
        "scorer",
    );
    assert_eq!(
        e,
        "rate(x_bucket{service=\"scorer\"}[5m]) / rate(x_count{service=\"scorer\"}[5m])"
    );
    assert!(!e.contains("{entity}"));
}

#[test]
fn render_host_match_without_a_host_label_is_an_instance_selector() {
    // This binary never calls set_host_label, so {host_match} renders as
    // the instance regex, and the embedded {entity} is substituted last.
    let e = catalog::render("avg({host_match}) and up{service=\"{entity}\"}", "web1");
    assert_eq!(e, "avg(instance=~\"web1:[0-9]+\") and up{service=\"web1\"}");
}

#[test]
fn render_inserts_the_entity_raw() {
    // No escaping is applied: what the caller passes goes in verbatim,
    // including a regex metacharacter in an instance selector.
    assert_eq!(catalog::render("{entity}", "a\"b"), "a\"b");
    assert_eq!(
        catalog::render("up{instance=~\"{entity}:[0-9]+\"}", "pi.4"),
        "up{instance=~\"pi.4:[0-9]+\"}"
    );
}

#[test]
fn render_without_a_placeholder_is_inert() {
    assert_eq!(catalog::render("up", "web1"), "up");
    // A bare brace that is not the whole placeholder stays put.
    assert_eq!(
        catalog::render("histogram_quantile(0.9, {entit}", "web1"),
        "histogram_quantile(0.9, {entit}"
    );
}

#[test]
fn temp_chips_default_then_set_once_with_escaping() {
    // The default list, before anything is set in this binary.
    assert_eq!(
        catalog::temp_chips_regex(),
        "thermal_thermal_zone0|platform_coretemp_0|pci0000:00_0000:00:18_3"
    );
    // Set once: specials are regex-escaped and the backslashes doubled
    // for the quoted PromQL string.
    catalog::set_temp_chips(&["zone.0".into(), "a+b".into()]);
    assert_eq!(catalog::temp_chips_regex(), "zone\\\\.0|a\\\\+b");
    // Set-once: a second set is ignored.
    catalog::set_temp_chips(&["other".into()]);
    assert_eq!(catalog::temp_chips_regex(), "zone\\\\.0|a\\\\+b");
}
