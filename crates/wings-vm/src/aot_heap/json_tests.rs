use super::json_codec::JsonKind;
use super::json_codec::{MAX_JSON_DEPTH, canonicalize, kind};
use super::json_query::{
    array_item, array_push, as_bool, as_float, as_int, decode_string, entry_count, keys,
    object_get, object_set, render_float, render_int,
};

fn canon(input: &str) -> String {
    String::from_utf8(canonicalize(input.as_bytes()).expect("valid json")).unwrap()
}

#[test]
fn canonicalize_strips_whitespace_and_preserves_order() {
    assert_eq!(
        canon("  {  \"a\" : 1 , \"b\" : [ 1 , 2 ]  }  "),
        "{\"a\":1,\"b\":[1,2]}"
    );
    assert_eq!(canon("[ 1 , true , null ]"), "[1,true,null]");
    assert_eq!(canon("  \"x\"  "), "\"x\"");
}

#[test]
fn canonicalize_numbers() {
    assert_eq!(canon("1"), "1");
    assert_eq!(canon("-42"), "-42");
    assert_eq!(canon("0"), "0");
    assert_eq!(canon("-0"), "0");
    assert_eq!(canon("1.5"), "1.5");
    assert_eq!(canon("1.0"), "1.0");
    assert_eq!(canon("2e3"), "2000.0");
    assert_eq!(canon("1E-3"), "0.001");
    assert_eq!(canon("-1.25e2"), "-125.0");
    // Out-of-i64 integer lexemes become floats.
    assert_eq!(canon("9223372036854775808"), "9.223372036854776e18");
}

#[test]
fn canonicalize_rejects_non_finite_and_invalid_numbers() {
    assert!(canonicalize(b"1e400").is_err());
    assert!(canonicalize(b"-1e400").is_err());
    assert!(canonicalize(b"01").is_err());
    assert!(canonicalize(b"1.").is_err());
    assert!(canonicalize(b".5").is_err());
    assert!(canonicalize(b"1e").is_err());
    assert!(canonicalize(b"+1").is_err());
    assert!(canonicalize(b"NaN").is_err());
    assert!(canonicalize(b"Infinity").is_err());
}

