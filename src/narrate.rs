//! Feed grammar (DESIGN §4, D8). One structured [`Event`] and one template
//! per event class render the feed line, the Pushover message and the
//! deep-link landing line — one source, three surfaces, and no metric name
//! ever appears alone. The poller emits structured events; this module is
//! the only place the wording lives.

use serde::Serialize;

/// Phase 1 event classes (DESIGN §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    Threshold,
    Deploy,
    EntityStale,
    BackendStale,
    /// a scheduled run finished / failed / crashed, read
    /// from a timestamp-valued series and placed at its value.
    Run,
    /// the host rebooted; `at` is the new boot time.
    Reboot,
    /// the host's kernel release changed; `note` is "<new> (was <old>)".
    Kernel,
    /// the host reports `node_reboot_required`.
    RebootRequired,
}

impl Class {
    pub fn as_str(&self) -> &'static str {
        match self {
            Class::Threshold => "threshold",
            Class::Deploy => "deploy",
            Class::Run => "run",
            Class::Reboot => "reboot",
            Class::Kernel => "kernel",
            Class::RebootRequired => "reboot_required",
            Class::EntityStale => "entity_stale",
            Class::BackendStale => "backend_stale",
        }
    }
}

/// One structured event. `summary`/`description` are the rendered sentences
/// for the threshold and backend classes (the rule's own template, with
/// unit-aware values); `note` carries the deploy version or the staleness
/// explanation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Event {
    pub class: Class,
    pub entity: String,
    /// Unix ts of the event (firing/ack moment for threshold; the moment
    /// itself for deploy; last data for entity_stale).
    pub at: i64,
    /// page | warn | info | ok — the 8 px severity bar.
    pub severity: String,
    /// firing | acked | resolved | info
    pub state: String,
    pub summary: String,
    pub description: String,
    /// Unit-aware display value, e.g. "57.04 °C".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// review: a resolved page's firing moment — its row sorts by the
    /// resolve (`at`) but links to when it fired.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fired_at: Option<i64>,
}

impl Event {
    /// The event-class template: (title, one supporting line). The same
    /// sentence on all three surfaces (D8). `now` walls the host-change
    /// sentences (their uptime is read from the moment, not stored).
    pub fn sentence(&self, now: i64) -> (String, String) {
        match self.class {
            Class::Threshold | Class::BackendStale | Class::Run => {
                (self.summary.clone(), self.description.clone())
            }
            Class::Reboot => (
                format!(
                    "{} rebooted at {} (up {})",
                    self.entity,
                    clock(self.at),
                    uptime(now.saturating_sub(self.at))
                ),
                "boot time changed".into(),
            ),
            Class::Kernel => {
                let title = match self.note.as_deref().and_then(|n| n.split_once(" (was ")) {
                    Some((new_k, old)) => format!(
                        "{} is now on kernel {} (was {})",
                        self.entity,
                        new_k,
                        old.trim_end_matches(')')
                    ),
                    None => format!("{} changed kernel", self.entity),
                };
                (title, "kernel update".into())
            }
            Class::RebootRequired if self.severity == "ok" => (
                format!("{} no longer needs a reboot", self.entity),
                "reboot flag cleared".into(),
            ),
            Class::RebootRequired => (
                format!("{} needs a reboot", self.entity),
                "reboot pending".into(),
            ),
            Class::Deploy => {
                let title = match &self.note {
                    Some(n) if !n.is_empty() => format!("{} deployed {}", self.entity, n),
                    _ => format!("{} deployed", self.entity),
                };
                (title, "deploy event".into())
            }
            Class::EntityStale => (
                format!("{} went quiet", self.entity),
                self.note
                    .clone()
                    .unwrap_or_else(|| "no recent samples".into()),
            ),
        }
    }

    /// The Pushover (title, message) for this event. A resolved threshold
    /// or backend event is prefixed so the resolve notification reads as a
    /// sentence.
    pub fn pushover(&self, resolved: bool, now: i64) -> (String, String) {
        let (title, support) = self.sentence(now);
        if resolved && matches!(self.class, Class::Threshold | Class::BackendStale) {
            (format!("resolved: {title}"), support)
        } else {
            (title, support)
        }
    }
}

