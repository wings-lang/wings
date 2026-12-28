use super::*;

// ---------------------------------------------------------------- strings & bytes

#[test]
fn string_concat_and_equality_use_string_specific_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on cat(a: str, b: str) -> str { a + b }
            on same(a: str, b: str) -> bool { a == b }
            on different(a: str, b: str) -> bool { a != b }
        }
        "#,
    );
    let cat = &handler(&program, "cat").function;
    assert_eq!(
        count(cat, |op| matches!(op, Operation::ConcatStrings(..))),
        1
    );
    let same = &handler(&program, "same").function;
    assert_eq!(
        count(same, |op| matches!(op, Operation::EqualStrings(..))),
        1
    );
    let different = &handler(&program, "different").function;
    assert_eq!(
        count(different, |op| matches!(op, Operation::EqualStrings(..))),
        1
    );
    // `!=` inverts the string equality with a compare against false.
    assert_eq!(
        count(different, |op| matches!(
            op,
            Operation::Compare(Comparison::Equal, _, _)
        )),
        1
    );
}

#[test]
fn compound_string_assignment_uses_concat() {
    let program = lower_ok(
        r#"
        actor P {
            state text = "a"
            on t(s: str) {
                text += s
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(op, Operation::ConcatStrings(..))),
        1
    );
}

#[test]
fn interpolated_strings_fuse_parts_into_single_format_string() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(v: int, flag: bool) -> str { f"n{v}b{flag}" }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(op, Operation::IntToString(_))),
        0
    );
    assert_eq!(
        count(function, |op| matches!(op, Operation::BoolToString(_))),
        0
    );
    assert_eq!(
        count(function, |op| matches!(op, Operation::ConcatStrings(..))),
        0
    );
    assert_eq!(
        count(function, |op| matches!(op, Operation::FormatString { .. })),
        1
    );
    assert!(function.instructions.iter().any(|instruction| matches!(
        &instruction.operation,
        Operation::FormatString { blob, pieces, arguments }
            if blob == "nb"
                && arguments.len() == 2
                && pieces
                    == &[
                        FormatPiece::Literal { offset: 0, len: 1 },
                        FormatPiece::Int(0),
                        FormatPiece::Literal { offset: 1, len: 1 },
                        FormatPiece::Bool(1),
                    ]
    )));
}

#[test]
fn string_methods_lower_to_string_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on len(s: str) -> int { s.len() }
            on empty(s: str) -> bool { s.is_empty() }
            on at(s: str, i: int) -> int { s.at(i) }
            on slice(s: str, start: int, end: int) -> str { s[start..end] }
            on bytes(s: str) -> bytes { s.bytes() }
            on roundtrip(b: bytes) -> str { b.to_str() }
        }
        "#,
    );
    let len = &handler(&program, "len").function;
    assert_eq!(count(len, |op| matches!(op, Operation::StringLen(_))), 1);
    let empty = &handler(&program, "empty").function;
    // is_empty lowers to a length read compared against zero.
    assert_eq!(count(empty, |op| matches!(op, Operation::StringLen(_))), 1);
    assert_eq!(
        count(empty, |op| matches!(
            op,
            Operation::Compare(Comparison::Equal, _, _)
        )),
        1
    );
    let at = &handler(&program, "at").function;
    assert_eq!(count(at, |op| matches!(op, Operation::StringAt(..))), 1);
    let slice = &handler(&program, "slice").function;
    assert_eq!(
        count(slice, |op| matches!(op, Operation::StringSlice(_))),
        1
    );
    let bytes = &handler(&program, "bytes").function;
    assert_eq!(
        count(bytes, |op| matches!(op, Operation::StringBytes(_))),
        1
    );
    let roundtrip = &handler(&program, "roundtrip").function;
    assert_eq!(
        count(roundtrip, |op| matches!(op, Operation::StringFromBytes(_))),
        1
    );
}

