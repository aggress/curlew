// every time names its zone. A separate test binary because the
// zone is a set-once global (as at boot).
#[path = "mods/narrate.rs"]
mod narrate;

#[test]
fn clock_and_fmt_name_the_zone() {
    narrate::set_display_tz(chrono_tz::Europe::London);
    // 2026-07-01 02:00 UTC is 03:00 BST; 2026-01-10 02:00 UTC is 02:00 GMT.
    assert_eq!(narrate::clock(1_782_871_200), "03:00 BST");
    assert_eq!(narrate::clock(1_768_010_400), "02:00 GMT");
    assert_eq!(
        narrate::clock_fmt(1_782_871_200, "%a %H:%M %Z"),
        "Wed 03:00 BST"
    );
}

#[test]
fn with_utc_appends_the_utc_clock() {
    // GMT equals UTC; BST is UTC+1, so its UTC clock is one hour back.
    assert_eq!(
        narrate::with_utc("db1 rebooted at 06:01 GMT"),
        "db1 rebooted at 06:01 GMT (06:01 UTC)"
    );
    assert_eq!(
        narrate::with_utc("scorer went quiet at 14:50 BST"),
        "scorer went quiet at 14:50 BST (13:50 UTC)"
    );
    // A BST clock just after midnight lands on the previous UTC day.
    assert_eq!(
        narrate::with_utc("fired 00:30 BST"),
        "fired 00:30 BST (23:30 UTC)"
    );
    // Two clocks in one sentence are both annotated, left to right.
    assert_eq!(
        narrate::with_utc("fired 02:15 GMT, resolved 03:45 BST"),
        "fired 02:15 GMT (02:15 UTC), resolved 03:45 BST (02:45 UTC)"
    );
    // No clock: unchanged; a UTC clock: unchanged.
    assert_eq!(
        narrate::with_utc("web1 is running hot (57.0 °C)"),
        "web1 is running hot (57.0 °C)"
    );
    assert_eq!(
        narrate::with_utc("quiet since 06:01 UTC"),
        "quiet since 06:01 UTC"
    );
}
