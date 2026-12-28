use wings_stdlib::Runtime;
use wings_stdlib::encoding::{chunk, exact_encoded_len};
use wings_stdlib::number::{
    MAX_NUMBER_BYTES, float, format_f64, integer, parse_float, parse_integer, parse_radix,
};
use wings_stdlib::text::{
    Case, Trim, convert_case, inspect_case_chunk, measure_case_chunk, write_case_chunk,
};

fn run_encoding(function: Runtime, mut input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    while !input.is_empty() {
        let consumed = chunk(function, input, |bytes| out.extend_from_slice(bytes))?;
        assert!(consumed > 0 && consumed <= input.len());
        input = &input[consumed..];
    }
    Some(out)
}

#[test]
fn format_f64_covers_specials_fixed_point_and_scientific_thresholds() {
    let render = |v: f64| -> String {
        let mut buf = [0u8; 40];
        String::from_utf8(format_f64(v, &mut buf).to_vec()).unwrap()
    };

    assert_eq!(render(f64::NAN), "nan");
    assert_eq!(render(f64::INFINITY), "inf");
    assert_eq!(render(f64::NEG_INFINITY), "-inf");
    assert_eq!(render(0.0), "0.0");
    assert_eq!(render(-0.0), "-0.0");
    assert_eq!(render(1.0), "1.0");
    assert_eq!(render(-42.0), "-42.0");
    assert_eq!(render(3.125), "3.125");

    // Exponent range [-4, 15] stays fixed-point; outside switches to scientific.
    assert_eq!(render(1e-4), "0.0001");
    assert_eq!(render(1e-5), "1e-5");
    assert_eq!(render(1e15), "1000000000000000.0");
    assert_eq!(render(1e16), "1e16");
    assert_eq!(render(-1e16), "-1e16");

    // Extreme finite magnitudes round-trip back through parse_float.
    for value in [
        f64::MAX,
        f64::MIN,
        f64::MIN_POSITIVE,
        f64::from_bits(1),
        -f64::from_bits(1),
        std::f64::consts::PI,
        -1.234567890123456e-120,
    ] {
        let rendered = render(value);
        assert_eq!(
            parse_float(rendered.as_bytes()).map(f64::to_bits),
            Some(value.to_bits()),
            "round-trip failed for {value} -> {rendered}"
        );
    }
}

#[test]
fn integer_and_float_operations_cover_all_variants_and_reject_unsupported() {
    // Integer operations.
    assert_eq!(integer(Runtime::IntAbs, [0, 0, 0]), Some(0));
    assert_eq!(integer(Runtime::IntAbs, [-99, 0, 0]), Some(99));
    assert_eq!(integer(Runtime::IntAbs, [i64::MAX, 0, 0]), Some(i64::MAX));
    assert_eq!(integer(Runtime::IntAbs, [i64::MIN, 0, 0]), None);

    assert_eq!(integer(Runtime::IntMin, [10, -5, 0]), Some(-5));
    assert_eq!(integer(Runtime::IntMax, [10, -5, 0]), Some(10));
    assert_eq!(integer(Runtime::IntClamp, [-10, 0, 5]), Some(0));
    assert_eq!(integer(Runtime::IntClamp, [3, 0, 5]), Some(3));
    assert_eq!(integer(Runtime::IntClamp, [10, 0, 5]), Some(5));
    assert_eq!(integer(Runtime::IntClamp, [3, 6, 5]), None);

    assert_eq!(integer(Runtime::IntCheckedAdd, [100, -40, 0]), Some(60));
    assert_eq!(integer(Runtime::IntCheckedAdd, [i64::MAX, 1, 0]), None);
    assert_eq!(integer(Runtime::IntCheckedMul, [-7, 6, 0]), Some(-42));
    assert_eq!(integer(Runtime::IntCheckedMul, [i64::MAX, 2, 0]), None);

    // Unsupported Runtime variants for integer().
    assert_eq!(integer(Runtime::Trim, [1, 2, 3]), None);
    assert_eq!(integer(Runtime::FloatAbs, [1, 2, 3]), None);

    // Float operations.
    assert_eq!(
        float(Runtime::FloatAbs, [-0.0, 0.0, 0.0]).map(f64::to_bits),
        Some(0.0f64.to_bits())
    );
    assert_eq!(float(Runtime::FloatAbs, [-2.5, 0.0, 0.0]), Some(2.5));
    assert_eq!(float(Runtime::FloatMin, [3.0, 1.5, 0.0]), Some(1.5));
    assert_eq!(float(Runtime::FloatMax, [3.0, 1.5, 0.0]), Some(3.0));
    assert_eq!(float(Runtime::FloatClamp, [-1.0, 0.0, 2.0]), Some(0.0));
    assert_eq!(float(Runtime::FloatClamp, [1.25, 0.0, 2.0]), Some(1.25));
    assert_eq!(float(Runtime::FloatClamp, [9.0, 0.0, 2.0]), Some(2.0));
    assert_eq!(float(Runtime::FloatClamp, [1.0, 2.0, 2.0]), Some(2.0));
    assert_eq!(float(Runtime::FloatClamp, [1.0, 3.0, 2.0]), None);

    // Non-finite arguments in any position return None.
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(float(Runtime::FloatMin, [bad, 1.0, 0.0]), None);
        assert_eq!(float(Runtime::FloatMin, [1.0, bad, 0.0]), None);
        assert_eq!(float(Runtime::FloatMax, [bad, 1.0, 0.0]), None);
        assert_eq!(float(Runtime::FloatMax, [1.0, bad, 0.0]), None);
        assert_eq!(float(Runtime::FloatClamp, [bad, 0.0, 1.0]), None);
        assert_eq!(float(Runtime::FloatClamp, [0.5, bad, 1.0]), None);
        assert_eq!(float(Runtime::FloatClamp, [0.5, 0.0, bad]), None);
    }
    assert_eq!(float(Runtime::IntAbs, [1.0, 2.0, 3.0]), None);
}

