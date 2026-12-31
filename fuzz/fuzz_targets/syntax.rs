#![no_main]

use libfuzzer_sys::fuzz_target;

const MAX_FUZZ_BYTES: usize = 64 * 1024;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_FUZZ_BYTES {
        return;
    }
    let text = String::from_utf8_lossy(data);
    let parsed = wings_syntax::parse(&text);
    if parsed.diagnostics.is_empty() {
        let _ = wings_syntax::format::format_source(&text);
    }
});