/// Number form for narration: up to 3 decimals, trailing zeros trimmed, at
/// least one decimal digit — 57.040 becomes "57.04", 1.7 becomes "1.7",
/// 83.0 becomes "83.0" (finding §G4: "57.040 C" was the failure).
pub fn fmt_num(v: f64) -> String {
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0');
    if s.ends_with('.') {
        format!("{s}0")
    } else {
        s.to_string()
    }
}

/// Unit-aware value: "57.0 °C", "1.7 s"; the bare number when the unit is
/// empty.
pub fn fmt_value(v: f64, unit: &str) -> String {
    if unit.is_empty() {
        // a unitless whole number is a count ("deploy attempt #12"),
        // never "12.0".
        if v.fract() == 0.0 && v.abs() < 1e15 {
            return format!("{v:.0}");
        }
        return fmt_num(v);
    }
    // a quantity in a sentence reads like the examples —
    // one decimal from 10 up ("73.4 °C"), up to two below ("1.7 s", "0.21 %").
    let n = if v.abs() >= 10.0 {
        format!("{v:.1}")
    } else {
        let s = format!("{v:.2}");
        let s = s.trim_end_matches('0');
        if s.ends_with('.') {
            format!("{s}0")
        } else {
            s.to_string()
        }
    };
    format!("{n} {unit}")
}

/// `{{entity}}` / `{{value}}` rendering for a rule's summary and
/// description; `{{value}}` is unit-aware.
pub fn render_rule(tpl: &str, entity: &str, value: Option<f64>, unit: &str) -> String {
    let val = match value {
        Some(v) if v.is_finite() => fmt_value(v, unit),
        _ => "n/a".into(),
    };
    tpl.replace("{{entity}}", entity).replace("{{value}}", &val)
}

/// A composed feed row (after the §4 rules). `resolved` is `Some(n)` on the
/// collapsed count row ("n resolved since 02:10") and `None` otherwise.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FeedItem {
    pub id: String,
    /// page | warn | info | ok
    pub sev: String,
    pub at: i64,
    pub entity: String,
    pub title: String,
    pub support: String,
    /// Deep link to the entity at this moment.
    pub link: String,
    /// Strikethrough, muted, only when actually acked.
    pub acked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved: Option<usize>,
    /// tier 1, "Needs you" — open and page/warn
    /// (or info still firing); the HTML splits the feed on it.
    #[serde(default)]
    pub needs: bool,
}

/// the zone server-rendered times are shown in (`[ui] timezone`),
/// set once at boot; UTC until then (tests). Pages carry its name for the
/// browser's clocks.
static DISPLAY_TZ: std::sync::OnceLock<chrono_tz::Tz> = std::sync::OnceLock::new();

pub fn set_display_tz(tz: chrono_tz::Tz) {
    let _ = DISPLAY_TZ.set(tz);
}

/// The display zone's IANA name, e.g. "Europe/London".
pub fn display_tz_name() -> &'static str {
    DISPLAY_TZ.get().copied().unwrap_or(chrono_tz::UTC).name()
}

/// Format a unix time in the display zone (`pattern` as chrono's).
pub fn clock_fmt(ts: i64, pattern: &str) -> String {
    let tz = DISPLAY_TZ.get().copied().unwrap_or(chrono_tz::UTC);
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.with_timezone(&tz).format(pattern).to_string())
        .unwrap_or_default()
}

/// "HH:MM ZZZ" in the display zone (every time names its zone).
pub fn clock(ts: i64) -> String {
    clock_fmt(ts, "%H:%M %Z")
}

/// after every "HH:MM GMT" or "HH:MM BST", the same moment in UTC:
/// "00:30 BST (23:30 UTC)". Pushover only; any other text is unchanged.
pub fn with_utc(text: &str) -> String {
    static CLOCK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\b([0-2][0-9]):([0-5][0-9]) (GMT|BST)\b").expect("static literal regex")
    });
    CLOCK
        .replace_all(text, |c: &regex::Captures| {
            let h: u32 = c[1].parse().unwrap_or_default();
            let h = if &c[3] == "BST" { (h + 23) % 24 } else { h };
            format!("{} ({h:02}:{} UTC)", &c[0], &c[2])
        })
        .into_owned()
}