#[test]
fn parse_radix_integer_and_float_edge_cases() {
    // All valid radices 2..=36 parse "10" to radix itself.
    for radix in 2..=36 {
        assert_eq!(parse_radix(b"10", radix), Some(radix));
        assert_eq!(parse_radix(b"-10", radix), Some(-radix));
    }
    // Invalid UTF-8 bytes fail cleanly.
    assert_eq!(parse_integer(&[0xff, 0xfe]), None);
    assert_eq!(parse_radix(&[0x80], 16), None);
    assert_eq!(parse_float(&[0xc0, 0xaf]), None);

    // Leading zeros right at MAX_NUMBER_BYTES succeed; one byte over fails.
    let mut padded = vec![b'0'; MAX_NUMBER_BYTES];
    padded[MAX_NUMBER_BYTES - 1] = b'7';
    assert_eq!(parse_integer(&padded), Some(7));
    assert_eq!(parse_float(&padded), Some(7.0));
    padded.push(b'0');
    assert_eq!(parse_integer(&padded), None);
    assert_eq!(parse_float(&padded), None);
}

#[test]
fn encoding_exact_lengths_chunk_bounds_and_error_cases() {
    // Exact length formulas and overflow protection.
    assert_eq!(exact_encoded_len(Runtime::Hex, 0), Some(0));
    assert_eq!(exact_encoded_len(Runtime::Hex, 13), Some(26));
    assert_eq!(exact_encoded_len(Runtime::Hex, usize::MAX), None);

    assert_eq!(exact_encoded_len(Runtime::Base64, 0), Some(0));
    assert_eq!(exact_encoded_len(Runtime::Base64, 1), Some(4));
    assert_eq!(exact_encoded_len(Runtime::Base64, 2), Some(4));
    assert_eq!(exact_encoded_len(Runtime::Base64, 3), Some(4));
    assert_eq!(exact_encoded_len(Runtime::Base64, 4), Some(8));
    assert_eq!(exact_encoded_len(Runtime::Base64, usize::MAX), None);
    assert_eq!(exact_encoded_len(Runtime::Base64, usize::MAX - 1), None);

    for non_exact in [
        Runtime::Url,
        Runtime::FromHex,
        Runtime::FromBase64,
        Runtime::FromUrl,
        Runtime::Trim,
    ] {
        assert_eq!(exact_encoded_len(non_exact, 10), None);
    }

    // Empty input consumes 0 bytes and emits nothing.
    for func in [
        Runtime::Hex,
        Runtime::FromHex,
        Runtime::Base64,
        Runtime::FromBase64,
        Runtime::Url,
        Runtime::FromUrl,
    ] {
        let mut called = false;
        assert_eq!(chunk(func, b"", |_| called = true), Some(0));
        assert!(!called);
    }

    // Unsupported function on non-empty input returns None.
    assert_eq!(chunk(Runtime::Trim, b"abc", |_| {}), None);

    // Chunk size cap: at most 64 loop iterations per call.
    let big = vec![b'A'; 512];
    assert_eq!(chunk(Runtime::Hex, &big, |_| {}), Some(64));
    assert_eq!(chunk(Runtime::Url, &big, |_| {}), Some(64));
    assert_eq!(chunk(Runtime::Base64, &big, |_| {}), Some(64 * 3));
    assert_eq!(
        chunk(Runtime::FromHex, &vec![b'a'; 512], |_| {}),
        Some(64 * 2)
    );
    assert_eq!(chunk(Runtime::FromBase64, &big, |_| {}), Some(64 * 4));

    // URL unreserved characters pass through untouched; reserved bytes uppercase %XX.
    let unreserved = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    assert_eq!(run_encoding(Runtime::Url, unreserved).unwrap(), unreserved);
    assert_eq!(
        run_encoding(Runtime::Url, b"\x00\x0a\x1f \xff").unwrap(),
        b"%00%0A%1F%20%FF"
    );
    // FromUrl accepts mixed-case hex and keeps '+' literal.
    assert_eq!(
        run_encoding(Runtime::FromUrl, b"a+b%2b%2B%7e").unwrap(),
        b"a+b++~"
    );
    // FromHex accepts uppercase and lowercase hex.
    assert_eq!(
        run_encoding(Runtime::FromHex, b"00aAfF7c").unwrap(),
        vec![0x00, 0xaa, 0xff, 0x7c]
    );
}