#[test]
fn bytes_methods_and_fill_lower_to_bytes_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on make(len: int, byte: int) -> bytes { bytes::fill(len, byte) }
            on at(b: bytes, i: int) -> int { b.at(i) }
            on set(b: bytes, i: int, v: int) -> bytes { b.set(i, v) }
            on word(b: bytes, i: int) -> int { b.i64_at(i) }
            on set_word(b: bytes, i: int, v: int) -> bytes { b.set_i64(i, v) }
        }
        "#,
    );
    let make = &handler(&program, "make").function;
    assert_eq!(count(make, |op| matches!(op, Operation::FillBytes(..))), 1);
    let at = &handler(&program, "at").function;
    assert_eq!(count(at, |op| matches!(op, Operation::ByteAt(..))), 1);
    let set = &handler(&program, "set").function;
    assert_eq!(count(set, |op| matches!(op, Operation::ReplaceByte(_))), 1);
    let word = &handler(&program, "word").function;
    assert_eq!(count(word, |op| matches!(op, Operation::ReadI64Be(..))), 1);
    let set_word = &handler(&program, "set_word").function;
    assert_eq!(
        count(set_word, |op| matches!(op, Operation::ReplaceI64Be(_))),
        1
    );
}

// ---------------------------------------------------------------- lists

#[test]
fn list_literals_prepend_elements_in_reverse_order() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> [int] { [1, 2, 3] }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let prepends = positions(function, |op| matches!(op, Operation::PrependInt(..)));
    assert_eq!(prepends.len(), 3);
    let empty = positions(function, |op| matches!(op, Operation::EmptyInts));
    assert_eq!(empty.len(), 1);
    assert!(empty[0] < prepends[0]);
    // First prepended element is the last literal element (3), so reading the
    // chain backwards rebuilds [1, 2, 3].
    let Operation::PrependInt(first_elem, first_tail) = op_at(function, prepends[0]) else {
        unreachable!()
    };
    assert!(matches!(
        op_at(function, *first_elem),
        Operation::Constant(3)
    ));
    assert_eq!(*first_tail, empty[0]);
    let Operation::PrependInt(last_elem, _) = op_at(function, prepends[2]) else {
        unreachable!()
    };
    assert!(matches!(
        op_at(function, *last_elem),
        Operation::Constant(1)
    ));
}

#[test]
fn list_literals_with_spread_tail_start_from_the_tail() {
    let program = lower_ok(
        r#"
        actor P {
            state values: [int] = []
            on t -> [int] { [9, ..values] }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(op, Operation::PrependInt(..))),
        1
    );
    // No empty list is constructed when a spread tail is present.
    assert_eq!(count(function, |op| matches!(op, Operation::EmptyInts)), 0);
}

#[test]
fn list_emptiness_and_reference_spread_lower_to_list_operations() {
    let program = lower_ok(
        r#"
        actor P {
            on empty(xs: [int]) -> bool { xs.is_empty() }
            on push(value: str) -> [str] { [value, ..[]] }
        }
        "#,
    );
    let empty = &handler(&program, "empty").function;
    let checks = count(empty, |op| matches!(op, Operation::IsEmptyInts(_)));
    assert_eq!(checks, 1);
    let push = &handler(&program, "push").function;
    let prepends = positions(push, |op| matches!(op, Operation::PrependRef(..)));
    assert_eq!(prepends.len(), 1);
    let ty = push.instructions[prepends[0]].ty;
    assert!(matches!(
        ty,
        ValueType::ListRef(idx) if program.schemas.as_ref().list_element(idx) == Some(ValueType::StringRef)
    ));
}

