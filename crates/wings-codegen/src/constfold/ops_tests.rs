use wings_abi::ValueType;
use wings_ir::{Function, Instruction, Operation};
use wings_stdlib::Runtime;

use super::fold_constants;

fn inst(ty: ValueType, operation: Operation) -> Instruction {
    Instruction {
        ty,
        operation,
        source: None,
    }
}

fn int(operation: Operation) -> Instruction {
    inst(ValueType::Int, operation)
}

#[test]
fn folds_string_conversions_slices_and_byte_bridges() {
    use wings_abi::ValueType::{Bool, BytesRef, Float, StringRef};
    let mut function = Function {
        instructions: vec![
            inst(StringRef, Operation::StringLiteral("hé😀".into())),
            int(Operation::Constant(1)),
            int(Operation::Constant(2)),
            inst(StringRef, Operation::StringSlice([0, 1, 2])),
            inst(StringRef, Operation::StringLiteral("!".into())),
            inst(StringRef, Operation::ConcatStrings(3, 4)),
            int(Operation::StringLen(5)),
            inst(BytesRef, Operation::StringBytes(5)),
            inst(StringRef, Operation::StringFromBytes(7)),
            int(Operation::Constant(42)),
            inst(StringRef, Operation::IntToString(9)),
            inst(Bool, Operation::Constant(1)),
            inst(StringRef, Operation::BoolToString(11)),
            inst(Float, Operation::Constant(1.5f64.to_bits() as i64)),
            inst(StringRef, Operation::FloatToString(13)),
            int(Operation::Constant(0)),
            int(Operation::Constant(10)),
            inst(StringRef, Operation::StringSlice([0, 15, 16])),
            inst(BytesRef, Operation::BytesLiteral(vec![0xff])),
            inst(StringRef, Operation::StringFromBytes(18)),
        ],
        state: 0,
        reply: 0,
    };
    fold_constants(&mut function);
    assert!(
        matches!(&function.instructions[3].operation, Operation::StringLiteral(text) if text == "é😀")
    );
    assert!(
        matches!(&function.instructions[5].operation, Operation::StringLiteral(text) if text == "é😀!")
    );
    assert!(matches!(
        function.instructions[6].operation,
        Operation::Constant(3)
    ));
    assert!(
        matches!(&function.instructions[7].operation, Operation::BytesLiteral(bytes) if bytes == "é😀!".as_bytes())
    );
    assert!(
        matches!(&function.instructions[8].operation, Operation::StringLiteral(text) if text == "é😀!")
    );
    assert!(
        matches!(&function.instructions[10].operation, Operation::StringLiteral(text) if text == "42")
    );
    assert!(
        matches!(&function.instructions[12].operation, Operation::StringLiteral(text) if text == "true")
    );
    assert!(
        matches!(&function.instructions[14].operation, Operation::StringLiteral(text) if text == "1.5")
    );
    // Out-of-bounds slices and invalid UTF-8 keep their runtime faults.
    assert!(matches!(
        function.instructions[17].operation,
        Operation::StringSlice([0, 15, 16])
    ));
    assert!(matches!(
        function.instructions[19].operation,
        Operation::StringFromBytes(18)
    ));
}

#[test]
fn folds_bytes_buffers_and_big_endian_reads() {
    use wings_abi::ValueType::BytesRef;
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(10)),
            int(Operation::Constant(0xab)),
            inst(BytesRef, Operation::FillBytes(0, 1)),
            int(Operation::Constant(1)),
            int(Operation::Constant(0xcd)),
            inst(BytesRef, Operation::ReplaceByte([2, 3, 4])),
            int(Operation::Constant(2)),
            int(Operation::Constant(0x0102030405060708)),
            inst(BytesRef, Operation::ReplaceI64Be([5, 6, 7])),
            int(Operation::Constant(2)),
            int(Operation::ReadI64Be(8, 9)),
            int(Operation::Constant(0)),
            int(Operation::ByteAt(8, 11)),
            int(Operation::Constant(2)),
            int(Operation::Constant(4)),
            inst(BytesRef, Operation::BytesSlice([8, 13, 14])),
            inst(BytesRef, Operation::BytesLiteral(vec![0xff])),
            inst(BytesRef, Operation::ConcatBytes(15, 16)),
            int(Operation::BytesLen(17)),
            int(Operation::Constant(-1)),
            inst(BytesRef, Operation::BytesSlice([17, 19, 14])),
            int(Operation::Constant(3)),
            int(Operation::ReadI64Be(8, 21)),
        ],
        state: 0,
        reply: 0,
    };
    fold_constants(&mut function);
    assert!(
        matches!(&function.instructions[5].operation, Operation::BytesLiteral(bytes) if bytes[0] == 0xab && bytes[1] == 0xcd && bytes[2] == 0xab && bytes[3] == 0xab && bytes.len() == 10)
    );
    assert!(matches!(
        function.instructions[10].operation,
        Operation::Constant(0x0102030405060708)
    ));
    assert!(matches!(
        function.instructions[12].operation,
        Operation::Constant(0xab)
    ));
    assert!(
        matches!(&function.instructions[15].operation, Operation::BytesLiteral(bytes) if bytes == &[1, 2, 3, 4])
    );
    assert!(
        matches!(&function.instructions[17].operation, Operation::BytesLiteral(bytes) if bytes == &[1, 2, 3, 4, 0xff])
    );
    assert!(matches!(
        function.instructions[18].operation,
        Operation::Constant(5)
    ));
    assert!(matches!(
        function.instructions[20].operation,
        Operation::BytesSlice([17, 19, 14])
    ));
    assert!(matches!(
        function.instructions[22].operation,
        Operation::ReadI64Be(8, 21)
    ));
}

