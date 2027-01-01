// golden burn numbers, threshold edges,
// single-window breaches, and the data-gap cases.
#[path = "mods/burn.rs"]
mod burn;

use burn::{budget_left, burn, eval, exhausted_in, Eval, PAIRS, WINDOWS};

const T: f64 = 0.995; // 0.5 % budget: burn 1 = 0.005 error ratio

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

/// Every window at `base`, with `over` windows replaced.
fn reads(base: f64, over: &[(u32, Option<f64>)]) -> impl Fn(u32) -> Option<f64> + '_ {
    move |w| {
        over.iter()
            .find(|(s, _)| *s == w)
            .map_or(Some(base), |(_, r)| *r)
    }
}

#[test]
fn burn_is_the_error_ratio_over_the_budget() {
    assert!(close(burn(0.005, T), 1.0));
    assert!(close(burn(0.072, T), 14.4));
    assert!(close(burn(0.0, T), 0.0));
    // SRE workbook: a 99.9 % target and 1 % errors burn at 10.
    assert!(close(burn(0.01, 0.999), 10.0));
}

#[test]
fn windows_are_the_pairs_distinct_windows_shortest_first() {
    let mut w: Vec<u32> = PAIRS
        .iter()
        .flat_map(|p| [p.long_secs, p.short_secs])
        .collect();
    w.sort();
    w.dedup();
    assert_eq!(w, WINDOWS);
}

#[test]
fn steady_low_errors_are_clear() {
    // the fake backend's steady 0.4 % share: burn 0.8 everywhere
    assert_eq!(eval(T, reads(0.004, &[])), Eval::Clear);
}

#[test]
fn a_fast_burn_in_both_windows_breaches_the_first_pair() {
    let e = eval(T, reads(0.004, &[(3600, Some(0.075)), (300, Some(0.08))]));
    match e {
        Eval::Breach { pair, burn } => {
            assert_eq!(pair, 0);
            assert!(close(burn, 15.0), "{burn}");
        }
        _ => panic!("{e:?}"),
    }
}

#[test]
fn exactly_at_the_threshold_does_not_breach() {
    let e = eval(T, reads(0.004, &[(3600, Some(0.072)), (300, Some(0.072))]));
    assert_eq!(e, Eval::Clear);
}

#[test]
fn a_breach_in_one_window_of_a_pair_does_not_fire() {
    // the short window spikes, the long one hasn't caught up
    assert_eq!(eval(T, reads(0.004, &[(300, Some(0.5))])), Eval::Clear);
    // the long window is high, the short one has recovered
    assert_eq!(
        eval(T, reads(0.004, &[(3600, Some(0.5)), (300, Some(0.001))])),
        Eval::Clear
    );
}

#[test]
fn the_fastest_breaching_pair_is_named() {
    // everything at burn 7: pairs 2-4 breach (6, 3, 1), pair 1 (14.4) does not
    match eval(T, reads(0.035, &[])) {
        Eval::Breach { pair, burn } => {
            assert_eq!(pair, 1);
            assert!(close(burn, 7.0), "{burn}");
        }
        e => panic!("{e:?}"),
    }
}

#[test]
fn a_slow_burn_breaches_the_last_pair() {
    // burn 1.2 in 3 d and 6 h only
    let e = eval(
        T,
        reads(0.004, &[(259200, Some(0.006)), (21600, Some(0.006))]),
    );
    assert!(matches!(e, Eval::Breach { pair: 3, .. }), "{e:?}");
}

#[test]
fn an_unreadable_window_holds_rather_than_clears() {
    for w in WINDOWS {
        assert_eq!(
            eval(T, reads(0.004, &[(w, None)])),
            Eval::Unknown,
            "window {w}"
        );
    }
}

#[test]
fn a_readable_breaching_pair_fires_despite_another_gap() {
    let e = eval(
        T,
        reads(
            0.004,
            &[(3600, Some(0.08)), (300, Some(0.08)), (259200, None)],
        ),
    );
    assert!(matches!(e, Eval::Breach { pair: 0, .. }), "{e:?}");
}

#[test]
fn a_breach_with_its_partner_window_missing_is_unknown() {
    let e = eval(T, reads(0.004, &[(3600, Some(0.08)), (300, None)]));
    assert_eq!(e, Eval::Unknown);
}

#[test]
fn budget_left_is_one_minus_the_window_burn() {
    assert!(close(budget_left(0.0, T), 1.0));
    assert!(close(budget_left(0.0025, T), 0.5));
    assert!(close(budget_left(0.01, T), -1.0));
}

#[test]
fn exhausted_in_spends_what_is_left_at_the_burn() {
    let month = 30.0 * 86400.0;
    // half the budget left, burning at 15: 0.5 × 30 d / 15 = 1 day
    assert!(close(exhausted_in(0.5, 15.0, month).unwrap(), 86400.0));
    assert_eq!(exhausted_in(0.0, 2.0, month), Some(0.0));
    assert_eq!(exhausted_in(-0.3, 2.0, month), Some(0.0));
    assert_eq!(exhausted_in(0.5, 0.0, month), None);
}