#[test]
fn canonicalize_strings_decode_and_minimally_reencode() {
    assert_eq!(canon(r#""a\/b""#), "\"a/b\"");
    assert_eq!(canon(r#""a\nb""#), "\"a\\nb\"");
    assert_eq!(canon(r#""""#), "\"\"");
    // é decoded then re-emitted raw.
    assert_eq!(canon("\"\\u00e9\""), "\"é\"");
    // Control characters are re-escaped.
    assert_eq!(canon("\"\\u0001\""), "\"\\u0001\"");
}

#[test]
fn canonicalize_surrogate_pairs() {
    // 😀 = U+1F600
    assert_eq!(canon(r#""\ud83d\ude00""#), "\"\u{1F600}\"");
    assert!(canonicalize(b"\"\\ud83d\"").is_err());
    assert!(canonicalize(b"\"\\ude00\"").is_err());
    assert!(canonicalize(b"\"\\ud83d\\u0041\"").is_err());
}

#[test]
fn canonicalize_rejects_invalid_json() {
    for bad in [
        "",
        " ",
        "nul",
        "nulll",
        "truee",
        "[1,]",
        "[,1]",
        "{\"a\":}",
        "{\"a\"}",
        "{a:1}",
        "\"unterminated",
        "\"bad\\x\"",
        "\"\t\"",
        "[1 2]",
        "{}x",
        "[] []",
    ] {
        assert!(
            canonicalize(bad.as_bytes()).is_err(),
            "expected rejection: {bad:?}"
        );
    }
}

#[test]
fn canonicalize_depth_limit() {
    let mut ok = String::new();
    for _ in 0..MAX_JSON_DEPTH {
        ok.push('[');
    }
    ok.push('1');
    for _ in 0..MAX_JSON_DEPTH {
        ok.push(']');
    }
    assert!(canonicalize(ok.as_bytes()).is_ok());
    let too_deep = format!("[{ok}]");
    assert!(canonicalize(too_deep.as_bytes()).is_err());
}

#[test]
fn canonicalize_duplicate_keys_first_wins() {
    assert_eq!(canon("{\"a\":1,\"a\":2}"), "{\"a\":1}");
    assert_eq!(canon("{\"a\":1,\"b\":2,\"a\":3}"), "{\"a\":1,\"b\":2}");
    assert_eq!(canon("{\"a\":{\"x\":1},\"a\":null}"), "{\"a\":{\"x\":1}}");
}

#[test]
fn kind_classification() {
    assert_eq!(kind(b"null"), JsonKind::Null);
    assert_eq!(kind(b"true"), JsonKind::Bool);
    assert_eq!(kind(b"false"), JsonKind::Bool);
    assert_eq!(kind(b"12"), JsonKind::Int);
    assert_eq!(kind(b"-7"), JsonKind::Int);
    assert_eq!(kind(b"1.0"), JsonKind::Float);
    assert_eq!(kind(b"2e3"), JsonKind::Float);
    assert_eq!(kind(b"\"x\""), JsonKind::Str);
    assert_eq!(kind(b"[1]"), JsonKind::Arr);
    assert_eq!(kind(b"{}"), JsonKind::Obj);
}

#[test]
fn scalar_accessors() {
    assert_eq!(as_int(b"42"), Some(42));
    assert_eq!(as_int(b"-42"), Some(-42));
    assert_eq!(as_int(b"1.5"), None);
    assert_eq!(as_int(b"\"42\""), None);
    assert_eq!(as_float(b"1.5"), Some(1.5));
    assert_eq!(as_float(b"42"), Some(42.0));
    assert_eq!(as_float(b"\"1.5\""), None);
    assert_eq!(as_bool(b"true"), Some(true));
    assert_eq!(as_bool(b"false"), Some(false));
    assert_eq!(as_bool(b"1"), None);
    assert_eq!(decode_string(b"\"a\\nb\"").unwrap(), b"a\nb");
    assert_eq!(decode_string(b"\"x\"").unwrap(), b"x");
}

#[test]
fn object_get_and_array_item() {
    let obj = b"{\"a\":1,\"b\":[true,{\"c\":null}]}";
    assert_eq!(object_get(obj, b"a"), Some(&b"1"[..]));
    assert_eq!(object_get(obj, b"b"), Some(&b"[true,{\"c\":null}]"[..]));
    assert_eq!(object_get(obj, b"missing"), None);
    assert_eq!(object_get(b"[1]", b"a"), None);
    let nested = object_get(obj, b"b").unwrap();
    assert_eq!(array_item(nested, 0), Some(&b"true"[..]));
    assert_eq!(array_item(nested, 1), Some(&b"{\"c\":null}"[..]));
    assert_eq!(array_item(nested, 2), None);
    // Mixed bracket nesting inside containers must not confuse the scanner.
    let mixed = b"[{\"k\":1},{\"nested\":[{\"deep\":[]}]}]";
    assert_eq!(array_item(mixed, 0), Some(&b"{\"k\":1}"[..]));
    assert_eq!(
        array_item(mixed, 1),
        Some(&b"{\"nested\":[{\"deep\":[]}]}"[..])
    );
    let arr = b"[[1,2],[3]]";
    assert_eq!(array_item(arr, 0), Some(&b"[1,2]"[..]));
    assert_eq!(array_item(arr, 1), Some(&b"[3]"[..]));
    assert_eq!(array_item(b"1", 0), None);
    // Strings with escapes and commas inside values must not break scanning.
    let tricky = b"[\"a,b]}\",{\"k\":\"v\\\"w\"}]";
    assert_eq!(array_item(tricky, 0), Some(&b"\"a,b]}\""[..]));
    assert_eq!(array_item(tricky, 1), Some(&b"{\"k\":\"v\\\"w\"}"[..]));
}

#[test]
fn entry_count_and_keys() {
    assert_eq!(entry_count(b"[]"), 0);
    assert_eq!(entry_count(b"[1,2,3]"), 3);
    assert_eq!(entry_count(b"{}"), 0);
    assert_eq!(entry_count(b"{\"a\":1,\"b\":2}"), 2);
    assert_eq!(entry_count(b"42"), 0);
    let ks = keys(b"{\"a\":1,\"b\\n\":2}");
    assert_eq!(ks, vec![b"a".to_vec(), b"b\n".to_vec()]);
    assert!(keys(b"[1]").is_empty());
}

#[test]
fn object_set_inserts_replaces_and_preserves_order() {
    let obj = b"{\"a\":1,\"b\":2}";
    assert_eq!(
        object_set(obj, b"c", b"3").unwrap(),
        b"{\"a\":1,\"b\":2,\"c\":3}"
    );
    assert_eq!(object_set(obj, b"a", b"9").unwrap(), b"{\"a\":9,\"b\":2}");
    assert_eq!(object_set(b"{}", b"k", b"[1]").unwrap(), b"{\"k\":[1]}");
    assert!(object_set(b"[1]", b"k", b"1").is_err());
    // Keys requiring escapes are emitted canonically.
    assert_eq!(object_set(b"{}", b"a\nb", b"1").unwrap(), b"{\"a\\nb\":1}");
}

#[test]
fn array_push_appends() {
    assert_eq!(array_push(b"[]", b"1").unwrap(), b"[1]");
    assert_eq!(array_push(b"[1]", b"2").unwrap(), b"[1,2]");
    assert_eq!(array_push(b"[1]", b"{\"k\":2}").unwrap(), b"[1,{\"k\":2}]");
    assert!(array_push(b"{}", b"1").is_err());
}

#[test]
fn render_scalar_lexemes() {
    assert_eq!(render_int(0), b"0");
    assert_eq!(render_int(-42), b"-42");
    assert_eq!(render_float(1.0).unwrap(), b"1.0");
    assert_eq!(render_float(0.5).unwrap(), b"0.5");
    assert!(render_float(f64::NAN).is_err());
    assert!(render_float(f64::INFINITY).is_err());
}