#[test]
fn folds_pure_stdlib_operations_and_leaves_faulting_calls_intact() {
    use wings_abi::ValueType::{Bool, BytesRef, Float, StringRef};
    let stdlib = |function: Runtime, arguments: Vec<usize>| Operation::Stdlib {
        function,
        arguments,
    };
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(-5)),
            int(Operation::Constant(3)),
            int(stdlib(Runtime::IntAbs, vec![0])),
            int(stdlib(Runtime::IntMin, vec![0, 1])),
            int(stdlib(Runtime::IntMax, vec![0, 1])),
            int(Operation::Constant(0)),
            int(Operation::Constant(10)),
            int(stdlib(Runtime::IntClamp, vec![0, 5, 6])),
            int(Operation::Constant(i64::MIN)),
            int(stdlib(Runtime::IntAbs, vec![8])),
            inst(Float, Operation::Constant((-2.5f64).to_bits() as i64)),
            inst(Float, Operation::Constant(1.5f64.to_bits() as i64)),
            inst(Float, stdlib(Runtime::FloatAbs, vec![10])),
            inst(Float, stdlib(Runtime::FloatMin, vec![10, 11])),
            inst(Float, stdlib(Runtime::FloatMax, vec![10, 11])),
            inst(Float, Operation::Constant(0.0f64.to_bits() as i64)),
            inst(Float, Operation::Constant(1.0f64.to_bits() as i64)),
            inst(Float, stdlib(Runtime::FloatClamp, vec![10, 15, 16])),
            inst(Float, Operation::Constant(f64::NAN.to_bits() as i64)),
            inst(Float, stdlib(Runtime::FloatAbs, vec![18])),
            inst(StringRef, Operation::StringLiteral("  HéLLo  ".into())),
            inst(StringRef, stdlib(Runtime::Trim, vec![20])),
            inst(StringRef, stdlib(Runtime::Lowercase, vec![21])),
            inst(StringRef, Operation::StringLiteral("ll".into())),
            inst(Bool, stdlib(Runtime::Contains, vec![22, 23])),
            inst(StringRef, Operation::StringLiteral("l".into())),
            inst(StringRef, Operation::StringLiteral("!".into())),
            inst(StringRef, stdlib(Runtime::Replace, vec![22, 25, 26])),
            inst(StringRef, Operation::StringLiteral(String::new())),
            inst(StringRef, stdlib(Runtime::Replace, vec![22, 28, 26])),
            inst(BytesRef, Operation::BytesLiteral(vec![0x0f, 0xff])),
            inst(StringRef, stdlib(Runtime::Hex, vec![30])),
            inst(StringRef, stdlib(Runtime::Base64, vec![30])),
            inst(StringRef, stdlib(Runtime::Url, vec![30])),
            inst(BytesRef, Operation::BytesLiteral(vec![0x0f])),
            inst(Bool, stdlib(Runtime::BytesStarts, vec![30, 34])),
            inst(BytesRef, Operation::BytesLiteral(vec![0xff])),
            inst(Bool, stdlib(Runtime::BytesEnds, vec![30, 36])),
            inst(Bool, stdlib(Runtime::BytesContains, vec![30, 36])),
            inst(BytesRef, Operation::BytesLiteral(vec![0xaa])),
            inst(Bool, stdlib(Runtime::BytesContains, vec![30, 39])),
        ],
        state: 0,
        reply: 0,
    };
    fold_constants(&mut function);
    let constants = [(2, 5), (3, -5), (4, 3), (7, 0)];
    for (index, expected) in constants {
        assert!(
            matches!(function.instructions[index].operation, Operation::Constant(value) if value == expected)
        );
    }
    // Integer overflow stays a runtime fault.
    assert!(matches!(
        function.instructions[9].operation,
        Operation::Stdlib {
            function: Runtime::IntAbs,
            ..
        }
    ));
    let floats = [(12, 2.5f64), (13, -2.5), (14, 1.5), (17, 0.0)];
    for (index, expected) in floats {
        assert!(matches!(
            function.instructions[index].operation,
            Operation::Constant(value) if value == expected.to_bits() as i64
        ));
    }
    // Non-finite float inputs stay runtime faults.
    assert!(matches!(
        function.instructions[19].operation,
        Operation::Stdlib {
            function: Runtime::FloatAbs,
            ..
        }
    ));
    assert!(
        matches!(&function.instructions[21].operation, Operation::StringLiteral(text) if text == "HéLLo")
    );
    assert!(
        matches!(&function.instructions[22].operation, Operation::StringLiteral(text) if text == "héllo")
    );
    assert!(matches!(
        function.instructions[24].operation,
        Operation::Constant(1)
    ));
    assert!(
        matches!(&function.instructions[27].operation, Operation::StringLiteral(text) if text == "hé!!o")
    );
    // Empty replacement patterns fault at runtime.
    assert!(matches!(
        function.instructions[29].operation,
        Operation::Stdlib {
            function: Runtime::Replace,
            ..
        }
    ));
    assert!(
        matches!(&function.instructions[31].operation, Operation::StringLiteral(text) if text == "0fff")
    );
    assert!(
        matches!(&function.instructions[32].operation, Operation::StringLiteral(text) if text == "D/8=")
    );
    assert!(
        matches!(&function.instructions[33].operation, Operation::StringLiteral(text) if text == "%0F%FF")
    );
    for index in [35, 37, 38] {
        assert!(matches!(
            function.instructions[index].operation,
            Operation::Constant(1)
        ));
    }
    assert!(matches!(
        function.instructions[40].operation,
        Operation::Constant(0)
    ));
}

