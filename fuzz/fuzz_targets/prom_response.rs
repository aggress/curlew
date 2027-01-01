#![no_main]

#[path = "common/backend.rs"]
mod backend;
#[allow(dead_code)]
#[path = "../../src/prom.rs"]
mod prom;

use libfuzzer_sys::fuzz_target;
use std::sync::LazyLock;

static PROM: LazyLock<prom::PromClient> =
    LazyLock::new(|| prom::PromClient::new(&backend::URL, None));

fuzz_target!(|data: &[u8]| {
    backend::answer(data, async {
        let _ = PROM.query("up", 0.0).await;
        let _ = PROM.query_range("up", 0.0, 60.0, 15.0).await;
        let _ = PROM.series(&["up".into()], 0.0, 60.0).await;
        let _ = PROM.metadata("up").await;
        let _ = PROM.metadata_all().await;
    });
});
