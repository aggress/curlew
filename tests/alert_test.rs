// Integration tests for the alert state machine: full lifecycle, hold
// semantics (data gaps, low traffic), repeat gating, rule expansion, ack,
// and active counts.
#[path = "mods/alert.rs"]
mod alert;
#[path = "mods/config.rs"]
mod config;
#[path = "mods/db.rs"]
mod db;
#[path = "common/tmp.rs"]
mod tmp;

use alert::{ack, active_counts, expand_rules, step, State};
use config::{Rule, Severity};
use db::AlertState;

fn rule() -> Rule {
    Rule {
        id: "test".into(),
        summary: "test is bad".into(),
        description: "details".into(),
        expr: "up".into(),
        entity: "scorer".into(),
        severity: Severity::Page,
        for_duration: None,
        samples_expr: None,
        display: None,
        silence: Default::default(),
        renotify: None,
        gap: None,
        owner: None,
        unit: None,
    }
}

fn prev(state: &str, pending_since: Option<i64>, last_notified: Option<i64>) -> AlertState {
    AlertState {
        rule_id: "test".into(),
        entity: "scorer".into(),
        state: state.into(),
        since: 0,
        for_secs: 0,
        pending_since,
        last_notified,
        summary: "test is bad".into(),
        description: "details".into(),
        value: None,
    }
}

fn input(value: Option<f64>, data_ts: i64, samples: f64) -> alert::EvalInput<'static> {
    static R: std::sync::OnceLock<Rule> = std::sync::OnceLock::new();
    alert::EvalInput {
        rule: R.get_or_init(rule),
        value,
        samples,
        data_ts,
        wall_now: data_ts,
        for_secs: 120,
        min_samples: 20.0,
        silenced: false,
    }
}

#[test]
fn a_breach_with_no_for_is_pending_a_pass_before_it_notifies() {
    // relies on this: the pass that notifies finds the instance held,
    // so its display query is reserved and the sentence keeps its number.
    for from in ["absent", "resolved"] {
        let o = step(
            &prev(from, None, None),
            &alert::EvalInput {
                for_secs: 0,
                ..input(Some(5.0), 1000, 100.0)
            },
        );
        assert_eq!(o.next, State::Pending, "from {from}");
        assert!(!o.notify, "from {from}");
    }
}

#[test]
fn full_lifecycle_absent_pending_firing_acked_resolved() {
    // absent -> pending
    let p = prev("absent", None, None);
    let o = step(&p, &input(Some(5.0), 1000, 100.0));
    assert_eq!(o.next, State::Pending);
    assert_eq!(o.pending_since, Some(1000));
    assert!(!o.notify);

    // pending holds while below for_duration
    let p = prev("pending", Some(990), None);
    assert_eq!(
        step(&p, &input(Some(5.0), 1000, 100.0)).next,
        State::Pending
    );

    // pending -> firing once for_duration elapses (data clock)
    let p = prev("pending", Some(800), None);
    let o = step(&p, &input(Some(5.0), 1000, 100.0));
    assert_eq!(o.next, State::Firing);
    assert!(o.notify);
    assert_eq!(o.since, 1000);

    // firing -> acked is done by ack(); the machine itself leaves acked
    // alone while the condition stays true
    let p = prev("acked", None, None);
    let o = step(&p, &input(Some(5.0), 1100, 100.0));
    assert_eq!(o.next, State::Acked);

    // acked -> resolved when the condition clears
    let p = prev("acked", None, None);
    let o = step(&p, &input(Some(0.0), 1200, 100.0));
    assert_eq!(o.next, State::Resolved);
    assert!(o.notify); // "resolved" notification

    // resolved -> pending again on re-trigger
    let p = prev("resolved", None, None);
    let o = step(&p, &input(Some(5.0), 2000, 100.0));
    assert_eq!(o.next, State::Pending);
    assert_eq!(o.pending_since, Some(2000));
}

