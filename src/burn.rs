//! multiwindow burn rates for ratio
//! SLOs, sloth's four window pairs. Pure: no I/O, no clock.

/// A window pair: it breaches when both windows burn above `above`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pair {
    pub long_secs: u32,
    pub short_secs: u32,
    pub above: f64,
}

/// Fastest first: 1 h/5 m at 14.4, 6 h/30 m at 6, 1 d/2 h at 3, 3 d/6 h at 1.
pub const PAIRS: [Pair; 4] = [
    Pair {
        long_secs: 3600,
        short_secs: 300,
        above: 14.4,
    },
    Pair {
        long_secs: 21600,
        short_secs: 1800,
        above: 6.0,
    },
    Pair {
        long_secs: 86400,
        short_secs: 7200,
        above: 3.0,
    },
    Pair {
        long_secs: 259200,
        short_secs: 21600,
        above: 1.0,
    },
];

/// The seven distinct windows of `PAIRS`, shortest first.
pub const WINDOWS: [u32; 7] = [300, 1800, 3600, 7200, 21600, 86400, 259200];

/// What the pairs say about an SLO at one moment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Eval {
    /// The fastest breaching pair (index into `PAIRS`) and its long
    /// window's burn.
    Breach { pair: usize, burn: f64 },
    /// Every window was read and no pair breaches.
    Clear,
    /// No readable pair breaches and at least one window is unreadable:
    /// the alert holds (a data gap never clears it).
    Unknown,
}

/// Burn rate of an error ratio against a target: ratio / (1 − target).
pub fn burn(ratio: f64, target: f64) -> f64 {
    ratio / (1.0 - target)
}

/// Evaluate the pairs. `ratio(secs)` is the window's errors/total, or None
/// when the window is unreadable (failed, no sample, total 0, or stale).
pub fn eval(target: f64, ratio: impl Fn(u32) -> Option<f64>) -> Eval {
    for (i, p) in PAIRS.iter().enumerate() {
        if let (Some(l), Some(s)) = (ratio(p.long_secs), ratio(p.short_secs)) {
            if burn(l, target) > p.above && burn(s, target) > p.above {
                return Eval::Breach {
                    pair: i,
                    burn: burn(l, target),
                };
            }
        }
    }
    if WINDOWS.iter().all(|w| ratio(*w).is_some()) {
        Eval::Clear
    } else {
        Eval::Unknown
    }
}

/// Share of the error budget left after `ratio` over the SLO's whole
/// window: 1 − burn. Negative once overspent.
pub fn budget_left(ratio: f64, target: f64) -> f64 {
    1.0 - burn(ratio, target)
}

/// Seconds until the budget runs out at `burn`, for an SLO window of
/// `window_secs`: left × window / burn. Some(0.0) once `left` ≤ 0; None
/// when the burn is not positive (it never runs out).
pub fn exhausted_in(left: f64, burn: f64, window_secs: f64) -> Option<f64> {
    if left <= 0.0 {
        Some(0.0)
    } else if burn > 0.0 {
        Some(left * window_secs / burn)
    } else {
        None
    }
}
