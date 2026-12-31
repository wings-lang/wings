use llvm_sys::core::*;
use llvm_sys::{LLVMIntPredicate, LLVMOpcode, LLVMRealPredicate};

use super::{FunctionBuilder, Value};
use crate::llvm::{FloatCC, IntCC, Type};

impl FunctionBuilder<'_> {
    pub fn iconst(&mut self, ty: Type, value: i64) -> Value {
        // SAFETY: `self.context` is live and `ty` maps to a valid integer LLVM type.
        Value::new(
            unsafe { LLVMConstInt(ty.llvm(self.context), value as u64, 1) },
            ty,
        )
    }

    pub fn iadd(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMAdd, left, right)
    }

    pub fn isub(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMSub, left, right)
    }

    pub fn band(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMAnd, left, right)
    }

    pub fn bor(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMOr, left, right)
    }

    pub fn bxor(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMXor, left, right)
    }

    pub fn bnot(&mut self, value: Value) -> Value {
        // SAFETY: `self.builder` is positioned and `value.value` is a valid integer LLVM value.
        let result = unsafe { LLVMBuildNot(self.builder, value.value, c"".as_ptr()) };
        Value::new(result, value.ty)
    }

    pub fn ishl(&mut self, left: Value, right: Value) -> Value {
        let right = self.coerce(right, left.ty);
        self.binary(LLVMOpcode::LLVMShl, left, right)
    }

    pub fn ushr(&mut self, left: Value, right: Value) -> Value {
        let right = self.coerce(right, left.ty);
        self.binary(LLVMOpcode::LLVMLShr, left, right)
    }

    pub fn sshr(&mut self, left: Value, right: Value) -> Value {
        let right = self.coerce(right, left.ty);
        self.binary(LLVMOpcode::LLVMAShr, left, right)
    }

    pub fn sdiv(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMSDiv, left, right)
    }

    pub fn srem(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMSRem, left, right)
    }

    pub fn iadd_imm(&mut self, value: Value, immediate: i64) -> Value {
        let constant = self.iconst(value.ty, immediate);
        let result = self.iadd(value, constant);
        if value.ty == Type::I64
            && let Some(&base_ptr) = self.known_pointers.get(&value.value)
            && let Ok(offset) = i32::try_from(immediate)
        {
            let derived = self.gep_byte(base_ptr, offset);
            self.known_pointers.insert(result.value, derived);
        }
        result
    }

    pub fn band_imm(&mut self, value: Value, immediate: i64) -> Value {
        let constant = self.iconst(value.ty, immediate);
        self.band(value, constant)
    }

    pub fn ishl_imm(&mut self, value: Value, immediate: i64) -> Value {
        let constant = self.iconst(value.ty, immediate);
        self.ishl(value, constant)
    }

    pub fn ushr_imm(&mut self, value: Value, immediate: i64) -> Value {
        let constant = self.iconst(value.ty, immediate);
        self.ushr(value, constant)
    }

    pub fn icmp(&mut self, condition: IntCC, left: Value, right: Value) -> Value {
        let predicate = predicate(condition);
        // SAFETY: `self.builder` is positioned; `left` and `right` are matching integer LLVM values.
        let result = unsafe {
            LLVMBuildICmp(
                self.builder,
                predicate,
                left.value,
                right.value,
                c"".as_ptr(),
            )
        };
        Value::new(result, Type::I1)
    }

    pub fn icmp_imm(&mut self, condition: IntCC, left: Value, immediate: i64) -> Value {
        let right = self.iconst(left.ty, immediate);
        self.icmp(condition, left, right)
    }

    pub fn fconst(&mut self, value: f64) -> Value {
        // SAFETY: `self.context` is live and `Type::F64` is IEEE-754 double.
        Value::new(
            unsafe { LLVMConstReal(Type::F64.llvm(self.context), value) },
            Type::F64,
        )
    }

    pub fn fadd(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMFAdd, left, right)
    }

    pub fn fsub(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMFSub, left, right)
    }

    pub fn fmul(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMFMul, left, right)
    }

    pub fn fdiv(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMFDiv, left, right)
    }

    pub fn fneg(&mut self, value: Value) -> Value {
        // SAFETY: `self.builder` is positioned and `value.value` is a live `double` value.
        let result = unsafe { LLVMBuildFNeg(self.builder, value.value, c"".as_ptr()) };
        Value::new(result, Type::F64)
    }

    pub fn fcmp(&mut self, condition: FloatCC, left: Value, right: Value) -> Value {
        let predicate = match condition {
            FloatCC::Equal => LLVMRealPredicate::LLVMRealOEQ,
            // IEEE-754 `!=` is true whenever either operand is NaN (`!(a == b)`).
            FloatCC::NotEqual => LLVMRealPredicate::LLVMRealUNE,
            FloatCC::LessThan => LLVMRealPredicate::LLVMRealOLT,
            FloatCC::LessThanOrEqual => LLVMRealPredicate::LLVMRealOLE,
            FloatCC::GreaterThan => LLVMRealPredicate::LLVMRealOGT,
            FloatCC::GreaterThanOrEqual => LLVMRealPredicate::LLVMRealOGE,
        };
        // SAFETY: `self.builder` is positioned; `left` and `right` are live `double` values.
        let result = unsafe {
            LLVMBuildFCmp(
                self.builder,
                predicate,
                left.value,
                right.value,
                c"".as_ptr(),
            )
        };
        Value::new(result, Type::I1)
    }

    /// Reinterprets the bits of a same-width value (i64 <-> f64) without any
    /// numeric conversion.
    pub fn bitcast(&mut self, ty: Type, value: Value) -> Value {
        assert_eq!(value.ty.bits(), ty.bits());
        // SAFETY: `value.ty` and `ty` have identical bit widths in `self.context`.
        let result = unsafe {
            LLVMBuildBitCast(
                self.builder,
                value.value,
                ty.llvm(self.context),
                c"".as_ptr(),
            )
        };
        Value::new(result, ty)
    }

    /// Truncating float-to-signed-int conversion; the caller must guard NaN,
    /// infinities and out-of-range inputs because the raw instruction is
    /// undefined for them.
    pub fn fptosi(&mut self, value: Value) -> Value {
        // SAFETY: `self.builder` is positioned and `value.value` is a live `double` value.
        let result = unsafe {
            LLVMBuildFPToSI(
                self.builder,
                value.value,
                Type::I64.llvm(self.context),
                c"".as_ptr(),
            )
        };
        Value::new(result, Type::I64)
    }

    pub fn sitofp(&mut self, value: Value) -> Value {
        // SAFETY: `self.builder` is positioned and `value.value` is a live integer value.
        let result = unsafe {
            LLVMBuildSIToFP(
                self.builder,
                value.value,
                Type::F64.llvm(self.context),
                c"".as_ptr(),
            )
        };
        Value::new(result, Type::F64)
    }

    pub fn uextend(&mut self, ty: Type, value: Value) -> Value {
        if value.ty == ty {
            return value;
        }
        assert!(value.ty.bits() < ty.bits());
        // SAFETY: `value.ty` is strictly narrower than `ty` in `self.context`.
        let result = unsafe {
            LLVMBuildZExt(
                self.builder,
                value.value,
                ty.llvm(self.context),
                c"".as_ptr(),
            )
        };
        Value::new(result, ty)
    }

    pub fn ireduce(&mut self, ty: Type, value: Value) -> Value {
        if value.ty == ty {
            return value;
        }
        assert!(value.ty.bits() > ty.bits());
        // SAFETY: `value.ty` is strictly wider than `ty` in `self.context`.
        let result = unsafe {
            LLVMBuildTrunc(
                self.builder,
                value.value,
                ty.llvm(self.context),
                c"".as_ptr(),
            )
        };
        Value::new(result, ty)
    }

    pub fn select(&mut self, condition: Value, when_true: Value, when_false: Value) -> Value {
        assert_eq!(when_true.ty, when_false.ty, "select operand type mismatch");
        let condition = self.as_i1(condition);
        // SAFETY: `condition` is `i1` and `when_true`/`when_false` have identical LLVM types.
        let result = unsafe {
            LLVMBuildSelect(
                self.builder,
                condition.value,
                when_true.value,
                when_false.value,
                c"".as_ptr(),
            )
        };
        Value::new(result, when_true.ty)
    }

    pub fn umin(&mut self, left: Value, right: Value) -> Value {
        let less = self.icmp(IntCC::UnsignedLessThan, left, right);
        self.select(less, left, right)
    }

    pub fn sadd_overflow(&mut self, left: Value, right: Value) -> (Value, Value) {
        self.overflow("sadd", left, right)
    }

    pub fn ssub_overflow(&mut self, left: Value, right: Value) -> (Value, Value) {
        self.overflow("ssub", left, right)
    }

    pub fn smul_overflow(&mut self, left: Value, right: Value) -> (Value, Value) {
        self.overflow("smul", left, right)
    }

    pub fn cttz(&mut self, value: Value) -> Value {
        let bits = value.ty.bits();
        let name = format!("llvm.cttz.i{bits}");
        let name = std::ffi::CString::new(name).expect("intrinsic name");
        let parameter_types = [value.ty.llvm(self.context), Type::I1.llvm(self.context)];
        // SAFETY: `parameter_types` holds 2 live LLVM types in `self.context`.
        let function_type = unsafe {
            LLVMFunctionType(
                value.ty.llvm(self.context),
                parameter_types.as_ptr().cast_mut(),
                2,
                0,
            )
        };
        let function = self.get_or_add_function(&name, function_type);
        let zero_poison = self.iconst(Type::I1, 1);
        let mut arguments = [value.value, zero_poison.value];
        // SAFETY: `function` has signature `function_type` and `arguments` has length 2.
        let call = unsafe {
            LLVMBuildCall2(
                self.builder,
                function_type,
                function,
                arguments.as_mut_ptr(),
                2,
                c"".as_ptr(),
            )
        };
        Value::new(call, value.ty)
    }

    pub fn bswap(&mut self, value: Value) -> Value {
        let bits = value.ty.bits();
        let name = format!("llvm.bswap.i{bits}");
        let name = std::ffi::CString::new(name).expect("intrinsic name");
        let parameter_types = [value.ty.llvm(self.context)];
        // SAFETY: `parameter_types` holds 1 live LLVM type in `self.context`.
        let function_type = unsafe {
            LLVMFunctionType(
                value.ty.llvm(self.context),
                parameter_types.as_ptr().cast_mut(),
                1,
                0,
            )
        };
        let function = self.get_or_add_function(&name, function_type);
        let mut arguments = [value.value];
        // SAFETY: `function` has signature `function_type` and `arguments` has length 1.
        let call = unsafe {
            LLVMBuildCall2(
                self.builder,
                function_type,
                function,
                arguments.as_mut_ptr(),
                1,
                c"".as_ptr(),
            )
        };
        Value::new(call, value.ty)
    }

    pub fn trap(&mut self, _code: super::super::TrapCode) {
        // SAFETY: `self.builder` is positioned in a live basic block.
        unsafe { LLVMBuildUnreachable(self.builder) };
    }

    fn binary(&mut self, opcode: LLVMOpcode, left: Value, right: Value) -> Value {
        assert_eq!(left.ty, right.ty, "binary operation type mismatch");
        // SAFETY: `left` and `right` have identical LLVM types compatible with `opcode`.
        let result =
            unsafe { LLVMBuildBinOp(self.builder, opcode, left.value, right.value, c"".as_ptr()) };
        Value::new(result, left.ty)
    }

    fn overflow(&mut self, operation: &str, left: Value, right: Value) -> (Value, Value) {
        assert_eq!(left.ty, right.ty);
        let bits = left.ty.bits();
        let name = format!("llvm.{operation}.with.overflow.i{bits}");
        let name = std::ffi::CString::new(name).expect("intrinsic name");
        let parameter_types = [left.ty.llvm(self.context), right.ty.llvm(self.context)];
        let result_fields = [left.ty.llvm(self.context), Type::I1.llvm(self.context)];
        // SAFETY: `result_fields` and `parameter_types` hold 2 live LLVM types in `self.context`.
        let function_type = unsafe {
            let result_type =
                LLVMStructTypeInContext(self.context, result_fields.as_ptr().cast_mut(), 2, 0);
            LLVMFunctionType(result_type, parameter_types.as_ptr().cast_mut(), 2, 0)
        };
        let function = self.get_or_add_function(&name, function_type);
        let mut arguments = [left.value, right.value];
        // SAFETY: `function` returns `{T, i1}` matching `function_type` and 2-element `arguments`.
        let (value, overflow) = unsafe {
            let call = LLVMBuildCall2(
                self.builder,
                function_type,
                function,
                arguments.as_mut_ptr(),
                2,
                c"".as_ptr(),
            );
            (
                LLVMBuildExtractValue(self.builder, call, 0, c"".as_ptr()),
                LLVMBuildExtractValue(self.builder, call, 1, c"".as_ptr()),
            )
        };
        (Value::new(value, left.ty), Value::new(overflow, Type::I1))
    }
}

fn predicate(condition: IntCC) -> LLVMIntPredicate {
    match condition {
        IntCC::Equal => LLVMIntPredicate::LLVMIntEQ,
        IntCC::NotEqual => LLVMIntPredicate::LLVMIntNE,
        IntCC::SignedLessThan => LLVMIntPredicate::LLVMIntSLT,
        IntCC::SignedLessThanOrEqual => LLVMIntPredicate::LLVMIntSLE,
        IntCC::SignedGreaterThan => LLVMIntPredicate::LLVMIntSGT,
        IntCC::SignedGreaterThanOrEqual => LLVMIntPredicate::LLVMIntSGE,
        IntCC::UnsignedLessThan => LLVMIntPredicate::LLVMIntULT,
        IntCC::UnsignedLessThanOrEqual => LLVMIntPredicate::LLVMIntULE,
        IntCC::UnsignedGreaterThanOrEqual => LLVMIntPredicate::LLVMIntUGE,
    }
}
