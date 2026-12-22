use std::collections::HashMap;

use crate::config::{Dur, Rule, Severity};
use crate::db::{AlertState, Db};

/// Phase-1 alert state machine.
///
/// ```text
/// absent ──cond──► pending ──for_duration elapses──► firing
///                    │                                 │
///                    └──cond false────────────────────► resolved
/// firing ──ack─────► firing (acked flag) ──cond false──► resolved
/// ```
///
/// Invariants (design docs §4.1 / ARCHITECTURE.md):
/// - evaluation advances on the newest *data* timestamp, not wall clock;
/// - a data gap (no sample / nil) never resolves or clears an alert;
/// - low-traffic guard: fewer than `min_samples` samples holds the alert;
/// - restart reconciliation re-derives state from the backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Absent,
    Pending,
    Firing,
    Acked,
    Resolved,
}

/// The outcome of evaluating one rule instance against the latest data.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct EvalInput<'a> {
    pub rule: &'a Rule,
    /// The condition value (None = no data / nil result).
    pub value: Option<f64>,
    /// Sample count in the rate window (for the low-traffic guard).
    pub samples: f64,
    /// Newest data timestamp (seconds) for this rule's data source.
    pub data_ts: i64,
    /// Wall-clock now (seconds), for notification bookkeeping only.
    pub wall_now: i64,
    pub for_secs: i64,
    pub min_samples: f64,
    pub silenced: bool,
}

#[derive(Debug, Clone)]
pub struct EvalOutput {
    pub next: State,
    /// Seconds the condition has been continuously true (data clock).
    pub pending_since: Option<i64>,
    pub since: i64,
    /// Whether a notification should be sent on this transition.
    pub notify: bool,
    /// Whether the repeat-notify interval has elapsed for a firing/acked alert.
    pub repeat: bool,
}

/// Pure state transition. No I/O — unit-testable against worked examples.
pub fn step(prev: &AlertState, input: &EvalInput) -> EvalOutput {
    let cur = State::parse(&prev.state);
    // A non-finite value is broken data, so it
    // counts as a gap, not a recovery.
    let value = input.value.filter(|v| v.is_finite());
    let cond_true = value.is_some_and(|v| v > 0.0);
    let low_traffic = input.samples < input.min_samples;

    // Data gap: no data, or data older than the gap threshold is treated by
    // the caller (data_ts). Here: nil value never transitions out of
    // pending/firing/acked.
    let no_data = value.is_none();

    let mut out = EvalOutput {
        next: cur,
        pending_since: prev.pending_since,
        since: prev.since,
        notify: false,
        repeat: false,
    };

    match cur {
        State::Absent => {
            if cond_true && !low_traffic && !no_data {
                out.next = State::Pending;
                out.pending_since = Some(input.data_ts);
                out.since = input.data_ts;
            }
        }
        State::Pending => {
            if no_data || (cond_true && low_traffic) {
                // hold; a data gap or low traffic never clears a pending alert
            } else if !cond_true {
                out.next = State::Resolved;
                out.pending_since = None;
                out.since = input.data_ts;
            } else if input.data_ts - prev.pending_since.unwrap_or(input.data_ts) >= input.for_secs
            {
                out.next = State::Firing;
                out.since = input.data_ts;
                out.notify = !input.silenced;
            }
        }
        State::Firing => {
            if no_data {
                // hold firing through a data gap
                out.repeat = should_repeat(prev, input, true);
            } else if !cond_true || low_traffic {
                out.next = State::Resolved;
                out.since = input.data_ts;
                out.notify = !input.silenced; // "resolved" notification
            } else {
                out.repeat = should_repeat(prev, input, true);
            }
        }
        State::Acked => {
            if no_data {
                out.next = State::Acked;
            } else if !cond_true || low_traffic {
                out.next = State::Resolved;
                out.since = input.data_ts;
                out.notify = !input.silenced;
            } else {
                out.repeat = should_repeat(prev, input, false);
            }
        }
        State::Resolved => {
            if cond_true && !low_traffic && !no_data {
                out.next = State::Pending;
                out.pending_since = Some(input.data_ts);
                out.since = input.data_ts;
            }
        }
    }

    out
}

fn should_repeat(prev: &AlertState, input: &EvalInput, include_unacked: bool) -> bool {
    if input.silenced {
        return false;
    }
    // Repeat notifications only for firing (unacked). Acked suppresses
    // repeats until resolve (design decision D5 semantics).
    if !include_unacked {
        return false;
    }
    match prev.last_notified {
        None => true,
        Some(t) => {
            // We don't store the repeat interval in AlertState; caller sets
            // it via a second arg. For the pure fn we approximate with the
            // data clock advancing; the poller passes wall clock and the
            // interval separately.
            input.wall_now - t >= REPEAT_HOURS_FALLBACK
        }
    }
}