#[test]
fn list_schema_capacity_counts_int_lists_toward_limit() {
    let build_source = |struct_count: usize| {
        let mut src = String::from("actor Cap {\n");
        for i in 0..struct_count {
            src.push_str(&format!("    struct Item{i} {{ v: int }}\n"));
        }
        src.push_str("    state n = 0\n    on ping -> int {\n        let ints: [int] = []\n");
        for i in 0..struct_count {
            src.push_str(&format!("        let _: [Item{i}] = []\n"));
        }
        src.push_str("        match ints { [h, .._] => h, [] => 0 }\n    }\n}\n");
        src
    };

    // 1 (`[int]`) + 31 (`[Item0]`..`[Item30]`) = 32 == MAX_LIST_SCHEMAS.
    let at_limit = build_source(wings_abi::MAX_LIST_SCHEMAS - 1);
    let program = lower_ok(&at_limit);
    program.validate().unwrap();
    assert_eq!(program.schemas.lists.len(), wings_abi::MAX_LIST_SCHEMAS);
    assert_eq!(program.schemas.lists[0], ValueType::Int);

    // Adding one more list schema (33 total, including `[int]`) fails lowering.
    let over_limit = build_source(wings_abi::MAX_LIST_SCHEMAS);
    let analysis = check(&over_limit);
    assert!(
        analysis.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        analysis.diagnostics
    );
    let err = lower(&analysis).unwrap_err();
    assert!(
        err.contains("list schema count exceeds 32"),
        "expected list schema capacity error, got: {err}"
    );
}

#[test]
fn empty_list_coerces_to_typed_lists_records_optionals_and_branches() {
    let program = lower_ok(
        r#"
        actor EmptyCoerce {
            struct Holder { ints: [int], names: [str], grid: [[int]] }
            state nums: [int] = []
            state words: [str] = []
            on make(flag: bool, n: int) -> int {
                let a: [int] = []
                let b: [str] = []
                let c: [[int]] = []
                let d: [[str]] = [[], ["hi"]]
                let opt: [str]? = []
                let h = Holder { ints: [], names: [], grid: [] }
                let branch_then = if flag { [] } else { ["x"] }
                let branch_else = if flag { ["y"] } else { [] }
                let matched = match n { 0 => [], _ => [1, 2] }
                let opt_len = if let xs = opt { xs.len() } else { 0 }
                a.len() + b.len() + c.len() + d.len() + h.ints.len() + h.names.len() + h.grid.len() + branch_then.len() + branch_else.len() + matched.len() + opt_len
            }
        }
        "#,
    );
    program.validate().unwrap();
    let schemas = program.schemas.as_ref();
    assert!(schemas.lists.contains(&ValueType::Int));
    assert!(schemas.lists.contains(&ValueType::StringRef));
    let int_list_idx = schemas
        .lists
        .iter()
        .position(|&ty| ty == ValueType::Int)
        .expect("missing [int] schema") as u16;
    let str_list_idx = schemas
        .lists
        .iter()
        .position(|&ty| ty == ValueType::StringRef)
        .expect("missing [str] schema") as u16;
    assert!(schemas.lists.contains(&ValueType::ListRef(int_list_idx)));
    assert!(schemas.lists.contains(&ValueType::ListRef(str_list_idx)));
}

#[test]
fn nested_lists_and_lists_of_records_with_lists_lower_with_unified_schemas() {
    let program = lower_ok(
        r#"
        actor Nested {
            struct Bucket { id: int, nums: [int], tags: [str] }
            state grid: [[int]] = [[1, 2], [3]]
            state words: [[str]] = [["a", "b"], []]
            state buckets: [Bucket] = []

            on eval(label: str) -> int {
                let b = Bucket { id: 1, nums: [4, 5], tags: [label] }
                buckets = [b, ..buckets]
                var total = 0
                for row in grid {
                    for v in row {
                        total += v
                    }
                }
                for group in words {
                    for s in group {
                        total += s.len()
                    }
                }
                for item in buckets {
                    for v in item.nums {
                        total += v
                    }
                    for tag in item.tags {
                        total += tag.len()
                    }
                }
                total
            }
        }
        "#,
    );
    program.validate().unwrap();
    let schemas = program.schemas.as_ref();
    let int_list = schemas
        .lists
        .iter()
        .position(|&ty| ty == ValueType::Int)
        .expect("missing [int] schema") as u16;
    let str_list = schemas
        .lists
        .iter()
        .position(|&ty| ty == ValueType::StringRef)
        .expect("missing [str] schema") as u16;
    let bucket_rec = schemas
        .records
        .iter()
        .position(|rec| rec.name == "Bucket")
        .expect("missing Bucket record schema") as u16;
    assert!(schemas.lists.contains(&ValueType::ListRef(int_list)));
    assert!(schemas.lists.contains(&ValueType::ListRef(str_list)));
    assert!(schemas.lists.contains(&ValueType::RecordRef(bucket_rec)));

    let eval = &handler(&program, "eval").function;
    assert!(count(eval, |op| matches!(op, Operation::PrependInt(..))) >= 2);
    assert!(count(eval, |op| matches!(op, Operation::PrependRef(..))) >= 2);
    assert!(count(eval, |op| matches!(op, Operation::ListCursor(..))) > 0);
    assert!(count(eval, |op| matches!(op, Operation::HeadRef(..))) > 0);
}

