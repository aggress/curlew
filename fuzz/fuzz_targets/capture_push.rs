#![no_main]

#[allow(dead_code)]
#[path = "../../src/capture.rs"]
mod capture;
#[allow(dead_code)]
#[path = "../../src/config.rs"]
mod config;
#[allow(dead_code)]
#[path = "../../src/db.rs"]
mod db;
#[allow(dead_code)]
#[path = "../../src/logs.rs"]
mod logs;

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let _ = capture::lines(text);
    let Ok(rec) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    let listed = |u: &str| config::unit_glob_match("*.service", u);
    if let Ok(kept) = capture::accept_push(&rec, "web-1", listed, 1_700_000_000) {
        let _ = capture::fenced(&kept);
    }
});
