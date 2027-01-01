use wings_stdlib::search::{Matches, Scan};
use wings_stdlib::{BUILTINS, Kind, Lowering, Runtime, Static, constructor, method};

fn find_all(source: &[u8], pattern: &[u8]) -> (Vec<usize>, usize) {
    let mut matches = Matches::default();
    let mut out = Vec::new();
    let mut yields = 0usize;
    loop {
        match matches.advance(source, pattern) {
            Scan::Found(pos) => out.push(pos),
            Scan::Pending => yields += 1,
            Scan::Done => break,
        }
    }
    // Calling advance again after Done must remain Done.
    assert_eq!(matches.advance(source, pattern), Scan::Done);
    (out, yields)
}

fn reference_non_overlapping(source: &[u8], pattern: &[u8]) -> Vec<usize> {
    if pattern.is_empty() || pattern.len() > source.len() {
        return Vec::new();
    }
    let mut result = Vec::new();
    let mut i = 0;
    while i + pattern.len() <= source.len() {
        if &source[i..i + pattern.len()] == pattern {
            result.push(i);
            i += pattern.len();
        } else {
            i += 1;
        }
    }
    result
}

#[test]
fn search_handles_empty_oversized_and_boundary_inputs() {
    assert_eq!(find_all(b"", b"").0, Vec::<usize>::new());
    assert_eq!(find_all(b"abc", b"").0, Vec::<usize>::new());
    assert_eq!(find_all(b"", b"a").0, Vec::<usize>::new());
    assert_eq!(find_all(b"ab", b"abc").0, Vec::<usize>::new());

    // Exact full-buffer match across single-byte, short, and long (>32) paths.
    for len in [1usize, 2, 16, 32, 33, 128, 400] {
        let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        assert_eq!(find_all(&data, &data).0, vec![0], "len={len}");
    }
}

#[test]
fn search_binary_data_periodic_and_aperiodic_long_patterns() {
    // All 256 byte values repeated; search for patterns of lengths around boundaries 1, 2, 32, 33, 64, 300.
    let mut source = Vec::with_capacity(2048);
    for round in 0..8 {
        for byte in 0u8..=255 {
            source.push(byte.wrapping_add(round));
        }
    }

    for &(start, len) in &[
        (0, 1),
        (255, 1),
        (10, 2),
        (50, 31),
        (50, 32),
        (50, 33),
        (120, 64),
        (200, 300),
    ] {
        let pattern = &source[start..start + len];
        let (found, _) = find_all(&source, pattern);
        assert_eq!(
            found,
            reference_non_overlapping(&source, pattern),
            "start={start}, len={len}"
        );
    }

    // Long periodic pattern with crit_pos == 0 (all identical bytes, > STEP_BUDGET so it yields).
    let zeros = vec![0u8; 1000];
    let pat_zeros = vec![0u8; 300];
    let (found, yields) = find_all(&zeros, &pat_zeros);
    assert_eq!(found, reference_non_overlapping(&zeros, &pat_zeros));
    assert!(yields > 0);

    // Long periodic pattern with period 3 (e.g. "abc" * 100) and a miss then hit.
    let pat: Vec<u8> = b"abc".repeat(100);
    let mut hay = b"abc".repeat(99);
    hay.push(b'x');
    hay.extend_from_slice(&pat);
    hay.extend_from_slice(b"zz");
    hay.extend_from_slice(&pat);
    let (found, yields) = find_all(&hay, &pat);
    assert_eq!(found, reference_non_overlapping(&hay, &pat));
    assert_eq!(found.len(), 2);
    assert!(yields > 0);

    // Long aperiodic pattern whose period verification fails mid-way (triggers non-periodic ScanRight/ScanLeft).
    let mut aperiodic = b"z".repeat(40);
    aperiodic.extend_from_slice(&b"a".repeat(300));
    aperiodic.push(b'z');
    let mut hay2 = b"z".repeat(39);
    hay2.extend_from_slice(&b"a".repeat(300));
    hay2.push(b'z');
    hay2.extend_from_slice(&aperiodic);
    let (found, _) = find_all(&hay2, &aperiodic);
    assert_eq!(found, reference_non_overlapping(&hay2, &aperiodic));
}