// ---------------------------------------------------------------- structs

#[test]
fn positional_struct_construction_lowers_to_record_new_in_argument_order() {
    let program = lower_ok(
        r#"
        actor P {
            struct Pair { first: int, second: int }
            state n = 0
            on t(a: int, b: int) -> int {
                let pair = Pair(a, b)
                pair.first + pair.second
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let news = positions(function, |op| matches!(op, Operation::RecordNew { .. }));
    assert_eq!(news.len(), 1);
    let Operation::RecordNew { schema, arguments } = op_at(function, news[0]) else {
        unreachable!()
    };
    assert_eq!(arguments.len(), 2);
    assert_eq!(program.schemas.records[usize::from(*schema)].name, "Pair");
    assert_eq!(
        program.schemas.records[usize::from(*schema)].fields,
        vec![
            ("first".to_string(), ValueType::Int),
            ("second".to_string(), ValueType::Int),
        ]
    );
}

#[test]
fn named_struct_literal_orders_arguments_by_schema_not_source_order() {
    let program = lower_ok(
        r#"
        actor P {
            struct Pair { first: int, second: int }
            state n = 0
            on t(a: int, b: int) -> int {
                let pair = Pair { second: b, first: a }
                pair.first * 100 + pair.second
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let news = positions(function, |op| matches!(op, Operation::RecordNew { .. }));
    assert_eq!(news.len(), 1);
    let Operation::RecordNew { arguments, .. } = op_at(function, news[0]) else {
        unreachable!()
    };
    // Both arguments must be the parameter registers; the first must be the
    // register of `a` even though `second` was written first in the source.
    let param_a = positions(function, |op| matches!(op, Operation::Argument(0)))[0];
    let param_b = positions(function, |op| matches!(op, Operation::Argument(1)))[0];
    assert_eq!(
        arguments[0], param_a,
        "schema field 'first' must bind parameter a"
    );
    assert_eq!(
        arguments[1], param_b,
        "schema field 'second' must bind parameter b"
    );
}

#[test]
fn functional_update_copies_missing_fields_from_the_base_record() {
    let program = lower_ok(
        r#"
        actor P {
            struct Pair { first: int, second: int }
            state n = 0
            on t(a: int) -> int {
                let base = Pair(1, 2)
                let updated = Pair { first: a, ..base }
                updated.first + updated.second
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let news = positions(function, |op| matches!(op, Operation::RecordNew { .. }));
    assert_eq!(news.len(), 2);
    let Operation::RecordNew {
        schema: update_schema,
        arguments,
    } = op_at(function, news[1])
    else {
        unreachable!()
    };
    assert_eq!(
        program.schemas.records[usize::from(*update_schema)].name,
        "Pair"
    );
    assert_eq!(arguments.len(), 2);
    // The second argument of the update is a field read from the base record.
    let Operation::RecordField { value, field } = op_at(function, arguments[1]) else {
        unreachable!()
    };
    assert_eq!(*field, 1);
    assert_eq!(*value, news[0]);
}

#[test]
fn nested_field_access_lowers_to_chained_record_field_reads() {
    let program = lower_ok(
        r#"
        actor P {
            struct Inner { x: int }
            struct Outer { inner: Inner }
            state n = 0
            on t(v: int) -> int {
                let o = Outer { inner: Inner { x: v } }
                o.inner.x
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let fields = positions(function, |op| matches!(op, Operation::RecordField { .. }));
    assert_eq!(fields.len(), 2);
    let Operation::RecordField {
        value: outer,
        field: inner_idx,
    } = op_at(function, fields[0])
    else {
        unreachable!()
    };
    assert!(matches!(
        op_at(function, *outer),
        Operation::RecordNew { .. }
    ));
    assert_eq!(*inner_idx, 0);
    let Operation::RecordField {
        value: middle,
        field: x_idx,
    } = op_at(function, fields[1])
    else {
        unreachable!()
    };
    assert_eq!(*middle, fields[0]);
    assert_eq!(*x_idx, 0);
}

#[test]
fn deep_field_assignment_rebuilds_one_record_per_nesting_level() {
    let program = lower_ok(
        r#"
        actor P {
            struct Inner { x: int }
            struct Outer { inner: Inner }
            state data = Outer { inner: Inner { x: 0 } }
            on t(v: int) {
                data.inner.x = v
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    // One rebuild for Inner and one for Outer.
    let news = positions(function, |op| matches!(op, Operation::RecordNew { .. }));
    assert_eq!(news.len(), 2);
    let schemas: Vec<String> = news
        .iter()
        .map(|index| match op_at(function, *index) {
            Operation::RecordNew { schema, .. } => {
                program.schemas.records[usize::from(*schema)].name.clone()
            }
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(schemas, vec!["Inner".to_string(), "Outer".to_string()]);
    // The final state must be the outermost rebuild, not the raw incoming state.
    assert_eq!(function.state, news[1]);
}

#[test]
fn wildcard_parameters_lower_to_unique_positional_names() {
    let program = lower_ok(
        r#"
        actor P {
            on m(_: int, _: bool) {}
        }
        "#,
    );
    let names: Vec<&str> = handler(&program, "m")
        .parameters
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(names, ["$arg_0", "$arg_1"]);
}

#[test]
fn assignment_evaluates_rhs_before_rereading_the_base_binding() {
    let program = lower_ok(
        r#"
        actor P {
            struct Pair { x: int, y: int }
            state data = Pair { x: 0, y: 0 }
            on t {
                data.x = if true { data.y = 5; 1 } else { 2 }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let state_reg = positions(function, |op| matches!(op, Operation::State))[0];
    // The outermost rebuild belongs to `data.x = ...`; its untouched `y`
    // field must be read from the binding produced by the right-hand side
    // (which assigned `data.y`), not the pre-evaluation state snapshot.
    let news = positions(function, |op| matches!(op, Operation::RecordNew { .. }));
    let outer_new = *news.last().expect("outer rebuild missing");
    let Operation::RecordNew { arguments, .. } = op_at(function, outer_new) else {
        panic!("expected record rebuild");
    };
    let Operation::RecordField { value, .. } = op_at(function, arguments[1]) else {
        panic!("expected field read for the untouched field");
    };
    assert_ne!(
        *value, state_reg,
        "untouched field read must use the post-rhs binding"
    );
}

#[test]
fn compound_assignment_on_a_nested_field_reads_the_old_value() {
    let program = lower_ok(
        r#"
        actor P {
            struct Inner { x: int }
            struct Outer { inner: Inner }
            state data = Outer { inner: Inner { x: 0 } }
            on t(v: int) {
                data.inner.x += v
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Binary(Operator::Add, _, _)
        )),
        1
    );
    assert!(count(function, |op| matches!(op, Operation::RecordNew { .. })) >= 2);
}