/// "12 min" / "3 h" / "2 d" — the host uptime phrasing (DESIGN §4).
fn uptime(secs: i64) -> String {
    let s = secs.max(0);
    if s < 3_600 {
        format!("{} min", s / 60)
    } else if s < 86_400 {
        format!("{} h", s / 3_600)
    } else {
        format!("{} d", s / 86_400)
    }
}

/// a feed item's band.
/// Tier 1 ("Needs you"): backend stale 0, unacked page 1, unacked warn 2,
/// acked 3, stale entities 4, info still firing 5; everything else 6. The
/// feed is sorted by band then newest first, so a page is never cut.
fn band(e: &Event, needs: bool) -> u8 {
    if !needs {
        return 6;
    }
    match (&e.class, e.severity.as_str(), e.state.as_str()) {
        (Class::BackendStale, _, _) => 0,
        (_, _, "acked") => 3,
        (Class::EntityStale, _, _) => 4,
        (_, "page", _) => 1,
        (_, "warn", _) => 2,
        _ => 5,
    }
}

/// whether an event is still open and belongs in
/// "Needs you". Membership is by severity and openness, not class: alerts
/// firing or acked (info only while firing), backend and entity stale, a
/// crashed/failed/partial run until a later run of that service (unless an
/// active page/warn alert on the entity already says it), and
/// reboot-required until a later reboot.
fn needs_you(e: &Event, all: &[Event]) -> bool {
    let later = |class: Class| {
        all.iter()
            .any(|o| o.entity == e.entity && o.class == class && o.at > e.at)
    };
    // A later run with a known outcome (ok, or failed again) closes a failed
    // one — the newest failure is the one that needs you; a run whose status
    // could not be read ("info") closes nothing (round-1/2 review).
    let later_ok_run = || {
        all.iter().any(|o| {
            o.entity == e.entity && o.class == Class::Run && o.severity != "info" && o.at > e.at
        })
    };
    let alerting = || {
        all.iter().any(|o| {
            o.entity == e.entity
                && o.class == Class::Threshold
                && matches!(o.state.as_str(), "firing" | "acked")
                && matches!(o.severity.as_str(), "page" | "warn")
        })
    };
    match (&e.class, e.state.as_str(), e.severity.as_str()) {
        (_, "resolved", _) => false,
        (Class::BackendStale | Class::EntityStale, _, _) => true,
        (Class::Threshold, "firing" | "acked", "page" | "warn") => true,
        (Class::Threshold, "firing", "info") => true,
        (Class::Run, _, "page" | "warn") => !later_ok_run() && !alerting(),
        // until a reboot, or the flag clears (a later event).
        (Class::RebootRequired, _, "ok") => false,
        (Class::RebootRequired, _, _) => !later(Class::Reboot) && !later(Class::RebootRequired),
        _ => false,
    }
}

/// "overnight" only when every resolve fell between
/// 00:00 and 07:00 today (display zone); otherwise "since HH:MM" of the
/// earliest.
fn resolved_phrase(ats: &[i64], now: i64) -> String {
    let today = clock_fmt(now, "%Y-%m-%d");
    let overnight = ats.iter().all(|&t| {
        clock_fmt(t, "%Y-%m-%d") == today && clock_fmt(t, "%H").parse::<u32>().unwrap_or(24) < 7
    });
    if overnight {
        format!("{} resolved overnight", ats.len())
    } else {
        let first = ats.iter().copied().min().unwrap_or(now);
        format!("{} resolved since {}", ats.len(), clock(first))
    }
}