/// Fallback repeat interval when the poller does not override it.
pub const REPEAT_HOURS_FALLBACK: i64 = 4 * 3600;

/// Compute the repeat interval in seconds from config (exposed for the
/// poller, which passes it into notification scheduling).
#[allow(dead_code)]
pub fn repeat_secs(dur: Dur) -> i64 {
    dur.secs()
}

impl State {
    pub fn parse(s: &str) -> Self {
        match s {
            "pending" => Self::Pending,
            "firing" => Self::Firing,
            "acked" => Self::Acked,
            "resolved" => Self::Resolved,
            _ => Self::Absent,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Pending => "pending",
            Self::Firing => "firing",
            Self::Acked => "acked",
            Self::Resolved => "resolved",
        }
    }
}

/// A rule instance after entity expansion ("__host__" -> each host).
#[derive(Debug, Clone)]
pub struct Instance {
    pub rule: Rule,
    pub entity: String,
    pub severity: Severity,
}

/// Expand configured rules into concrete (rule, entity) instances.
pub fn expand_rules(rules: &[Rule], hosts: &[String], services: &[String]) -> Vec<Instance> {
    let mut out = Vec::new();
    for r in rules {
        if r.entity == "__host__" {
            for h in hosts {
                out.push(Instance {
                    rule: r.clone(),
                    entity: h.clone(),
                    severity: r.severity,
                });
            }
        } else if r.entity == "__service__" {
            for s in services {
                out.push(Instance {
                    rule: r.clone(),
                    entity: s.clone(),
                    severity: r.severity,
                });
            }
        } else {
            out.push(Instance {
                rule: r.clone(),
                entity: r.entity.clone(),
                severity: r.severity,
            });
        }
    }
    out
}

/// `display` queries reserved for rules that newly breach in a pass.
/// A breach enters Pending first (never Firing in the same pass, `evaluate`),
/// so by the pass that notifies, its state is held and its display reserved:
/// a notification never loses its number (DESIGN §4) to this budget.
pub const DISPLAY_HEADROOM: usize = 8;

/// how many queries the poller's pass() spends on these instances
/// before any panel: one per instance with an expr (the expr itself), plus
/// its `samples_expr` when set. A `display` runs only while the condition
/// holds, so it is reserved for instances `active` says hold now,
/// plus DISPLAY_HEADROOM for new breaches. Built-in relay-gap rules query
/// nothing. Shared by the poller (which budgets panels around it) and doctor
/// (which checks the cap fits it), so the two never drift apart.
pub fn rule_reserve(instances: &[Instance], active: impl Fn(&Instance) -> bool) -> usize {
    let live: Vec<&Instance> = instances
        .iter()
        .filter(|i| !i.rule.expr.is_empty())
        .collect();
    let displays = live.iter().filter(|i| i.rule.display.is_some()).count();
    let held = live
        .iter()
        .filter(|i| i.rule.display.is_some() && active(i))
        .count();
    let base: usize = live
        .iter()
        .map(|i| 1 + usize::from(i.rule.samples_expr.is_some()))
        .sum();
    base + (held + DISPLAY_HEADROOM).min(displays)
}

/// Apply an ack to a rule instance: firing -> acked. Returns true if the
/// state actually changed. DB errors propagate to the caller —
/// this runs inside request handlers, so it must not panic.
pub fn ack(
    db: &Db,
    rule_id: &str,
    entity: &str,
    wall_now: i64,
    summary: &str,
) -> Result<bool, rusqlite::Error> {
    let states = db.load_alert_states()?;
    let Some(cur) = states
        .iter()
        .find(|s| s.rule_id == rule_id && s.entity == entity)
    else {
        return Ok(false);
    };
    if cur.state != "firing" {
        return Ok(false);
    }
    // the alert keeps its sentence (the card and feed still read
    // "web1 is running hot (73.3 °C)"); how it was acked goes on the event
    // row, as its description.
    db.set_alert_state(
        rule_id,
        entity,
        "acked",
        cur.since,
        cur.for_secs,
        cur.pending_since,
        cur.last_notified,
        &cur.summary,
        &cur.description,
        cur.value,
    )?;
    db.insert_alert_event(
        wall_now,
        rule_id,
        entity,
        "acked",
        &cur.summary,
        summary,
        cur.value,
        None,
    )?;
    Ok(true)
}

