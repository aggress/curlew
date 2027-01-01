// Contract versions, lenient parsing and the failed-set diff
// (report::contract_version, report::parse, report::failed_set_diff),
// beyond the module's own tests.
#[path = "mods/report.rs"]
mod report;

use report::{contract_version, failed_set_diff, parse, Item, ParseError, Run, Source, MAX_LINE};

fn run(label: &str, sources: &[(&str, &str, bool, u64, &[(&str, &str)])]) -> Run {
    Run {
        id: label.into(),
        label: label.into(),
        scheduled: true,
        sources: sources
            .iter()
            .map(|(n, st, trunc, fc, items)| Source {
                name: (*n).into(),
                status: (*st).into(),
                failed_count: *fc,
                truncated: *trunc,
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
fn contract_version_u32_boundary_and_exact_prefix() {
    assert_eq!(contract_version("status/4294967295"), Some(4294967295));
    assert_eq!(
        contract_version("status/4294967296"),
        None,
        "above u32::MAX is malformed"
    );
    assert_eq!(contract_version("status/00"), Some(0));
    assert_eq!(contract_version("STATUS/1"), None, "the prefix is exact");
    assert_eq!(contract_version("status/1 "), None);
    assert_eq!(contract_version("status/ 1"), None);
    assert_eq!(contract_version("status//1"), None);
    assert_eq!(contract_version("status/1/2"), None);
}

#[test]
fn parse_curlew_must_be_a_status_string() {
    assert_eq!(parse(r#"{"curlew":1}"#), Err(ParseError::NotAReport));
    assert_eq!(parse(r#"{"curlew":null}"#), Err(ParseError::NotAReport));
    assert_eq!(parse(""), Err(ParseError::NotAReport));
    assert_eq!(parse(r#"[1,2]"#), Err(ParseError::NotAReport));
    assert_eq!(parse(r#""just a string""#), Err(ParseError::NotAReport));
}

#[test]
fn parse_accepts_exactly_the_cap_and_rejects_one_byte_more() {
    let base = r#"{"curlew":"status/1","pad":""}"#;
    let exact = format!(
        r#"{{"curlew":"status/1","pad":"{}"}}"#,
        "x".repeat(MAX_LINE - base.len())
    );
    assert_eq!(exact.len(), MAX_LINE);
    assert!(
        parse(&exact).is_ok(),
        "the cap is inclusive: exactly 16 KB parses"
    );
    let over = format!(
        r#"{{"curlew":"status/1","pad":"{}"}}"#,
        "x".repeat(MAX_LINE - base.len() + 1)
    );
    assert_eq!(parse(&over), Err(ParseError::TooLong(MAX_LINE + 1)));
}

#[test]
fn parse_drops_null_and_wrong_typed_fields() {
    let r = parse(
        r#"{"curlew":"status/1","service":"s","generated_at":"soon","build":"nope","reporter":null,"run":null,"facts":null}"#,
    )
    .unwrap();
    assert_eq!(r.curlew, "status/1");
    assert_eq!(r.service, "s");
    assert_eq!(r.generated_at, 0, "a wrong type falls back to the default");
    assert!(r.build.is_none());
    assert!(r.reporter.is_none());
    assert!(r.run.is_none());
    assert!(r.facts.is_none());
    // An empty reporter object defaults to reachable.
    let r = parse(r#"{"curlew":"status/1","reporter":{}}"#).unwrap();
    assert!(r.reporter.as_ref().unwrap().reachable);
}

#[test]
fn diff_propagates_source_fields_and_keeps_source_order() {
    let now = run(
        "d2",
        &[
            ("b", "failed", true, 7, &[("X", "io")]),
            ("a", "partial", false, 2, &[("P", "config")]),
        ],
    );
    let earlier = run("d1", &[("a", "ok", false, 0, &[])]);
    let diff = failed_set_diff(&now, &[earlier]);
    let names: Vec<&str> = diff.iter().map(|d| d.source.as_str()).collect();
    assert_eq!(names, vec!["b", "a"], "the run's source order");
    let b = &diff[0];
    assert_eq!(b.status, "failed");
    assert_eq!(b.failed_count, 7);
    assert!(b.truncated);
    assert_eq!(b.against, None, "no earlier run has source b");
    let a = &diff[1];
    assert_eq!(a.status, "partial");
    assert_eq!(a.failed_count, 2);
    assert!(!a.truncated);
    assert_eq!(a.against.as_deref(), Some("d1"));
    assert_eq!(a.new.len(), 1);
    assert!(a.gone.is_empty() && a.same == 0);
}

#[test]
fn diff_looks_past_skipped_and_blocked_earlier_runs() {
    let now = run("d4", &[("s", "failed", false, 1, &[("X", "io")])]);
    let d3 = run("d3", &[("s", "blocked", false, 0, &[])]);
    let d2 = run("d2", &[("s", "skipped", false, 0, &[])]);
    let d1 = run("d1", &[("s", "failed", false, 1, &[("GONE", "io")])]);
    let d = failed_set_diff(&now, &[d3, d2, d1]);
    assert_eq!(d.len(), 1);
    assert_eq!(
        d[0].against.as_deref(),
        Some("d1"),
        "a source that did not run is skipped looking back"
    );
    assert_eq!(d[0].new.len(), 1);
    assert_eq!(d[0].gone.len(), 1);
    assert_eq!(d[0].same, 0);
}

#[test]
fn diff_counts_items_by_item_and_class_not_by_occurrence() {
    let now = run(
        "d2",
        &[("s", "failed", false, 2, &[("X", "io"), ("X", "io")])],
    );
    let earlier = run("d1", &[("s", "failed", false, 1, &[("X", "io")])]);
    let d = failed_set_diff(&now, &[earlier]);
    assert_eq!(d[0].same, 1, "duplicate entries collapse in the set");
    assert!(d[0].new.is_empty() && d[0].gone.is_empty());
}

#[test]
fn diff_of_a_run_with_no_sources_is_empty() {
    assert!(failed_set_diff(&run("d1", &[]), &[]).is_empty());
}
