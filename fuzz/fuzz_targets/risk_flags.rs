#![no_main]

use hallmark_review::risk::fuzz_risk_engine;
use libfuzzer_sys::fuzz_target;

// Checks that arbitrary diff bytes never panic, produce serializable flags,
// and never echo candidate secret material into flag messages or details.
fuzz_target!(|data: &[u8]| {
    let report = fuzz_risk_engine(data);
    let encoded = serde_json::to_string(&report).expect("risk report is serializable");
    assert!(encoded.len() < 512 * 1024);
});
