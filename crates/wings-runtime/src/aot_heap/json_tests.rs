use super::json_codec::JsonKind;
use super::json_codec::{MAX_JSON_DEPTH, kind};
use super::json_index::JsonWork;
use super::json_query::{as_bool, as_float, as_int, render_float, render_int};
use super::{json_codec, json_query};

fn canonicalize(text: &[u8]) -> Result<Vec<u8>, ()> {
    json_codec::canonicalize(text, &mut JsonWork::default())
}

#[test]
fn query_cache_admits_by_scan_cost_and_evicts_the_colder_document() {
    let text = br#"{"a":0,"b":1,"c":2,"d":3,"e":4,"f":5,"g":6,"long_last_key":7}"#;
    let account = crate::ResourceAccount::runtime(crate::Resources {
        bytes: 4096,
        ..Default::default()
    });
    let mut cache = json_query::QueryCache::default();
    let mut work = JsonWork::default();
    for _ in 0..2 {
        assert_eq!(
            cache.lookup(1, text, b"a", &account, &mut work),
            Some(&b"0"[..])
        );
    }
    assert_eq!(account.used().bytes, 0);
    for id in [1, 2, 1, 2] {
        assert_eq!(
            cache.lookup(id, text, b"long_last_key", &account, &mut work),
            Some(&b"7"[..])
        );
    }
    let both = account.used().bytes;
    assert!(both > 0);
    assert_eq!(cache.lookup(3, text, b"absent", &account, &mut work), None);
    assert_eq!(account.used().bytes * 2, both);
    drop(cache);
    assert_eq!(account.used().bytes, 0);
}

#[test]
fn field_index_matches_scan_and_refunds_table() {
    let text = br#"{"a":0,"b":1,"c":2,"d":3,"e":4,"f":5,"g":6,"q\"k":[7,8]}"#;
    let account = crate::ResourceAccount::runtime(crate::Resources {
        bytes: 4096,
        ..Default::default()
    });
    let mut work = JsonWork::default();
    let index = json_query::FieldIndex::build(text, &account, &mut work).unwrap();
    assert!(account.used().bytes > 0);
    for key in ["a", "c", "q\"k", "absent"] {
        assert_eq!(
            index.get(text, key.as_bytes(), &mut work),
            object_get(text, key.as_bytes())
        );
    }
    drop(index);
    assert_eq!(account.used().bytes, 0);
    let tight = crate::ResourceAccount::runtime(crate::Resources {
        bytes: 1,
        ..Default::default()
    });
    assert!(json_query::FieldIndex::build(text, &tight, &mut work).is_none());
    assert_eq!(tight.used().bytes, 0);
}

#[test]
fn json_builders_bound_child_depth_without_counting_strings() {
    let nested = format!(
        "{}\"[{{\\\"\"{}",
        "[".repeat(MAX_JSON_DEPTH - 1),
        "]".repeat(MAX_JSON_DEPTH - 1)
    );
    let limit = array_push(b"[]", nested.as_bytes()).unwrap();
    assert_eq!(canonicalize(&limit).unwrap(), limit);
    assert!(array_push(b"[]", &limit).is_err());
    assert!(object_set(b"{}", b"key", &limit).is_err());
    assert!(object_set(b"{\"key\":1}", b"key", &limit).is_err());
}

#[test]
fn array_cursor_handles_skips_rewinds_and_nested_values() {
    let text = br#"[true,[1,2],"x,y",{},false]"#;
    let mut cursor = (0, 1);
    for index in [0, 1, 2, 4, 5, 0, 3, 1, 2] {
        assert_eq!(
            json_query::array_from(text, index, &mut cursor, &mut JsonWork::default()),
            array_item(text, index)
        );
    }
}

fn object_get<'a>(text: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    json_query::object_get(text, key, &mut JsonWork::default())
}

fn array_item(text: &[u8], index: usize) -> Option<&[u8]> {
    json_query::array_item(text, index, &mut JsonWork::default())
}

fn object_set(text: &[u8], key: &[u8], value: &[u8]) -> Result<Vec<u8>, ()> {
    json_query::object_set(text, key, value, &mut JsonWork::default())
}

fn array_push(text: &[u8], value: &[u8]) -> Result<Vec<u8>, ()> {
    json_query::array_push(text, value, &mut JsonWork::default())
}

fn entry_count(text: &[u8]) -> usize {
    json_query::entry_count(text, &mut JsonWork::default())
}

fn keys(text: &[u8]) -> Vec<Vec<u8>> {
    json_query::keys(text, &mut JsonWork::default())
}