#[test]
fn data_gap_holds_pending_firing_acked() {
    for state in ["pending", "firing", "acked"] {
        let p = prev(state, Some(100), None);
        let o = step(&p, &input(None, 5000, 0.0));
        assert_eq!(
            o.next,
            State::parse(state),
            "{state} must hold through a gap"
        );
    }
}

#[test]
fn non_finite_value_holds_like_a_gap() {
    for v in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
        for state in ["pending", "firing", "acked"] {
            let p = prev(state, Some(100), None);
            let o = step(&p, &input(Some(v), 5000, 100.0));
            assert_eq!(o.next, State::parse(state), "{state} holds on {v}");
        }
        let o = step(&prev("absent", None, None), &input(Some(v), 5000, 100.0));
        assert_eq!(o.next, State::Absent, "{v} never opens an alert");
    }
}

#[test]
fn firing_repeats_while_condition_true() {
    let p = prev("firing", None, None);
    let o = step(&p, &input(Some(5.0), 1000, 100.0));
    assert_eq!(o.next, State::Firing);
    assert!(o.repeat, "unnotified firing alert repeats");
}

#[test]
fn repeat_interval_gates_repeat_notifications() {
    let p = prev("firing", None, Some(995)); // notified 5s ago
    let o = step(&p, &input(Some(5.0), 1000, 100.0));
    assert!(!o.repeat, "within the repeat interval: no repeat");

    let p = prev("firing", None, Some(1000 - 4 * 3600 - 1));
    let o = step(&p, &input(Some(5.0), 1000, 100.0));
    assert!(o.repeat, "past the repeat interval: repeat");

    // silenced: never repeats
    let p = prev("firing", None, None);
    let mut i = input(Some(5.0), 1000, 100.0);
    i.silenced = true;
    assert!(!step(&p, &i).repeat);
}

#[test]
fn acked_never_repeats_until_resolve() {
    let p = prev("acked", None, None);
    let o = step(&p, &input(Some(5.0), 1000, 100.0));
    assert!(!o.repeat);
}

#[test]
fn low_traffic_guard() {
    // pending: held, never fires, and never resolves
    let p = prev("pending", Some(800), None);
    assert_eq!(step(&p, &input(Some(5.0), 1000, 5.0)).next, State::Pending);
    // absent: never becomes pending
    let p = prev("absent", None, None);
    assert_eq!(step(&p, &input(Some(5.0), 1000, 5.0)).next, State::Absent);
    // resolved: low traffic alone must not re-trigger
    let p = prev("resolved", None, None);
    assert_eq!(step(&p, &input(Some(5.0), 1000, 5.0)).next, State::Resolved);
    // firing/acked: low traffic with data resolves
    for state in ["firing", "acked"] {
        let p = prev(state, None, None);
        assert_eq!(step(&p, &input(Some(5.0), 1000, 5.0)).next, State::Resolved);
    }
}

#[test]
fn condition_value_boundaries() {
    // non-nil but <= 0 is false
    for v in [0.0, -1.0, f64::NAN] {
        let p = prev("absent", None, None);
        assert_eq!(
            step(&p, &input(Some(v), 1000, 100.0)).next,
            State::Absent,
            "{v}"
        );
    }
}

#[test]
fn silenced_pending_fires_without_notification() {
    let p = prev("pending", Some(800), None);
    let mut i = input(Some(5.0), 1000, 100.0);
    i.silenced = true;
    let o = step(&p, &i);
    assert_eq!(o.next, State::Firing);
    assert!(!o.notify);
}

