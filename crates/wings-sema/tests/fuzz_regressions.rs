//! Deterministic regression replay of `fuzz/seeds/sema` plus adversarial semantic inputs.

use std::fs;
use std::path::Path;

fn exercise(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    let analysis = wings_sema::analyze(&text);
    let _ = wings_sema::summarize_analysis(&analysis, true);
}

#[test]
fn fuzz_seeds_and_adversarial_sema_never_panic_or_overflow() {
    let seeds_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/seeds/sema");
    if let Ok(entries) = fs::read_dir(&seeds_dir) {
        for entry in entries.flatten() {
            if let Ok(bytes) = fs::read(entry.path()) {
                exercise(&bytes);
            }
        }
    }

    let recursive_alias = "type A = B\ntype B = A\nactor X { state x: A = 0 }";
    let huge_enum_match = "enum E { A(int), B(E), C([E]) }\nactor X { state x = 0\n on f(e: E) -> int => match e { E::A(n) => n, E::B(E::A(n)) => n } }";
    let cases: [&[u8]; 9] = [
        b"",
        b"\0\xFFactor A { on f -> ",
        b"struct S { a: S }\nactor A { state s: S = S { a: 0 } }",
        recursive_alias.as_bytes(),
        huge_enum_match.as_bytes(),
        b"fn g<T>(x: T) -> T => g([x])\nactor A { state x = 0\n on f -> int => g(1) }",
        b"supervisor Sup { children: [child a: Missing()] }\nactor Missing { state x = 0 }",
        b"import \"../../../etc/passwd\"\nactor A { state x = 0 }",
        b"actor A { state x = 0\n on f(a: int) -> int { let c = |v: int| capture(x: int) => c(v); c(a) } }",
    ];
    for case in cases {
        exercise(case);
    }
}
