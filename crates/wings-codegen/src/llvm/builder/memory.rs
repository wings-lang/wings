use llvm_sys::LLVMAtomicOrdering;
use llvm_sys::core::*;
use llvm_sys::prelude::*;

use super::{FunctionBuilder, Value};
use crate::llvm::{GlobalValue, MemFlags, StackSlot, Type};

impl FunctionBuilder<'_> {
    pub fn load(&mut self, ty: Type, flags: MemFlags, address: Value, offset: i32) -> Value {
        let pointer = self.address_pointer(address, offset);
        // SAFETY: `self.builder`, `self.context`, and `pointer` belong to this live function.
        let load = unsafe {
            let load = LLVMBuildLoad2(self.builder, ty.llvm(self.context), pointer, c"".as_ptr());
            LLVMSetAlignment(load, ty.byte_width().min(8));
            if flags.is_invariant() {
                // LLVM's invariant contract applies for the whole allocation
                // lifetime, not just until the current call returns.
                let kind = LLVMGetMDKindIDInContext(
                    self.context,
                    c"invariant.load".as_ptr(),
                    c"invariant.load".count_bytes() as u32,
                );
                let metadata = LLVMMDNodeInContext2(self.context, std::ptr::null_mut(), 0);
                let node = LLVMMetadataAsValue(self.context, metadata);
                LLVMSetMetadata(load, kind, node);
            }
            load
        };
        Value::new(load, ty)
    }

    /// Loads a cross-thread control flag. Unlike a plain load, LLVM may not
    /// treat this as loop-invariant memory or hoist it out of a safepoint loop.
    pub fn load_atomic(&mut self, ty: Type, address: Value, offset: i32) -> Value {
        debug_assert_eq!(ty, Type::I32);
        let pointer = self.address_pointer(address, offset);
        // SAFETY: `self.builder`, `self.context`, and `pointer` belong to this live function.
        let load = unsafe {
            let load = LLVMBuildLoad2(self.builder, ty.llvm(self.context), pointer, c"".as_ptr());
            LLVMSetAlignment(load, 4);
            LLVMSetOrdering(load, LLVMAtomicOrdering::LLVMAtomicOrderingMonotonic);
            load
        };
        Value::new(load, ty)
    }

    /// Loads at a byte-granular address with no alignment guarantee. Required
    /// for `data_ptr + index` reads into `bytes` payloads, where the index is
    /// arbitrary: claiming natural alignment would be undefined behavior and
    /// lets the optimizer select aligned-only instructions.
    pub fn load_unaligned(&mut self, ty: Type, address: Value, offset: i32) -> Value {
        let pointer = self.address_pointer(address, offset);
        // SAFETY: `self.builder`, `self.context`, and `pointer` belong to this live function.
        let load = unsafe {
            let load = LLVMBuildLoad2(self.builder, ty.llvm(self.context), pointer, c"".as_ptr());
            LLVMSetAlignment(load, 1);
            load
        };
        Value::new(load, ty)
    }

    /// Loads a 64-bit threshold from a read-only table patched post-emission
    /// with PEI-final stack frame sizes. Marking the load `volatile` prevents
    /// O3 and SelectionDAG from folding the placeholder zero before patching
    /// while keeping the backing table in read-only data (`.rodata`/`__const`).
    pub fn load_volatile_u64(&mut self, global: GlobalValue, byte_offset: i32) -> Value {
        let pointer = self.gep_byte(global.0, byte_offset);
        // SAFETY: `pointer` points into the live read-only threshold global in `self.context`.
        let load = unsafe {
            let load = LLVMBuildLoad2(
                self.builder,
                Type::I64.llvm(self.context),
                pointer,
                c"".as_ptr(),
            );
            LLVMSetAlignment(load, 8);
            LLVMSetVolatile(load, 1);
            load
        };
        Value::new(load, Type::I64)
    }

    pub fn uload32(&mut self, flags: MemFlags, address: Value, offset: i32) -> Value {
        let loaded = self.load(Type::I32, flags, address, offset);
        self.uextend(Type::I64, loaded)
    }

    pub fn uload8(&mut self, ty: Type, flags: MemFlags, address: Value, offset: i32) -> Value {
        let byte = self.load(Type::I8, flags, address, offset);
        self.uextend(ty, byte)
    }

    pub fn store(&mut self, flags: MemFlags, value: Value, address: Value, offset: i32) {
        let _ = flags;
        let pointer = self.address_pointer(address, offset);
        // SAFETY: `self.builder`, `value.value`, and `pointer` belong to this live function.
        unsafe {
            let store = LLVMBuildStore(self.builder, value.value, pointer);
            LLVMSetAlignment(store, value.ty.byte_width().min(8));
        }
    }

    pub fn stack_addr(&mut self, ty: Type, slot: StackSlot, offset: i32) -> Value {
        debug_assert_eq!(ty, Type::I64);
        let base = self.slots[slot.index];
        let pointer = self.gep_byte(base, offset);
        // SAFETY: `pointer` is a live stack-slot pointer in `self.context`.
        let result = unsafe {
            LLVMBuildPtrToInt(self.builder, pointer, ty.llvm(self.context), c"".as_ptr())
        };
        self.known_pointers.insert(result, pointer);
        Value::new(result, ty)
    }

    pub fn global_value(&mut self, ty: Type, global: GlobalValue) -> Value {
        debug_assert_eq!(ty, Type::I64);
        // SAFETY: `global.0` is a live LLVM global constant in `self.context`.
        let result = unsafe { LLVMConstPtrToInt(global.0, ty.llvm(self.context)) };
        self.known_pointers.insert(result, global.0);
        Value::new(result, ty)
    }

    pub fn get_stack_pointer(&mut self, ty: Type) -> Value {
        debug_assert_eq!(ty, Type::I64);
        let name = c"llvm.stacksave.p0";
        // SAFETY: `self.context` is live; `llvm.stacksave.p0` takes 0 args and returns `ptr`.
        let function_type = unsafe {
            LLVMFunctionType(
                LLVMPointerTypeInContext(self.context, 0),
                std::ptr::null_mut(),
                0,
                0,
            )
        };
        let function = self.get_or_add_function(name, function_type);
        // SAFETY: `function` matches `function_type` and its `ptr` result converts to `i64`.
        let result = unsafe {
            let call = LLVMBuildCall2(
                self.builder,
                function_type,
                function,
                std::ptr::null_mut(),
                0,
                c"".as_ptr(),
            );
            LLVMBuildPtrToInt(self.builder, call, ty.llvm(self.context), c"".as_ptr())
        };
        Value::new(result, ty)
    }

    fn address_pointer(&mut self, address: Value, offset: i32) -> LLVMValueRef {
        debug_assert_eq!(address.ty, Type::I64);
        let base = if let Some(&pointer) = self.known_pointers.get(&address.value) {
            pointer
        } else {
            // SAFETY: `address.value` is an `i64` pointer value in `self.context`.
            unsafe {
                LLVMBuildIntToPtr(
                    self.builder,
                    address.value,
                    LLVMPointerTypeInContext(self.context, 0),
                    c"".as_ptr(),
                )
            }
        };
        self.gep_byte(base, offset)
    }

    pub(super) fn gep_byte(&mut self, base: LLVMValueRef, offset: i32) -> LLVMValueRef {
        if offset == 0 {
            return base;
        }
        // SAFETY: `base` is an opaque LLVM `ptr` and `offset` indexes it in bytes.
        unsafe {
            let index = LLVMConstInt(Type::I64.llvm(self.context), offset as u64, 1);
            let mut indices = [index];
            LLVMBuildGEP2(
                self.builder,
                Type::I8.llvm(self.context),
                base,
                indices.as_mut_ptr(),
                1,
                c"".as_ptr(),
            )
        }
    }
}