#[test]
fn registry_kind_display_namespace_and_receiver_matching() {
    assert_eq!(Kind::Str.to_string(), "str");
    assert_eq!(Kind::Int.to_string(), "int");
    assert_eq!(Kind::Duration.to_string(), "duration");
    assert_eq!(Kind::Size.to_string(), "size");
    assert_eq!(Kind::Float.to_string(), "float");
    assert_eq!(Kind::Bool.to_string(), "bool");
    assert_eq!(Kind::Bytes.to_string(), "bytes");
    assert_eq!(Kind::Json.to_string(), "json");
    assert_eq!(Kind::List.to_string(), "[T]");
    assert_eq!(Kind::Map.to_string(), "map<K, V>");
    assert_eq!(Kind::Key.to_string(), "K");
    assert_eq!(Kind::Value.to_string(), "V");
    assert_eq!(Kind::Element.to_string(), "T");
    assert_eq!(Kind::Decoded.to_string(), "Result<T, str>");
    assert_eq!(Kind::Mapped.to_string(), "U");
    assert_eq!(Kind::Accumulator.to_string(), "A");
    assert_eq!(Kind::Predicate.to_string(), "|T| -> bool");
    assert_eq!(Kind::Transform.to_string(), "|T| -> U");
    assert_eq!(Kind::Step.to_string(), "|A, T| -> A");
    assert_eq!(Kind::MapStep.to_string(), "|A, K, V| -> A");
    assert_eq!(Kind::Optional(&Kind::Int).to_string(), "int?");
    assert_eq!(Kind::Items(&Kind::Str).to_string(), "[str]");
    assert_eq!(
        Kind::Optional(&Kind::Items(&Kind::Json)).to_string(),
        "[json]?"
    );

    // Namespace mapping.
    for (kind, expected) in [
        (Kind::Str, Some("str")),
        (Kind::Int, Some("int")),
        (Kind::Duration, Some("duration")),
        (Kind::Size, Some("size")),
        (Kind::Float, Some("float")),
        (Kind::Bool, Some("bool")),
        (Kind::Bytes, Some("bytes")),
        (Kind::Json, Some("json")),
        (Kind::List, None),
        (Kind::Map, None),
        (Kind::Element, None),
        (Kind::Optional(&Kind::Str), None),
        (Kind::Items(&Kind::Str), None),
    ] {
        assert_eq!(kind.as_namespace(), expected);
    }

    // Receiver matching: specialized list matches generic List, not vice versa.
    assert!(Kind::Items(&Kind::Str).matches_receiver(Kind::List));
    assert!(Kind::Items(&Kind::Int).matches_receiver(Kind::List));
    assert!(Kind::Items(&Kind::Str).matches_receiver(Kind::Items(&Kind::Str)));
    assert!(!Kind::List.matches_receiver(Kind::Items(&Kind::Str)));
    assert!(!Kind::Items(&Kind::Int).matches_receiver(Kind::Items(&Kind::Str)));
    assert!(!Kind::Str.matches_receiver(Kind::Bytes));
}

#[test]
fn registry_lookup_formatting_and_runtime_id_bijection() {
    // Runtime IDs are dense 0..=48 and out-of-range returns None.
    for id in 0..=48u32 {
        let rt = Runtime::from_id(id).unwrap_or_else(|| panic!("missing Runtime id {id}"));
        assert_eq!(rt as u32, id);
    }
    assert_eq!(Runtime::from_id(49), None);
    assert_eq!(Runtime::from_id(u32::MAX), None);

    // Display formatting for static generic, static non-generic, and instance methods.
    let decode = constructor("json", "decode").unwrap();
    assert_eq!(decode.lowering, Lowering::Static(Static::JsonDecode));
    assert_eq!(decode.label(), "json::decode");
    assert_eq!(
        decode.to_string(),
        "json::decode::<T>(str) -> Result<T, str>"
    );

    let parse_radix = constructor("int", "parse_radix").unwrap();
    assert_eq!(parse_radix.lowering, Lowering::Runtime(Runtime::ParseRadix));
    assert_eq!(parse_radix.label(), "int::parse_radix");
    assert_eq!(
        parse_radix.to_string(),
        "int::parse_radix(str, int) -> int?"
    );

    let replace = method(Kind::Str, "replace").unwrap();
    assert_eq!(replace.label(), "replace");
    assert_eq!(replace.to_string(), "str.replace(str, str) -> str");

    // Static methods are not returned by method(), and instance methods are not returned by constructor().
    assert!(method(Kind::Int, "parse").is_none());
    assert!(constructor("str", "trim").is_none());
    assert!(constructor("unknown", "parse").is_none());

    // Specialized [str] resolves both generic List methods and [str]-only `join`.
    assert!(method(Kind::Items(&Kind::Str), "len").is_some());
    assert_eq!(
        method(Kind::Items(&Kind::Str), "join").unwrap().lowering,
        Lowering::Runtime(Runtime::Join)
    );
    assert!(method(Kind::Items(&Kind::Int), "join").is_none());

    // Every builtin formats non-emptily and has consistent static/method flags.
    assert!(BUILTINS.len() >= 90);
    for builtin in BUILTINS {
        let formatted = builtin.to_string();
        assert!(formatted.contains(" -> "), "{formatted}");
        if builtin.is_static {
            assert!(formatted.contains("::"), "{formatted}");
        } else {
            assert!(formatted.contains('.'), "{formatted}");
        }
    }
}
