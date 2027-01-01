// Log patterns: template folding, mark_new and mark_known edges, beyond
// the module's own tests.
#[path = "mods/config.rs"]
mod config;
#[path = "mods/logs.rs"]
mod logs;

use logs::{mark_known, mark_new, patterns, template, LogLine, Pattern};

fn line(t: i64, level: &str, msg: &str) -> LogLine {
    LogLine {
        t,
        level: level.into(),
        msg: msg.into(),
    }
}

#[test]
fn template_key_value_edges() {
    // Dotted, upper-case and underscore keys fold with their value.
    assert_eq!(
        template("documents.published_at=123"),
        "documents.published_at=#"
    );
    assert_eq!(template("ID=42 run"), "ID=# run");
    assert_eq!(template("_id=5"), "_id=#");
    // An empty value is not a number: the token keeps the digit rule.
    assert_eq!(template("k= and more"), "k= and more");
    // Several '=': the first splits; the rest sit inside the value.
    assert_eq!(template("a=b=c5"), "a=#");
    // The key must start with a letter or underscore; "5=abc" is not one.
    assert_eq!(template("5=abc"), "#=abc");
    // '=' alone is its own token with no key.
    assert_eq!(template("a = b"), "a = b");
}

#[test]
fn template_quoted_tokens_and_plain_digits() {
    // A bare quoted run keeps the quotes and hashes its digits.
    assert_eq!(template(r#""hello 123""#), r#""hello #""#);
    // A quoted value with a digit folds to key=#.
    assert_eq!(template(r#"idem="x 1 y""#), "idem=#");
    assert_eq!(template("100% done in 3 tries"), "#% done in # tries");
    // Newlines separate tokens like spaces.
    assert_eq!(template("a 1\nb 2"), "a #\nb #");
}

#[test]
fn mark_new_matches_templates_across_levels_and_ignores_numbers() {
    let now = vec![
        line(5000, "info", "db timeout after 12ms"),
        line(6000, "error", "db timeout after 45ms"),
        line(7000, "info", "cache cold 3"),
    ];
    let before = vec![line(1000, "error", "db timeout after 900ms")];
    let mut p = patterns(&now);
    mark_new(&mut p, &before);
    let get = |t: &str| p.iter().find(|x| x.template == t).unwrap();
    assert!(
        !get("db timeout after #ms").new_since_deploy,
        "same template with a different level and number was seen before"
    );
    assert!(get("cache cold #").new_since_deploy);
}

#[test]
fn mark_new_with_no_patterns_or_no_before_lines_is_safe() {
    let before = vec![line(1000, "info", "a 1")];
    let mut empty: Vec<Pattern> = Vec::new();
    mark_new(&mut empty, &before);
    assert!(empty.is_empty());
    let mut p = patterns(&[line(2000, "info", "a 2")]);
    mark_new(&mut p, &[]);
    assert!(
        p.iter().all(|x| x.new_since_deploy),
        "an empty before window makes everything new"
    );
}

#[test]
fn mark_known_trims_the_match_and_the_first_entry_wins() {
    let known = vec![
        config::KnownLog {
            r#match: "  feed lag  ".into(),
            reason: "known lag".into(),
            ticket: None,
        },
        config::KnownLog {
            r#match: "feed lag".into(),
            reason: "should not win".into(),
            ticket: Some("DEBT 9".into()),
        },
    ];
    let now = vec![
        line(1, "warn", "feed lag 12s"),
        line(2, "warn", "feed lag 30s"),
        line(3, "warn", "feed lag 5s"),
        line(4, "warn", "feed lag 9s"),
    ];
    let mut p = patterns(&now);
    for x in p.iter_mut() {
        x.new_since_deploy = true;
    }
    mark_known(&mut p, &known, None);
    assert_eq!(p.len(), 1);
    let k = p[0].known.as_ref().unwrap();
    assert_eq!(k.label, "known", "the trimmed first entry matches");
    assert_eq!(
        k.reason, "known lag",
        "the first entry wins over the second"
    );
    assert!(!p[0].new_since_deploy, "known is never new");
    assert!(!p[0].jumped, "no day-earlier window: never jumped");
}

#[test]
fn mark_known_jumps_at_three_times_or_when_absent_before() {
    let known = vec![config::KnownLog {
        r#match: "retry".into(),
        reason: "flaky".into(),
        ticket: Some("DEBT 1".into()),
    }];
    let now = vec![
        line(0, "warn", "retry 1 of 4"),
        line(1, "warn", "retry 2 of 4"),
        line(2, "warn", "retry 3 of 4"),
        line(3, "warn", "retry 4 of 4"),
        line(4, "warn", "other 1"),
        line(5, "warn", "other 2"),
    ];
    let yesterday = vec![line(0, "warn", "retry 9 of 9")];
    let mut p = patterns(&now);
    mark_known(&mut p, &known, Some(&yesterday));
    let get = |t: &str| p.iter().find(|x| x.template == t).unwrap();
    assert!(get("retry # of #").jumped, "4 now vs 1 a day earlier is 3x");
    assert!(
        !get("other #").jumped,
        "a pattern that is not known never jumps"
    );
    assert_eq!(
        get("retry # of #").known.as_ref().unwrap().label,
        "known (DEBT 1)"
    );
    // Absent yesterday: the floor is 1, so 3+ is a jump.
    let mut p2 = patterns(&now);
    mark_known(&mut p2, &known, Some(&[]));
    assert!(
        p2.iter()
            .find(|x| x.template == "retry # of #")
            .unwrap()
            .jumped,
        "4 now, absent yesterday: 4 >= 3 * 1"
    );
}
