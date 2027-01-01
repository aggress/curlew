#![no_main]

#[allow(dead_code)]
#[path = "../../src/report.rs"]
mod report;

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(msg) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(report::Report { run: Some(run), .. }) = report::parse(msg) {
        let _ = report::failed_set_diff(&run, &[run.clone(), report::Run::default()]);
    }
});
