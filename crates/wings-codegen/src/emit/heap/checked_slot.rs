use super::emit_inline_slot_checked;
use crate::*;

/// Block-local / lexically-dominated cache of validated `RecordHeap::Slot`
/// pointers (`(ir_reg, expected_layout) -> slot_ptr_or_null`).
///
/// Cleared at every safepoint, heap allocation, call, loop boundary, or
/// potentially growing/mutating operation so cached pointers never cross a GC
/// or slot-table reallocation. A null `slot_ptr` means the earlier check took
/// the slow path, so subsequent reads skip the inline check and branch straight
/// to their own slow fallback without dereferencing an unchecked slot.
#[derive(Default)]
pub(crate) struct CheckedSlotCache {
    entries: Vec<(usize, u16, Value)>,
    scopes: Vec<usize>,
}

impl CheckedSlotCache {
    #[inline]
    pub(crate) fn lookup(&self, reg: usize, layout: u16) -> Option<Value> {
        self.entries
            .iter()
            .rev()
            .find(|&&(r, l, _)| r == reg && l == layout)
            .map(|&(_, _, ptr)| ptr)
    }

    #[inline]
    pub(crate) fn insert(&mut self, reg: usize, layout: u16, slot_ptr: Value) {
        self.entries.push((reg, layout, slot_ptr));
    }

    #[inline]
    pub(crate) fn push_scope(&mut self) {
        self.scopes.push(self.entries.len());
    }

    #[inline]
    pub(crate) fn reset_scope(&mut self) {
        if let Some(&mark) = self.scopes.last() {
            self.entries.truncate(mark);
        } else {
            self.entries.clear();
        }
    }

    #[inline]
    pub(crate) fn pop_scope(&mut self) {
        if let Some(mark) = self.scopes.pop() {
            self.entries.truncate(mark);
        } else {
            self.entries.clear();
        }
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.scopes.fill(0);
    }

    /// Updates lexical scope or invalidates cached pointers for `operation`.
    #[inline]
    pub(crate) fn before_op(&mut self, operation: &Operation, is_json_plan: bool) {
        if is_json_plan {
            self.clear();
            return;
        }
        match operation {
            Operation::If(_) => self.push_scope(),
            Operation::Else(_) => self.reset_scope(),
            Operation::EndIf(_)
            | Operation::PhiValue(_)
            | Operation::Constant(_)
            | Operation::NullPid
            | Operation::NullRequestId
            | Operation::IntToRequestId(_)
            | Operation::State
            | Operation::Argument(_)
            | Operation::Negate(_)
            | Operation::Compare(_, _, _)
            | Operation::Binary(_, _, _)
            | Operation::IntToFloat(_)
            | Operation::FloatToInt(_)
            | Operation::RecordField { .. }
            | Operation::HeadInt(_)
            | Operation::TailInts(_)
            | Operation::HeadRef(_)
            | Operation::TailRefs(_)
            | Operation::MapLen(_)
            | Operation::BytesLen(_)
            | Operation::StringLen(_)
            | Operation::IsEmptyInts(_) => {}
            Operation::Stdlib { function, .. }
                if crate::emit::is_pure_scalar_stdlib(*function)
                    || *function == wings_stdlib::Runtime::ByteLen => {}
            _ => self.clear(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_inline_slot_read(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    reg: usize,
    reference: Value,
    expected_layout: u16,
    field_index: usize,
    checked_slots: &mut CheckedSlotCache,
    slow_fallback: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    debug_assert!(field_index < wings_abi::HEAP_SLOT_INLINE_FIELDS);
    let slow_block = builder.create_block();
    builder.set_cold_block(slow_block);
    let done_block = builder.create_block();
    builder.append_block_param(done_block, types::I64);

    if let Some(cached_ptr) = checked_slots.lookup(reg, expected_layout) {
        let fast_block = builder.create_block();
        let has_ptr = builder.ins().icmp_imm(IntCC::NotEqual, cached_ptr, 0);
        builder
            .ins()
            .brif(has_ptr, fast_block, &[], slow_block, &[]);

        builder.switch_to_block(fast_block);
        let field_val = builder.ins().load(
            types::I64,
            MemFlags::new(),
            cached_ptr,
            wings_abi::HEAP_SLOT_INLINE_OFFSET + (field_index * 8) as i32,
        );
        builder.ins().jump(done_block, &[field_val]);

        builder.switch_to_block(slow_block);
        let slow_val = slow_fallback(builder);
        builder.ins().jump(done_block, &[slow_val]);

        builder.switch_to_block(done_block);
        return builder.block_params(done_block)[0];
    }

    builder.append_block_param(done_block, pointer_type);
    let (slot_ptr, _) = emit_inline_slot_checked(
        builder,
        pointer_type,
        context,
        reference,
        slow_block,
        |builder, slot_layout| {
            builder
                .ins()
                .icmp_imm(IntCC::Equal, slot_layout, i64::from(expected_layout))
        },
    );
    let field_val = builder.ins().load(
        types::I64,
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_INLINE_OFFSET + (field_index * 8) as i32,
    );
    builder.ins().jump(done_block, &[field_val, slot_ptr]);

    builder.switch_to_block(slow_block);
    let slow_val = slow_fallback(builder);
    let null_ptr = builder.ins().iconst(pointer_type, 0);
    builder.ins().jump(done_block, &[slow_val, null_ptr]);

    builder.switch_to_block(done_block);
    let params = builder.block_params(done_block).to_vec();
    checked_slots.insert(reg, expected_layout, params[1]);
    params[0]
}

#[cfg(test)]
mod tests {
    use super::CheckedSlotCache;
    use crate::llvm::{Value, types};

    #[test]
    fn checked_slot_cache_respects_lexical_scopes_and_safepoint_clears() {
        let mut cache = CheckedSlotCache::default();
        let raw = |v: Option<Value>| v.map(|val| val.value as usize);
        let v1 = Value::new(std::ptr::without_provenance_mut(1), types::I64);
        let v2 = Value::new(std::ptr::without_provenance_mut(2), types::I64);
        let v3 = Value::new(std::ptr::without_provenance_mut(3), types::I64);
        cache.insert(10, 4, v1);
        assert_eq!(raw(cache.lookup(10, 4)), Some(1));
        assert_eq!(raw(cache.lookup(10, 5)), None);

        cache.push_scope();
        cache.insert(20, 4, v2);
        assert_eq!(raw(cache.lookup(10, 4)), Some(1));
        assert_eq!(raw(cache.lookup(20, 4)), Some(2));

        cache.reset_scope();
        assert_eq!(raw(cache.lookup(10, 4)), Some(1));
        assert_eq!(raw(cache.lookup(20, 4)), None);

        cache.insert(30, 4, v3);
        cache.pop_scope();
        assert_eq!(raw(cache.lookup(10, 4)), Some(1));
        assert_eq!(raw(cache.lookup(30, 4)), None);

        cache.push_scope();
        cache.clear();
        assert_eq!(raw(cache.lookup(10, 4)), None);
        cache.pop_scope();
        assert_eq!(raw(cache.lookup(10, 4)), None);
    }
}