fn decode_string(text: &[u8]) -> Option<Vec<u8>> {
    json_query::decode_string(text, &mut JsonWork::default())
}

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
fn canonicalize_utf8_across_chunk_boundary_and_rejects_invalid_utf8() {
    // Place 3-byte Chinese characters across the 256-byte poll boundary.
    let mut valid = String::from("\"");
    for _ in 0..250 {
        valid.push('a');
    }
    for _ in 0..40 {
        valid.push('中');
    }
    valid.push_str("\\n尾\"");
    assert_eq!(canon(&valid), valid);

    // Invalid UTF-8 bytes inside a string must be rejected.
    assert!(canonicalize(b"\"abc\xffdef\"").is_err());
    assert!(canonicalize(b"\"abc\xe4\xb8def\"").is_err());
    // Long run of invalid continuation bytes must still fail cleanly.
    let mut bad = vec![b'"'];
    bad.extend(std::iter::repeat_n(0x80u8, 300));
    bad.push(b'"');
    assert!(canonicalize(&bad).is_err());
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
fn wide_keys_keep_first_decoded_occurrence_and_validate_duplicates() {
    let fields = (0..2048)
        .map(|index| format!(r#""k{index:04}":{index}"#))
        .collect::<Vec<_>>()
        .join(",");
    let input = format!(r#"{{{fields},"\u006b0000":{{"nested":[1,2]}},"k2047":-1}}"#);
    assert_eq!(canon(&input), format!("{{{fields}}}"));
    assert!(canonicalize(input.replace("[1,2]", "[1,]").as_bytes()).is_err());
    let escaped = br#"{"a\nb":1,"a\\nb":2}"#;
    assert_eq!(object_get(escaped, b"a\nb"), Some(&b"1"[..]));
    assert_eq!(object_get(escaped, br"a\nb"), Some(&b"2"[..]));
    assert_eq!(
        object_set(escaped, br"a\nb", b"3").unwrap(),
        br#"{"a\nb":1,"a\\nb":3}"#
    );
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

#[test]
fn large_json_documents_up_to_4_mib_canonicalize_index_query_and_refund_across_quota_edges() {
    use super::json_codec::MAX_JSON_BYTES;
    use crate::{ResourceAccount, Resources};

    // 1. Within-limit (~1.5 MiB) object with >= 8 fields and offsets well beyond u16::MAX (65,535),
    //    including an escaped key past 1 MiB, verifying FieldIndex u32 offsets + zero-alloc hashing.
    let pad = "x".repeat(200_000);
    let mut big_obj = String::from("{");
    for i in 0..8 {
        if i > 0 {
            big_obj.push(',');
        }
        big_obj.push_str(&format!("\"k{i}\":\"{pad}\""));
    }
    big_obj.push_str(",\"tail\\\"key\":42}");
    assert!(big_obj.len() > 1_600_000 && big_obj.len() < MAX_JSON_BYTES);

    let limits = Resources {
        bytes: 16 << 20,
        ..Default::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let process = tenant.process(limits).unwrap();

    // Canonicalize with process account and verify complete refund on drop.
    let canon_buf = {
        let mut work = JsonWork::new_for_test(process.clone());
        let out = json_codec::canonicalize_accounted(big_obj.as_bytes(), &mut work).unwrap();
        assert!(runtime.used().bytes >= out.len() as u64);
        assert_eq!(out.as_slice(), big_obj.as_bytes());
        out.into_vec()
    };
    assert_eq!(runtime.used().bytes, 0);

    // FieldIndex builds and looks up fields at offsets > 65,535 (including escaped keys).
    let mut work = JsonWork::new_for_test(process.clone());
    let index = json_query::FieldIndex::build(&canon_buf, &process, &mut work).unwrap();
    assert!(runtime.used().bytes > 0);
    assert_eq!(
        index.get(&canon_buf, b"tail\"key", &mut work),
        Some(&b"42"[..])
    );
    assert_eq!(
        index.get(&canon_buf, b"k7", &mut work).map(<[u8]>::len),
        Some(pad.len() + 2)
    );
    assert_eq!(index.get(&canon_buf, b"missing", &mut work), None);
    drop(index);
    assert_eq!(runtime.used().bytes, 0);

    // QueryCache falls back cleanly to linear scan when quota cannot fit FieldIndex.
    let tight = ResourceAccount::runtime(Resources {
        bytes: 64,
        ..Default::default()
    });
    let mut cache = json_query::QueryCache::default();
    let mut tight_work = JsonWork::new_for_test(tight.clone());
    for _ in 0..3 {
        assert_eq!(
            cache.lookup(1, &canon_buf, b"tail\"key", &tight, &mut tight_work),
            Some(&b"42"[..])
        );
    }
    assert_eq!(tight.used().bytes, 0);

    // 2. Exact 4 MiB JSON string literal succeeds; 4 MiB + 1 byte is rejected.
    let mut exact = Vec::with_capacity(MAX_JSON_BYTES);
    exact.push(b'"');
    exact.resize(MAX_JSON_BYTES - 1, b'a');
    exact.push(b'"');
    assert_eq!(exact.len(), MAX_JSON_BYTES);
    {
        let mut work = JsonWork::new_for_test(process.clone());
        let parsed = json_codec::canonicalize_accounted(&exact, &mut work).unwrap();
        assert_eq!(parsed.len(), MAX_JSON_BYTES);
        let decoded = json_query::decode_string_accounted(parsed.as_slice(), &mut work).unwrap();
        assert_eq!(decoded.len(), MAX_JSON_BYTES - 2);
    }
    assert_eq!(runtime.used().bytes, 0);

    // Over limit: 4 MiB + 1 byte rejected without charging.
    let mut over = Vec::with_capacity(MAX_JSON_BYTES + 1);
    over.push(b'"');
    over.resize(MAX_JSON_BYTES, b'a');
    over.push(b'"');
    {
        let mut work = JsonWork::new_for_test(process.clone());
        assert!(json_codec::canonicalize_accounted(&over, &mut work).is_err());
        assert!(work.finish(()).is_ok());
    }
    assert_eq!(runtime.used().bytes, 0);

    // 3. Quota exhaustion at Process / Tenant / Runtime returns STATUS_HEAP_EXHAUSTED and refunds.
    let small_limits = Resources {
        bytes: 128 << 10,
        ..Default::default()
    };
    let rt_small = ResourceAccount::runtime(small_limits);
    let tn_small = rt_small.tenant(small_limits).unwrap();
    let pr_small = tn_small.process(small_limits).unwrap();
    {
        let mut work = JsonWork::new_for_test(pr_small.clone());
        assert!(json_codec::canonicalize_accounted(&exact, &mut work).is_err());
        assert_eq!(work.finish(()), Err(wings_abi::STATUS_HEAP_EXHAUSTED));
    }
    assert_eq!(rt_small.used().bytes, 0);
}
