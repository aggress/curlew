#![no_main]

#[path = "common/backend.rs"]
mod backend;
#[allow(dead_code)]
#[path = "../../src/config.rs"]
mod config;
#[allow(dead_code)]
#[path = "../../src/logs.rs"]
mod logs;

use libfuzzer_sys::fuzz_target;
use std::sync::LazyLock;

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(reqwest::Client::new);

fuzz_target!(|data: &[u8]| {
    let Ok(lines) = backend::answer(
        data,
        logs::fetch(&HTTP, &backend::URL, "service.name", "api", 0, 60_000, 500),
    ) else {
        return;
    };
    let (before, after) = lines.split_at(lines.len() / 2);
    let mut p = logs::patterns(after);
    logs::mark_new(&mut p, before);
    let known: Vec<config::KnownLog> = before
        .iter()
        .map(|l| config::KnownLog {
            r#match: l.msg.clone(),
            reason: l.level.clone(),
            ticket: None,
        })
        .collect();
    logs::mark_known(&mut p, &known, Some(before));
});
