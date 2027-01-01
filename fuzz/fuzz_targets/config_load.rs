#![no_main]

#[allow(dead_code)]
#[path = "../../src/config.rs"]
mod config;

use libfuzzer_sys::fuzz_target;
use std::path::PathBuf;
use std::sync::LazyLock;

static PATH: LazyLock<PathBuf> =
    LazyLock::new(|| std::env::temp_dir().join(format!("curlew-fuzz-{}.toml", std::process::id())));

fuzz_target!(|data: &[u8]| {
    if std::fs::write(&*PATH, data).is_err() {
        return;
    }
    if let Ok(cfg) = config::Config::load_env(&PATH, None, &|_| None) {
        let _ = cfg.ui.tz();
    }
});