#[test]
fn expand_rules_host_service_and_specific() {
    let hosts = ["web1".to_string(), "db1".to_string()];
    let services = ["web".to_string()];

    let mut rh = rule();
    rh.entity = "__host__".into();
    let mut rs = rule();
    rs.entity = "__service__".into();
    let r_specific = rule(); // entity "scorer"

    let insts = expand_rules(
        &[rh.clone(), rs.clone(), r_specific.clone()],
        &hosts,
        &services,
    );
    assert_eq!(insts.len(), 4);
    let got: Vec<(String, String)> = insts
        .iter()
        .map(|i| (i.rule.id.clone(), i.entity.clone()))
        .collect();
    assert!(got.contains(&("test".into(), "web1".into())));
    assert!(got.contains(&("test".into(), "db1".into())));
    assert!(got.contains(&("test".into(), "web".into())));
    assert!(got.contains(&("test".into(), "scorer".into())));
    // expansion keeps severity
    assert!(insts.iter().all(|i| i.severity == Severity::Page));

    // no hosts -> __host__ expands to nothing; __service__ still expands
    let insts = expand_rules(&[rh, rs], &[], &services);
    assert_eq!(insts.len(), 1);
    assert_eq!(insts[0].entity, "web");
}

#[test]
fn ack_only_firing() {
    let dir = tmp::TmpDir::new("alert-test");
    let path = dir.join("alert.db");
    let db = db::Db::open(&path).unwrap();

    db.set_alert_state("r1", "e1", "pending", 10, 120, None, None, "s", "d", None)
        .unwrap();
    assert!(
        !ack(&db, "r1", "e1", 20, "ack").unwrap(),
        "pending cannot be acked"
    );

    db.set_alert_state(
        "r1",
        "e1",
        "firing",
        10,
        120,
        None,
        None,
        "s",
        "d",
        Some(3.0),
    )
    .unwrap();
    assert!(ack(&db, "r1", "e1", 20, "acknowledged from test").unwrap());

    let rows = db.load_alert_states().unwrap();
    assert_eq!(rows[0].state, "acked");
    // ack left the value in place
    assert_eq!(rows[0].value, Some(3.0));
    // ack keeps the alert's sentence; the note is not its title.
    assert_eq!(rows[0].summary, "s");

    // already acked -> no second ack
    assert!(!ack(&db, "r1", "e1", 30, "again").unwrap());

    // unknown rule -> false
    assert!(!ack(&db, "nope", "e1", 30, "x").unwrap());

    // an event was recorded
    let events = db.recent_events(10).unwrap();
    assert!(events
        .iter()
        .any(|e| e.state == "acked" && e.rule_id == "r1"));
}

#[test]
fn active_counts_badges_only_firing_and_acked() {
    let mk = |state: &str, rule: &str| AlertState {
        rule_id: rule.into(),
        entity: "e".into(),
        state: state.into(),
        since: 0,
        for_secs: 0,
        pending_since: None,
        last_notified: None,
        summary: String::new(),
        description: String::new(),
        value: None,
    };
    let states = vec![
        mk("firing", "r1"),
        mk("firing", "r1"),
        mk("acked", "r1"),
        mk("pending", "r1"),
        mk("resolved", "r2"),
        mk("absent", "r2"),
        mk("firing", "r2"),
    ];
    let counts = active_counts(&states);
    assert_eq!(counts.get("r1"), Some(&3));
    assert_eq!(counts.get("r2"), Some(&1));
}

#[test]
fn state_parse_as_str_roundtrip_and_unknown_is_absent() {
    for s in [
        State::Absent,
        State::Pending,
        State::Firing,
        State::Acked,
        State::Resolved,
    ] {
        assert_eq!(State::parse(s.as_str()), s);
    }
    assert_eq!(State::parse("bogus"), State::Absent);
}

#[test]
fn ack_event_records_the_note_as_description() {
    let dir = tmp::TmpDir::new("alert-ack-note");
    let db = db::Db::open(&dir.join("alert.db")).unwrap();
    db.set_alert_state(
        "r1",
        "e1",
        "firing",
        10,
        120,
        None,
        None,
        "s",
        "d",
        Some(3.0),
    )
    .unwrap();
    assert!(ack(&db, "r1", "e1", 20, "acknowledged from test").unwrap());
    let ev = db
        .recent_events(10)
        .unwrap()
        .into_iter()
        .find(|e| e.state == "acked")
        .unwrap();
    assert_eq!(ev.summary, "s");
    assert_eq!(ev.description, "acknowledged from test");
    assert_eq!(ev.value, Some(3.0));
}
