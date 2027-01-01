// with [discovery] host_label set, `{host_match}` renders as the
// label selector and rule rows match on it. A separate test binary because
// the label is a set-once global (as at boot).
#[path = "mods/catalog.rs"]
mod catalog;
#[path = "mods/config.rs"]
mod config;

#[test]
fn host_match_renders_the_host_label() {
    catalog::set_host_label(Some("host"));
    let cat = catalog::Catalog::default();
    let temp = cat.panels.iter().find(|p| p.id == "host.temp").unwrap();
    let e = temp.render_expr("web1");
    assert!(e.contains("host=\"web1\""), "{e}");
    assert!(!e.contains("instance=~"), "{e}");
    assert_eq!(
        catalog::render("up{{host_match}} == bool 0", "db1"),
        "up{host=\"db1\"} == bool 0"
    );
}
