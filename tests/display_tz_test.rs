// server-rendered times use [ui] timezone. A separate test binary
// because the zone is a set-once global (as at boot).
#[path = "mods/narrate.rs"]
mod narrate;

#[test]
fn clock_renders_in_the_display_zone() {
    narrate::set_display_tz(chrono_tz::Europe::London);
    // 2026-07-01 02:00 UTC is 03:00 BST; 2026-01-10 02:00 UTC is 02:00 GMT.
    assert_eq!(narrate::clock(1_782_871_200), "03:00 BST");
    assert_eq!(narrate::clock(1_768_010_400), "02:00 GMT");
    assert_eq!(narrate::clock_fmt(1_782_871_200, "%a %H:%M"), "Wed 03:00");
}