#[test]
fn folds_float_integer_conversions_only_inside_the_representable_range() {
    use wings_abi::ValueType::Float;
    let mut function = Function {
        instructions: vec![
            inst(Float, Operation::Constant(1.9f64.to_bits() as i64)),
            int(Operation::FloatToInt(0)),
            inst(Float, Operation::Constant((-1.9f64).to_bits() as i64)),
            int(Operation::FloatToInt(2)),
            inst(
                Float,
                Operation::Constant((-9_223_372_036_854_775_808.0f64).to_bits() as i64),
            ),
            int(Operation::FloatToInt(4)),
            inst(
                Float,
                Operation::Constant(9_223_372_036_854_775_808.0f64.to_bits() as i64),
            ),
            int(Operation::FloatToInt(6)),
            inst(Float, Operation::Constant(f64::NAN.to_bits() as i64)),
            int(Operation::FloatToInt(8)),
            int(Operation::Constant(i64::MAX)),
            inst(Float, Operation::IntToFloat(10)),
        ],
        state: 0,
        reply: 0,
    };
    fold_constants(&mut function);
    assert!(matches!(
        function.instructions[1].operation,
        Operation::Constant(1)
    ));
    assert!(matches!(
        function.instructions[3].operation,
        Operation::Constant(-1)
    ));
    assert!(
        matches!(function.instructions[5].operation, Operation::Constant(value) if value == i64::MIN)
    );
    assert!(matches!(
        function.instructions[7].operation,
        Operation::FloatToInt(6)
    ));
    assert!(matches!(
        function.instructions[9].operation,
        Operation::FloatToInt(8)
    ));
    assert!(matches!(
        function.instructions[11].operation,
        Operation::Constant(value) if value == (i64::MAX as f64).to_bits() as i64
    ));
}

