// Number and value formatting in sentences: narrate::fmt_num,
// narrate::fmt_value and narrate::render_rule (DESIGN §4), beyond the
// module's own tests.
#[path = "mods/narrate.rs"]
mod narrate;

#[test]
fn fmt_num_trims_negatives_and_keeps_one_decimal() {
    assert_eq!(narrate::fmt_num(-1.7), "-1.7");
    assert_eq!(narrate::fmt_num(-83.0), "-83.0");
    // Rounds to 0.000: the trim leaves "-0." / "0." and one decimal stays.
    assert_eq!(narrate::fmt_num(-0.0004), "-0.0");
    assert_eq!(narrate::fmt_num(0.0004), "0.0");
}

#[test]
fn fmt_num_reads_whole_and_large_numbers_with_a_decimal() {
    assert_eq!(narrate::fmt_num(1234.5), "1234.5");
    assert_eq!(narrate::fmt_num(123456.0), "123456.0");
    assert_eq!(narrate::fmt_num(1e12), "1000000000000.0");
}

#[test]
fn fmt_value_zero_and_rounding_edges_with_units() {
    assert_eq!(narrate::fmt_value(0.0, "s"), "0.0 s");
    assert_eq!(narrate::fmt_value(2.50, "s"), "2.5 s");
    // Under 10 with two decimals, 9.999 rounds up across the boundary.
    assert_eq!(narrate::fmt_value(9.999, "s"), "10.0 s");
    assert_eq!(narrate::fmt_value(-9.999, "s"), "-10.0 s");
    // From 10 up: one decimal.
    assert_eq!(narrate::fmt_value(-10.5, "\u{b0}C"), "-10.5 \u{b0}C");
    assert_eq!(narrate::fmt_value(1_000_000.0, "ms"), "1000000.0 ms");
    assert_eq!(narrate::fmt_value(100.04, "%"), "100.0 %");
}

#[test]
fn fmt_value_unitless_negatives_keep_the_number_form() {
    assert_eq!(narrate::fmt_value(-0.25, ""), "-0.25");
    assert_eq!(narrate::fmt_value(3.75, ""), "3.75");
}

#[test]
fn render_rule_replaces_every_placeholder_and_nothing_else() {
    assert_eq!(
        narrate::render_rule(
            "{{entity}}: {{entity}} {{value}}",
            "web1",
            Some(57.04),
            "\u{b0}C"
        ),
        "web1: web1 57.0 \u{b0}C"
    );
    assert_eq!(
        narrate::render_rule("all good", "web1", Some(1.0), "s"),
        "all good"
    );
    assert_eq!(narrate::render_rule("", "web1", Some(1.0), "s"), "");
}

#[test]
fn render_rule_reads_zero_and_unitless_values_as_sentences() {
    assert_eq!(
        narrate::render_rule("{{entity}} saw {{value}}", "scorer", Some(12.0), ""),
        "scorer saw 12"
    );
    assert_eq!(
        narrate::render_rule("{{entity}} saw {{value}}", "scorer", Some(0.0), "s"),
        "scorer saw 0.0 s"
    );
    assert_eq!(
        narrate::render_rule("{{entity}} saw {{value}}", "scorer", Some(1.25), ""),
        "scorer saw 1.25"
    );
}