#[test]
fn text_case_and_trim_edge_cases() {
    // Empty string invariants.
    assert_eq!(inspect_case_chunk(Case::Lower, ""), (0, 0, false));
    assert_eq!(inspect_case_chunk(Case::Upper, ""), (0, 0, false));
    assert_eq!(measure_case_chunk(Case::Lower, ""), (0, 0));
    assert_eq!(convert_case(Case::Lower, "", 0).as_deref(), Some(""));
    let mut emitted = Vec::new();
    write_case_chunk(Case::Upper, "", |b| emitted.extend_from_slice(b));
    assert!(emitted.is_empty());

    // Exact max_bytes boundary vs 1 byte short on expanding Unicode ligature.
    // "ﬁ" (3 bytes UTF-8) uppercases to "FI" (2 bytes); "ß" (2 bytes) -> "SS" (2 bytes);
    // "İ" (2 bytes) lowercases to "i\u{307}" (3 bytes).
    assert_eq!(
        convert_case(Case::Upper, "\u{fb01}", 2).as_deref(),
        Some("FI")
    );
    assert_eq!(convert_case(Case::Upper, "\u{fb01}", 1), None);
    assert_eq!(
        convert_case(Case::Lower, "İ", 3).as_deref(),
        Some("i\u{307}")
    );
    assert_eq!(convert_case(Case::Lower, "İ", 2), None);

    // Multi-chunk Trim with empty chunks and various Unicode whitespace.
    let sample = "\u{2003}\u{00a0}  hello\u{3000}world \t\u{2028}";
    let mut trim = Trim::default();
    trim.push("");
    trim.push("\u{2003}");
    trim.push("\u{00a0}  he");
    trim.push("");
    trim.push("llo\u{3000}wor");
    trim.push("ld \t\u{2028}");

    let (both, both_scalars) = trim.finish();
    assert_eq!(&sample[both], "hello\u{3000}world");
    assert_eq!(both_scalars, 11);

    let (start, start_scalars) = trim.finish_start();
    assert_eq!(&sample[start], "hello\u{3000}world \t\u{2028}");
    assert_eq!(start_scalars, 14);

    let (end, end_scalars) = trim.finish_end();
    assert_eq!(&sample[end], "\u{2003}\u{00a0}  hello\u{3000}world");
    assert_eq!(end_scalars, 15);
}