#[test]
fn does_not_fold_numeric_stdlib_calls_with_dynamic_operands() {
    use wings_abi::ValueType::Float;
    let stdlib = |function: Runtime, arguments: Vec<usize>| Operation::Stdlib {
        function,
        arguments,
    };
    let mut function = Function {
        instructions: vec![
            int(Operation::Argument(0)),                   // 0: dynamic int
            int(Operation::Constant(5)),                   // 1
            int(Operation::Constant(1)),                   // 2
            int(Operation::Constant(9)),                   // 3
            int(stdlib(Runtime::IntMin, vec![1, 0])),      // 4: dynamic arg1
            int(stdlib(Runtime::IntMin, vec![0, 1])),      // 5: dynamic recv
            int(stdlib(Runtime::IntMax, vec![1, 0])),      // 6: dynamic arg1
            int(stdlib(Runtime::IntClamp, vec![1, 0, 3])), // 7: dynamic low
            int(stdlib(Runtime::IntClamp, vec![1, 2, 0])), // 8: dynamic high
            int(stdlib(Runtime::IntClamp, vec![0, 2, 3])), // 9: dynamic recv
            int(stdlib(Runtime::IntClamp, vec![1, 3, 2])), // 10: reversed bounds
            inst(Float, Operation::Argument(1)),           // 11: dynamic float
            inst(Float, Operation::Constant(5.0f64.to_bits() as i64)), // 12
            inst(Float, Operation::Constant(1.0f64.to_bits() as i64)), // 13
            inst(Float, Operation::Constant(9.0f64.to_bits() as i64)), // 14
            inst(Float, stdlib(Runtime::FloatMin, vec![12, 11])), // 15
            inst(Float, stdlib(Runtime::FloatMax, vec![11, 12])), // 16
            inst(Float, stdlib(Runtime::FloatClamp, vec![12, 11, 14])), // 17
            inst(Float, stdlib(Runtime::FloatClamp, vec![12, 13, 11])), // 18
            inst(Float, stdlib(Runtime::FloatClamp, vec![11, 13, 14])), // 19
            inst(Float, stdlib(Runtime::FloatClamp, vec![12, 14, 13])), // 20: reversed bounds
            inst(Float, Operation::Constant((-0.0f64).to_bits() as i64)), // 21: -0.0
            inst(Float, Operation::Constant(0.0f64.to_bits() as i64)), // 22: +0.0
            inst(Float, stdlib(Runtime::FloatMin, vec![21, 22])), // 23: -0.0
            inst(Float, stdlib(Runtime::FloatMax, vec![21, 22])), // 24: -0.0
            inst(Float, stdlib(Runtime::FloatMin, vec![22, 21])), // 25: +0.0
        ],
        state: 0,
        reply: 0,
    };
    fold_constants(&mut function);
    for index in [4, 5, 6, 7, 8, 9, 10, 15, 16, 17, 18, 19, 20] {
        assert!(
            matches!(
                function.instructions[index].operation,
                Operation::Stdlib { .. }
            ),
            "instruction {index} should not fold: {:?}",
            function.instructions[index].operation
        );
    }
    assert!(matches!(
        function.instructions[23].operation,
        Operation::Constant(bits) if bits == (-0.0f64).to_bits() as i64
    ));
    assert!(matches!(
        function.instructions[24].operation,
        Operation::Constant(bits) if bits == (-0.0f64).to_bits() as i64
    ));
    assert!(matches!(
        function.instructions[25].operation,
        Operation::Constant(bits) if bits == 0.0f64.to_bits() as i64
    ));
}

#[test]
fn folds_lowercase_per_scalar_and_preserves_overflow() {
    use wings_abi::ValueType::StringRef;
    let stdlib = |function: Runtime, arguments: Vec<usize>| Operation::Stdlib {
        function,
        arguments,
    };
    let mut function = Function {
        instructions: vec![
            inst(StringRef, Operation::StringLiteral("ΟΣ".into())),
            inst(StringRef, stdlib(Runtime::Lowercase, vec![0])),
            inst(StringRef, Operation::StringLiteral("İ".into())),
            inst(StringRef, stdlib(Runtime::Lowercase, vec![2])),
            inst(StringRef, Operation::StringLiteral("İ".repeat(32768))),
            inst(StringRef, stdlib(Runtime::Lowercase, vec![4])),
        ],
        state: 0,
        reply: 0,
    };
    fold_constants(&mut function);
    assert!(
        matches!(&function.instructions[1].operation, Operation::StringLiteral(text) if text == "οσ")
    );
    assert!(
        matches!(&function.instructions[3].operation, Operation::StringLiteral(text) if text == "i\u{307}")
    );
    assert!(matches!(
        function.instructions[5].operation,
        Operation::Stdlib {
            function: Runtime::Lowercase,
            ..
        }
    ));
}
