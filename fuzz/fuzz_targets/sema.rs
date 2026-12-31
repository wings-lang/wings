#![no_main]

use libfuzzer_sys::fuzz_target;

const MAX_FUZZ_BYTES: usize = 64 * 1024;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_FUZZ_BYTES {
        return;
    }
    let text = String::from_utf8_lossy(data);
    let analysis = wings_sema::analyze(&text);
    let _ = wings_sema::summarize_analysis(&analysis, true);
});
