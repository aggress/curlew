// The query reserve the poller budgets panels around
// (alert::rule_reserve) and the repeat interval (alert::repeat_secs).
#[path = "mods/alert.rs"]
mod alert;
#[path = "mods/config.rs"]
mod config;
#[path = "mods/db.rs"]
mod db;

use config::{Dur, Rule, Severity};

fn rule(expr: &str, samples_expr: Option<&str>, display: Option<&str>) -> Rule {
    Rule {
        id: "test".into(),
        summary: "test is bad".into(),
        description: "details".into(),
        expr: expr.into(),
        entity: "scorer".into(),
        severity: Severity::Page,
        for_duration: None,
        samples_expr: samples_expr.map(|s| s.into()),
        display: display.map(|s| s.into()),
        silence: Default::default(),
        renotify: None,
        gap: None,
        owner: None,
        unit: None,
    }
}

fn inst(rule: Rule, entity: &str) -> alert::Instance {
    alert::Instance {
        rule,
        entity: entity.into(),
        severity: Severity::Page,
    }
}

#[test]
fn rule_reserve_counts_expr_plus_each_optional_query() {
    assert_eq!(
        alert::rule_reserve(&[inst(rule("up", None, None), "scorer")], |_| false),
        1,
        "the expr alone"
    );
    assert_eq!(
        alert::rule_reserve(
            &[inst(
                rule("up", Some("sum(increase(x[5m]))"), None),
                "scorer"
            )],
            |_| false
        ),
        2,
        "the samples query"
    );
    assert_eq!(
        alert::rule_reserve(
            &[inst(
                rule("up", None, Some("node_cpu_temp_celsius")),
                "web1"
            )],
            |_| false
        ),
        2,
        "the display query"
    );
    assert_eq!(
        alert::rule_reserve(&[inst(rule("up", Some("s"), Some("d")), "web1")], |_| false),
        3,
        "expr plus both optionals"
    );
}

#[test]
fn rule_reserve_is_zero_for_builtin_rules_without_an_expr() {
    // Built-in relay-gap rules carry no expr and query nothing.
    let relay = rule("", None, None);
    assert_eq!(alert::rule_reserve(&[inst(relay, "web1")], |_| false), 0);
    assert_eq!(alert::rule_reserve(&[], |_| false), 0);
}

#[test]
fn rule_reserve_sums_across_instances_of_one_rule() {
    let r = rule("up", Some("s"), None);
    let instances = vec![
        inst(r.clone(), "web1"),
        inst(r.clone(), "build1"),
        inst(rule("", None, None), "scorer"),
    ];
    assert_eq!(alert::rule_reserve(&instances, |_| false), 4, "2 + 2 + 0");
}

#[test]
fn rule_reserve_keeps_display_queries_for_held_rules_plus_headroom() {
    // a display query runs only while its rule holds, so 20 rules
    // with one reserve their 20 exprs, the held ones' displays and
    // DISPLAY_HEADROOM more for new breaches, not 20 displays every pass.
    let instances: Vec<_> = (0..20)
        .map(|n| inst(rule("up", None, Some("d")), &format!("h{n}")))
        .collect();
    let h = alert::DISPLAY_HEADROOM;
    assert_eq!(alert::rule_reserve(&instances, |_| false), 20 + h);
    assert_eq!(
        alert::rule_reserve(&instances, |i| i.entity == "h3" || i.entity == "h7"),
        20 + 2 + h
    );
    assert_eq!(
        alert::rule_reserve(&instances, |_| true),
        40,
        "never more displays than rules have"
    );
}

#[test]
fn repeat_secs_reads_the_duration_in_seconds() {
    assert_eq!(alert::repeat_secs(Dur::from_secs(4 * 3600)), 14400);
    assert_eq!(alert::repeat_secs(Dur::from_secs(0)), 0);
    assert_eq!(
        alert::repeat_secs(Dur::from_secs(90 * 24 * 3600)),
        7_776_000
    );
}