/// DESIGN §4: one raw item per active event, one row per resolved
/// page instance and one "n resolved" count row per entity, sorted by band
/// then newest first, uncapped over the 24 h; strikethrough only when
/// actually acked. The two tiers, their roll-ups and folds are an HTML view
/// over this list (web::tier2_rows).
pub fn compose_feed(events: Vec<Event>, now: i64) -> Vec<FeedItem> {
    let mut out: Vec<(u8, FeedItem)> = Vec::new();
    let mut resolved: Vec<(String, Vec<i64>)> = Vec::new();
    for e in &events {
        if e.state == "resolved" && e.severity == "page" {
            // a resolved page keeps its own sentence row, at its
            // firing moment; it is never folded into the count.
            out.push((
                6,
                FeedItem {
                    id: format!("resolved:{}:{}", e.entity, e.at),
                    sev: "ok".into(),
                    at: e.at,
                    entity: e.entity.clone(),
                    title: e.summary.clone(),
                    support: e.note.clone().unwrap_or_default(),
                    link: format!("/entity/{}?at={}", e.entity, e.fired_at.unwrap_or(e.at)),
                    acked: false,
                    resolved: None,
                    needs: false,
                },
            ));
            continue;
        }
        if e.state == "resolved" {
            match resolved.iter_mut().find(|(n, _)| *n == e.entity) {
                Some(r) => r.1.push(e.at),
                None => resolved.push((e.entity.clone(), vec![e.at])),
            }
            continue;
        }
        let (title, support) = e.sentence(now);
        let needs = needs_you(e, &events);
        out.push((
            band(e, needs),
            FeedItem {
                id: format!("{}:{}:{}", e.class.as_str(), e.entity, e.at),
                sev: e.severity.clone(),
                at: e.at,
                entity: e.entity.clone(),
                title,
                support,
                link: format!("/entity/{}?at={}", e.entity, e.at),
                acked: e.state == "acked",
                resolved: None,
                needs,
            },
        ));
    }
    for (entity, ats) in resolved {
        out.push((
            6,
            FeedItem {
                id: format!("resolved:{entity}"),
                sev: "ok".into(),
                at: ats.iter().copied().max().unwrap_or(0),
                entity: entity.clone(),
                title: entity.clone(),
                support: resolved_phrase(&ats, now),
                link: format!("/entity/{entity}"),
                acked: false,
                resolved: Some(ats.len()),
                needs: false,
            },
        ));
    }
    // Stable: equal (band, at) keep event order. The raw feed
    // is uncapped over its 24 h — the HTML view folds it —
    // so the tier-2 roll-ups and the fleet roll-up see every event.
    out.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.at.cmp(&a.1.at)));
    out.into_iter().map(|(_, f)| f).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thr(entity: &str, at: i64, state: &str, sev: &str) -> Event {
        Event {
            fired_at: None,
            class: Class::Threshold,
            entity: entity.into(),
            at,
            severity: sev.into(),
            state: state.into(),
            summary: format!("{entity} is hot (57.0 °C)"),
            description: "sustained temperature above the comfort line".into(),
            value: Some("57.0 °C".into()),
            note: None,
        }
    }

    #[test]
    fn fmt_num_trims_but_keeps_a_decimal() {
        assert_eq!(fmt_num(57.040), "57.04");
        assert_eq!(fmt_num(1.7), "1.7");
        assert_eq!(fmt_num(83.0), "83.0");
        assert_eq!(fmt_num(100.0), "100.0");
        assert_eq!(fmt_num(0.12345), "0.123");
        assert_eq!(fmt_num(1234.567), "1234.567");
    }

    #[test]
    fn fmt_value_is_unit_aware() {
        assert_eq!(fmt_value(57.0, "\u{b0}C"), "57.0 \u{b0}C");
        assert_eq!(fmt_value(1.7, "s"), "1.7 s");
        // a unitless whole number has no decimals; others keep fmt_num.
        assert_eq!(fmt_value(85.0, ""), "85");
        assert_eq!(fmt_value(12.0, ""), "12");
        assert_eq!(fmt_value(0.25, ""), "0.25");
        assert_eq!(fmt_value(12.0, "\u{b0}C"), "12.0 \u{b0}C");
        assert_eq!(fmt_value(73.382, "\u{b0}C"), "73.4 \u{b0}C");
        assert_eq!(fmt_value(0.2143, "%"), "0.21 %");
        assert_eq!(fmt_value(900.0, "ms"), "900.0 ms");
    }

    #[test]
    fn render_rule_interpolates_entity_and_unit_value() {
        assert_eq!(
            render_rule("{{entity}} temp {{value}}", "web1", Some(57.04), "\u{b0}C"),
            "web1 temp 57.0 \u{b0}C" // one decimal from 10 up, as DESIGN §4
        );
        assert_eq!(
            render_rule("{{entity}} temp {{value}}", "web1", None, "s"),
            "web1 temp n/a"
        );
        assert_eq!(
            render_rule("{{entity}} p95 {{value}}", "scorer", Some(1.7), "s"),
            "scorer p95 1.7 s"
        );
    }

    #[test]
    fn render_rule_non_finite_values_are_na() {
        for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                render_rule("{{entity}} temp {{value}}", "web1", Some(v), "\u{b0}C"),
                "web1 temp n/a"
            );
        }
    }

    #[test]
    fn fmt_value_at_ten_uses_one_decimal_and_handles_negatives() {
        assert_eq!(fmt_value(10.0, "\u{b0}C"), "10.0 \u{b0}C");
        assert_eq!(fmt_value(-10.0, "\u{b0}C"), "-10.0 \u{b0}C");
        assert_eq!(fmt_value(9.96, "\u{b0}C"), "9.96 \u{b0}C");
        assert_eq!(fmt_value(-1.25, "s"), "-1.25 s");
        assert_eq!(fmt_value(-0.2143, "%"), "-0.21 %");
    }

    #[test]
    fn fmt_value_unitless_integer_boundary_at_1e15() {
        assert_eq!(fmt_value(999_999_999_999_999.0, ""), "999999999999999");
        // At exactly 1e15 the plain-integer branch is left; fmt_num keeps a decimal.
        assert_eq!(fmt_value(1_000_000_000_000_000.0, ""), "1000000000000000.0");
        assert_eq!(fmt_value(-12.0, ""), "-12");
    }

    #[test]
    fn sentences_are_per_class() {
        let (t, s) = thr("web1", 1, "firing", "page").sentence(1_000_000);
        assert_eq!(t, "web1 is hot (57.0 °C)");
        assert_eq!(s, "sustained temperature above the comfort line");

        let d = Event {
            fired_at: None,
            class: Class::Deploy,
            entity: "web1".into(),
            at: 2,
            severity: "info".into(),
            state: "info".into(),
            summary: String::new(),
            description: String::new(),
            value: None,
            note: Some("v1.2.3".into()),
        };
        assert_eq!(
            d.sentence(1_000_000),
            ("web1 deployed v1.2.3".into(), "deploy event".into())
        );

        let e = Event {
            fired_at: None,
            class: Class::EntityStale,
            entity: "scorer".into(),
            at: 3,
            severity: "warn".into(),
            state: "info".into(),
            summary: String::new(),
            description: String::new(),
            value: None,
            note: Some("no samples for 3 h".into()),
        };
        assert_eq!(
            e.sentence(1_000_000),
            ("scorer went quiet".into(), "no samples for 3 h".into())
        );

        // the host change sentences read the clock from the event.
        let now = 1_700_000_000;
        let r = Event {
            fired_at: None,
            class: Class::Reboot,
            entity: "db1".into(),
            at: now - 720,
            severity: "info".into(),
            state: "info".into(),
            summary: String::new(),
            description: String::new(),
            value: None,
            note: None,
        };
        let (t, s) = r.sentence(now);
        assert!(
            t.starts_with("db1 rebooted at ") && t.ends_with("(up 12 min)"),
            "{t}"
        );
        assert_eq!(s, "boot time changed");

        let k = Event {
            fired_at: None,
            class: Class::Kernel,
            entity: "db1".into(),
            at: now,
            severity: "info".into(),
            state: "info".into(),
            summary: String::new(),
            description: String::new(),
            value: None,
            note: Some("7.0.0-34 (was 7.0.0-33)".into()),
        };
        assert_eq!(
            k.sentence(now),
            (
                "db1 is now on kernel 7.0.0-34 (was 7.0.0-33)".into(),
                "kernel update".into()
            )
        );

        let q = Event {
            fired_at: None,
            class: Class::RebootRequired,
            entity: "db1".into(),
            at: now,
            severity: "warn".into(),
            state: "info".into(),
            summary: String::new(),
            description: String::new(),
            value: None,
            note: None,
        };
        assert_eq!(
            q.sentence(now),
            ("db1 needs a reboot".into(), "reboot pending".into())
        );

        // One source, three surfaces: the pushover message is the same
        // sentence, prefixed on resolve.
        let (pt, _) = thr("web1", 1, "firing", "page").pushover(false, 1_000_000);
        assert_eq!(pt, "web1 is hot (57.0 °C)");
        let (rt, _) = thr("web1", 1, "resolved", "ok").pushover(true, 1_000_000);
        assert_eq!(rt, "resolved: web1 is hot (57.0 °C)");
    }

    #[test]
    fn compose_orders_by_tier_then_newest() {
        let items = compose_feed(
            vec![
                thr("web1", 100, "firing", "page"),
                thr("scorer", 200, "firing", "warn"),
                thr("scorer", 150, "firing", "warn"),
                thr("db1", 300, "acked", "page"),
            ],
            1_000_000,
        );
        assert_eq!(
            items
                .iter()
                .map(|i| (i.entity.as_str(), i.at))
                .collect::<Vec<_>>(),
            vec![
                ("web1", 100),
                ("scorer", 200),
                ("scorer", 150),
                ("db1", 300)
            ]
        );
    }

    /// routine lines never push a page off the feed.
    #[test]
    fn compose_never_cuts_a_page_for_routine_lines() {
        let now = 1_800_000_000;
        let mut events: Vec<Event> = (0..30)
            .map(|i| Event {
                fired_at: None,
                class: Class::Reboot,
                entity: format!("host{i}"),
                at: now - 60 - i,
                severity: "info".into(),
                state: "info".into(),
                summary: String::new(),
                description: String::new(),
                value: None,
                note: None,
            })
            .collect();
        events.push(thr("web1", now - 3 * 3600, "firing", "page"));
        let items = compose_feed(events, now);
        // The page (tier 1) first; the raw feed keeps every routine line
        // (the HTML folds them).
        assert_eq!(items.len(), 31);
        assert_eq!(items[0].entity, "web1");
        assert_eq!(items[0].sev, "page");
    }

    /// "overnight" only for resolves between 00:00
    /// and 07:00 today; otherwise "since" the earliest.
    #[test]
    fn resolved_wording_follows_the_clock() {
        // 2027-01-15 12:00 UTC — January, so UTC and London (display_tz_test)
        // read the same clock.
        let noon = 1_800_000_000 - (1_800_000_000 % 86_400) + 12 * 3600;
        let midnight = noon - 12 * 3600;
        assert_eq!(
            resolved_phrase(&[midnight + 2 * 3600, midnight + 5 * 3600], noon),
            "2 resolved overnight"
        );
        assert_eq!(
            resolved_phrase(&[midnight + 2 * 3600, midnight + 9 * 3600], noon),
            // The clock part depends on the display zone (display_tz_test
            // sets London in this same binary, in no guaranteed order).
            format!("2 resolved since {}", clock(midnight + 2 * 3600))
        );
        // Yesterday evening is not "overnight" today.
        assert_eq!(
            resolved_phrase(&[midnight - 3600], noon),
            format!("1 resolved since {}", clock(midnight - 3600))
        );
    }

    #[test]
    fn compose_collapses_resolved_to_a_count() {
        let items = compose_feed(
            vec![
                thr("web1", 300, "firing", "page"),
                thr("web1", 100, "resolved", "ok"),
                thr("web1", 200, "resolved", "ok"),
                thr("scorer", 50, "resolved", "ok"),
            ],
            1_000_000,
        );
        assert_eq!(items.len(), 3);
        let count = items
            .iter()
            .find(|i| i.entity == "web1" && i.resolved.is_some())
            .unwrap();
        // The clock part depends on the display zone (display_tz_test sets London).
        assert_eq!(count.support, format!("2 resolved since {}", clock(100)));
        assert_eq!(count.resolved, Some(2));
        assert_eq!(count.sev, "ok");
        // The single scorer collapse says "1".
        let one = items.iter().find(|i| i.entity == "scorer").unwrap();
        assert_eq!(one.support, format!("1 resolved since {}", clock(50)));
        // The active item is unaffected.
        let firing = items.iter().find(|i| i.title.contains("hot")).unwrap();
        assert_eq!(firing.at, 300);
    }

    #[test]
    fn compose_strikethrough_only_when_acked() {
        let items = compose_feed(
            vec![
                thr("web1", 100, "firing", "page"),
                thr("web1", 200, "acked", "page"),
                thr("scorer", 50, "resolved", "ok"),
            ],
            1_000_000,
        );
        assert!(items.iter().any(|i| i.acked));
        assert_eq!(items.iter().filter(|i| i.acked).count(), 1);
        // Firing-but-unacked and the resolved count row are not acked.
        assert!(items.iter().any(|i| !i.acked && i.title.contains("hot")));
        assert!(!items.iter().any(|i| i.resolved.is_some() && i.acked));
    }

    /// review: the raw feed is never capped — tier 1 and the
    /// routine lines alike (the HTML view folds tier 2 at 12).
    #[test]
    fn compose_never_caps_the_raw_feed() {
        let events: Vec<Event> = (0..30)
            .map(|i| thr(&format!("e{i}"), i as i64, "firing", "page"))
            .collect();
        let items = compose_feed(events, 1_000_000);
        assert_eq!(items.len(), 30);
        assert!(items.iter().all(|i| i.needs));
        let deploys: Vec<Event> = (0..30)
            .map(|i| ev(Class::Deploy, &format!("e{i}"), i, "info", ""))
            .collect();
        assert_eq!(compose_feed(deploys, 1_000_000).len(), 30);
    }

    fn ev(class: Class, entity: &str, at: i64, sev: &str, note: &str) -> Event {
        Event {
            fired_at: None,
            class,
            entity: entity.into(),
            at,
            severity: sev.into(),
            state: "info".into(),
            summary: String::new(),
            description: String::new(),
            value: None,
            note: (!note.is_empty()).then(|| note.to_string()),
        }
    }

    fn needs_of(items: &[FeedItem], id_prefix: &str) -> bool {
        items
            .iter()
            .find(|i| i.id.starts_with(id_prefix))
            .map(|i| i.needs)
            .unwrap()
    }

    /// a resolved page keeps its own row at its
    /// firing moment and is not counted; other resolves are.
    #[test]
    fn compose_keeps_a_resolved_page_as_its_own_row() {
        let mut page = thr("web1", 100, "resolved", "page");
        page.note = Some("fired 00:01, resolved 00:05".into());
        let items = compose_feed(vec![page, thr("web1", 200, "resolved", "ok")], 1_000);
        let own = items.iter().find(|i| i.id == "resolved:web1:100").unwrap();
        assert_eq!(own.title, "web1 is hot (57.0 °C)");
        assert_eq!(own.support, "fired 00:01, resolved 00:05");
        assert_eq!(own.link, "/entity/web1?at=100");
        assert!(own.resolved.is_none() && !own.needs);
        assert_eq!(
            items
                .iter()
                .find(|i| i.id == "resolved:web1")
                .unwrap()
                .resolved,
            Some(1)
        );
    }

    /// tier 1 by severity and openness, not class.
    #[test]
    fn needs_you_membership() {
        // page/warn firing or acked: in; info only while firing; resolved: out.
        let items = compose_feed(
            vec![
                thr("a", 10, "firing", "page"),
                thr("b", 10, "acked", "warn"),
                thr("c", 10, "firing", "info"),
                thr("d", 10, "acked", "info"),
            ],
            1_000,
        );
        assert!(
            needs_of(&items, "threshold:a:")
                && needs_of(&items, "threshold:b:")
                && needs_of(&items, "threshold:c:")
        );
        assert!(!needs_of(&items, "threshold:d:"));
        // A failed run is open until a later run of that service.
        let items = compose_feed(vec![ev(Class::Run, "mi", 10, "warn", "")], 1_000);
        assert!(needs_of(&items, "run:mi:10"));
        let items = compose_feed(
            vec![
                ev(Class::Run, "mi", 10, "warn", ""),
                ev(Class::Run, "mi", 20, "ok", ""),
            ],
            1_000,
        );
        assert!(!needs_of(&items, "run:mi:10") && !needs_of(&items, "run:mi:20"));
        // ... and stays out of tier 1 when an active alert on the entity says it.
        let items = compose_feed(
            vec![
                ev(Class::Run, "mi", 10, "page", ""),
                thr("mi", 5, "firing", "page"),
            ],
            1_000,
        );
        assert!(!needs_of(&items, "run:mi:10"));
        // A run whose status could not be read ("info") closes nothing.
        let mut unknown = ev(Class::Run, "mi", 20, "info", "");
        unknown.state = "info".into();
        let items = compose_feed(vec![ev(Class::Run, "mi", 10, "warn", ""), unknown], 1_000);
        assert!(
            needs_of(&items, "run:mi:10"),
            "an unknown run does not close a failed one"
        );
        // A service failing every run: only the newest failure needs you.
        let items = compose_feed(
            vec![
                ev(Class::Run, "mi", 10, "warn", ""),
                ev(Class::Run, "mi", 20, "page", ""),
            ],
            1_000,
        );
        assert!(!needs_of(&items, "run:mi:10") && needs_of(&items, "run:mi:20"));
        // Reboot-required until a later reboot; reboot, kernel and deploy: out.
        let items = compose_feed(vec![ev(Class::RebootRequired, "h", 10, "warn", "")], 1_000);
        assert!(needs_of(&items, "reboot_required:h:"));
        let items = compose_feed(
            vec![
                ev(Class::RebootRequired, "h", 10, "warn", ""),
                ev(Class::Reboot, "h", 20, "info", ""),
                ev(Class::Kernel, "h", 21, "info", "6.12 (was 6.11)"),
                ev(Class::Deploy, "h", 22, "info", "v1"),
            ],
            1_000,
        );
        assert!(items.iter().all(|i| !i.needs));
        // a cleared flag closes it, and is not itself open.
        let items = compose_feed(
            vec![
                ev(Class::RebootRequired, "h", 10, "warn", ""),
                ev(Class::RebootRequired, "h", 20, "ok", ""),
            ],
            1_000,
        );
        assert!(items.iter().all(|i| !i.needs));
        assert!(items
            .iter()
            .any(|i| i.title == "h no longer needs a reboot"));
    }

    /// bands — backend stale, unacked page, unacked
    /// warn, acked, stale entities, info still firing; newest first in each.
    #[test]
    fn needs_you_band_order() {
        let mut stale = ev(Class::EntityStale, "s", 90, "warn", "no samples for 5 m");
        stale.state = "info".into();
        let backend = Event {
            class: Class::BackendStale,
            ..thr("curlew", 1, "firing", "page")
        };
        let items = compose_feed(
            vec![
                thr("info", 99, "firing", "info"),
                stale,
                thr("acked", 98, "acked", "page"),
                thr("warn", 97, "firing", "warn"),
                thr("page-old", 10, "firing", "page"),
                thr("page-new", 50, "firing", "page"),
                backend,
            ],
            1_000,
        );
        assert_eq!(
            items.iter().map(|i| i.entity.as_str()).collect::<Vec<_>>(),
            vec!["curlew", "page-new", "page-old", "warn", "acked", "s", "info"]
        );
    }

    #[test]
    fn compose_links_point_at_the_entity_at_the_moment() {
        let items = compose_feed(vec![thr("web1", 123, "firing", "page")], 1_000_000);
        assert_eq!(items[0].link, "/entity/web1?at=123");
    }

    #[test]
    fn compose_feed_same_timestamp_keeps_event_order() {
        let items = compose_feed(
            vec![
                thr("a", 100, "firing", "page"),
                thr("b", 100, "firing", "page"),
                thr("c", 200, "firing", "warn"),
                thr("d", 200, "firing", "warn"),
            ],
            1_000_000,
        );
        assert_eq!(
            items.iter().map(|i| i.entity.as_str()).collect::<Vec<_>>(),
            vec!["a", "b", "c", "d"],
            "equal (band, at) keeps event order"
        );
    }

    #[test]
    fn compose_feed_no_events_is_empty() {
        assert!(compose_feed(vec![], 1_000_000).is_empty());
    }
}