/// the toast's Undo — acked -> firing, the sentence and
/// notification clock kept, so nothing pages again. Its event is "unacked",
/// not "firing", which would restart the feed's "since". True if it changed.
pub fn unack(
    db: &Db,
    rule_id: &str,
    entity: &str,
    wall_now: i64,
    summary: &str,
) -> Result<bool, rusqlite::Error> {
    let states = db.load_alert_states()?;
    let Some(cur) = states
        .iter()
        .find(|s| s.rule_id == rule_id && s.entity == entity && s.state == "acked")
    else {
        return Ok(false);
    };
    db.set_alert_state(
        rule_id,
        entity,
        "firing",
        cur.since,
        cur.for_secs,
        cur.pending_since,
        // Never notified (acked first, or fired while silenced): now, so the
        // Undo doesn't page.
        cur.last_notified.or(Some(wall_now)),
        &cur.summary,
        &cur.description,
        cur.value,
    )?;
    db.insert_alert_event(
        wall_now,
        rule_id,
        entity,
        "unacked",
        &cur.summary,
        summary,
        cur.value,
        None,
    )?;
    Ok(true)
}

/// The set of rule ids currently firing or acked, for the UI badge.
#[allow(dead_code)]
pub fn active_counts(states: &[AlertState]) -> HashMap<String, i64> {
    let mut m: HashMap<String, i64> = HashMap::new();
    for s in states {
        if s.state == "firing" || s.state == "acked" {
            *m.entry(s.rule_id.clone()).or_insert(0) += 1;
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn input(value: Option<f64>, data_ts: i64, samples: f64) -> EvalInput<'static> {
        static R: std::sync::OnceLock<Rule> = std::sync::OnceLock::new();
        EvalInput {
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
    fn absent_to_pending_on_true() {
        let p = prev("absent", None, None);
        let o = step(&p, &input(Some(5.0), 1000, 100.0));
        assert_eq!(o.next, State::Pending);
        assert_eq!(o.pending_since, Some(1000));
    }

    #[test]
    fn pending_holds_below_for_duration() {
        let p = prev("pending", Some(990), None);
        let o = step(&p, &input(Some(5.0), 1000, 100.0));
        assert_eq!(o.next, State::Pending); // 10s < 120s
    }

    #[test]
    fn pending_to_firing_after_for_duration() {
        let p = prev("pending", Some(800), None);
        let o = step(&p, &input(Some(5.0), 1000, 100.0));
        assert_eq!(o.next, State::Firing);
        assert!(o.notify);
    }

    #[test]
    fn pending_to_resolved_when_false() {
        let p = prev("pending", Some(800), None);
        let o = step(&p, &input(Some(0.0), 1000, 100.0));
        assert_eq!(o.next, State::Resolved);
    }

    #[test]
    fn firing_holds_through_data_gap() {
        let p = prev("firing", None, None);
        let o = step(&p, &input(None, 1000, 0.0));
        assert_eq!(o.next, State::Firing); // data gap never clears
    }

    #[test]
    fn firing_to_resolved_when_false() {
        let p = prev("firing", None, None);
        let o = step(&p, &input(Some(0.0), 1000, 100.0));
        assert_eq!(o.next, State::Resolved);
        assert!(o.notify);
    }

    #[test]
    fn low_traffic_holds_pending() {
        let p = prev("pending", Some(800), None);
        let o = step(&p, &input(Some(5.0), 1000, 5.0)); // 5 < 20 min_samples
        assert_eq!(o.next, State::Pending); // held, not fired
    }

    #[test]
    fn low_traffic_absent_stays_absent() {
        let p = prev("absent", None, None);
        let o = step(&p, &input(Some(5.0), 1000, 5.0));
        assert_eq!(o.next, State::Absent);
    }

    #[test]
    fn silenced_firing_does_not_notify() {
        let p = prev("pending", Some(800), None);
        let mut i = input(Some(5.0), 1000, 100.0);
        i.silenced = true;
        let o = step(&p, &i);
        assert_eq!(o.next, State::Firing);
        assert!(!o.notify);
    }

    #[test]
    fn acked_to_resolved_when_false() {
        let p = prev("acked", None, None);
        let o = step(&p, &input(Some(0.0), 1000, 100.0));
        assert_eq!(o.next, State::Resolved);
    }

    #[test]
    fn expand_host_rules() {
        let mut r = rule();
        r.entity = "__host__".into();
        let insts = expand_rules(&[r], &["db1".into(), "pi".into()], &["scorer".into()]);
        assert_eq!(insts.len(), 2);
        assert_eq!(insts[0].entity, "db1");
        assert_eq!(insts[1].entity, "pi");
    }
}
