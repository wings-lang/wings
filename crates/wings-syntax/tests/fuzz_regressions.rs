//! Deterministic regression replay of `fuzz/seeds/syntax` plus adversarial parser/formatter inputs.

use std::fs;
use std::path::Path;

fn exercise(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    let parsed = wings_syntax::parse(&text);
    if parsed.diagnostics.is_empty() {
        let _ = wings_syntax::format::format_source(&text);
    }
}

#[test]
fn fuzz_seeds_and_adversarial_syntax_never_panic_or_overflow() {
    let seeds_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/seeds/syntax");
    if let Ok(entries) = fs::read_dir(&seeds_dir) {
        for entry in entries.flatten() {
            if let Ok(bytes) = fs::read(entry.path()) {
                exercise(&bytes);
            }
        }
    }

    let deep_parens = format!(
        "actor A {{ state x = 0\n on f -> int => {}0{} }}",
        "(".repeat(256),
        ")".repeat(256)
    );
    let deep_braces = format!(
        "actor A {{ state x = 0\n on f -> int {}0{} }}",
        "{".repeat(128),
        "}".repeat(128)
    );
    let deep_lists = format!(
        "actor A {{ state x = 0\n on f -> int {{ let a = {}0{}; 0 }} }}",
        "[".repeat(128),
        "]".repeat(128)
    );
    let cases: [&[u8]; 12] = [
        b"",
        b"\0\0\xFF\xFE",
        b"actor",
        b"actor A { state x = ",
        b"fn f<T, U, V>(a: map<str, [T?]>) -> ",
        b"match x { [a, ..[b, ..[c, ..d]]] if a == b => ",
        b"\"unterminated \\u{10FFFF} \\x00",
        b"f\"nested { { { ",
        b"supervisor S { strategy: one_for_one, children: [",
        deep_parens.as_bytes(),
        deep_braces.as_bytes(),
        deep_lists.as_bytes(),
    ];
    for case in cases {
        exercise(case);
    }
}
