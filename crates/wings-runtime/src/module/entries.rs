use crate::module::image::LoadedCodeImage;
use wings_artifact::Handler;

const MANAGED_ENTRY_MIN_BYTES: usize = 4;
const HANDLER_FLAG_COMPLETION: u8 = 1 << 0;
const HANDLER_FLAG_ALL_PLAIN_INT: u8 = 1 << 1;
const HANDLER_FLAG_FAST_SCALAR: u8 = 1 << 2;
const HANDLER_FLAG_SUPPORTED_REPLY: u8 = 1 << 3;
const HANDLER_FLAG_DOWN: u8 = 1 << 4;
const HANDLER_FLAG_SUPERVISOR: u8 = 1 << 5;

#[derive(Clone, Copy)]
pub(crate) struct HandlerFastMeta {
    pub param_count: u8,
    pub flags: u8,
    pub reply: Option<wings_abi::ValueType>,
}

impl HandlerFastMeta {
    pub(crate) fn from_schema(handler: &Handler) -> Self {
        let mut flags = 0u8;
        if handler.is_completion() {
            flags |= HANDLER_FLAG_COMPLETION;
        }
        if handler.is_down() {
            flags |= HANDLER_FLAG_DOWN;
        }
        if handler.kind == wings_abi::HandlerKind::Supervisor {
            flags |= HANDLER_FLAG_SUPERVISOR;
        }
        if handler.parameters.len() <= crate::message_values::MAX_ARGUMENTS
            && handler
                .parameters
                .iter()
                .all(|(_, ty)| *ty == wings_abi::ValueType::Int)
        {
            flags |= HANDLER_FLAG_ALL_PLAIN_INT;
        }
        if !matches!(
            handler.reply,
            Some(
                wings_abi::ValueType::ListRef
                    | wings_abi::ValueType::TypedListRef(_)
                    | wings_abi::ValueType::MapRef(_)
                    | wings_abi::ValueType::BytesRef
                    | wings_abi::ValueType::StringRef
                    | wings_abi::ValueType::RecordRef(_)
                    | wings_abi::ValueType::JsonRef
            )
        ) {
            flags |= HANDLER_FLAG_FAST_SCALAR;
        }
        if handler
            .reply
            .is_some_and(wings_abi::ValueType::is_supported_reply)
        {
            flags |= HANDLER_FLAG_SUPPORTED_REPLY;
        }
        Self {
            param_count: handler.parameters.len().min(usize::from(u8::MAX)) as u8,
            flags,
            reply: handler.reply,
        }
    }

    #[inline]
    pub(crate) fn is_completion(self) -> bool {
        (self.flags & HANDLER_FLAG_COMPLETION) != 0
    }

    #[inline]
    pub(crate) fn is_system(self) -> bool {
        (self.flags & (HANDLER_FLAG_COMPLETION | HANDLER_FLAG_DOWN | HANDLER_FLAG_SUPERVISOR)) != 0
    }

    #[inline]
    pub(crate) fn all_plain_int(self) -> bool {
        (self.flags & HANDLER_FLAG_ALL_PLAIN_INT) != 0
    }

    #[inline]
    pub(crate) fn fast_scalar(self) -> bool {
        (self.flags & HANDLER_FLAG_FAST_SCALAR) != 0
    }

    #[inline]
    pub(crate) fn has_supported_reply(self) -> bool {
        (self.flags & HANDLER_FLAG_SUPPORTED_REPLY) != 0
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct DirectHandlerMeta {
    pub base_steps: u64,
    pub flags: u64,
}

impl DirectHandlerMeta {
    #[inline]
    pub(crate) fn uses_inline_effects(self) -> bool {
        (self.flags & (1u64 << 33)) != 0
    }

    pub(crate) fn max_steps(self, heap: Option<&crate::aot_heap::AotHeap>) -> Option<u64> {
        if self.base_steps == 0 {
            return None;
        }
        let uses_heap = (self.flags & 1) != 0;
        if !uses_heap {
            return Some(self.base_steps);
        }
        let heap = heap?;
        let stats = heap.stats();
        let chunk_scan = (stats.capacity.div_ceil(16) as u64).max(1);
        let map_gc_chunks = heap.charge_breakdown().map_charged_bytes.div_ceil(256);
        let gc_steps = 3 * chunk_scan + (stats.capacity as u64) + map_gc_chunks + 2;
        let state_byte_copies = (self.flags >> 1) & 0xFFFF;
        let record_allocs = (self.flags >> 17) & 0xFFFF;
        let copy_steps = if state_byte_copies != 0 {
            let state_len = heap.committed_bytes_len()?;
            let per_copy = (state_len.div_ceil(256) as u64).max(1) + 2 * chunk_scan + gc_steps;
            state_byte_copies.checked_mul(per_copy)?
        } else {
            0
        };
        let alloc_steps = record_allocs.checked_mul(2 * chunk_scan + gc_steps)?;
        self.base_steps
            .checked_add(copy_steps)?
            .checked_add(alloc_steps)
    }
}

pub(super) fn required_entry_symbol(
    image: &LoadedCodeImage,
    name: &str,
    kind: &str,
) -> Result<*const u8, String> {
    let ptr = image
        .symbol(name)
        .ok_or_else(|| format!("missing {kind} symbol: {name}"))?;
    let available = image
        .symbol_available(name)
        .ok_or_else(|| format!("entry symbol has no mapped section: {name}"))?;
    if available < MANAGED_ENTRY_MIN_BYTES {
        return Err(format!("entry symbol lies outside its section: {name}"));
    }
    Ok(ptr)
}

pub(super) fn optional_entry_symbol(
    image: &LoadedCodeImage,
    name: &str,
) -> Result<Option<*const u8>, String> {
    let Some(ptr) = image.symbol(name) else {
        return Ok(None);
    };
    let available = image
        .symbol_available(name)
        .ok_or_else(|| format!("entry symbol has no mapped section: {name}"))?;
    if available < MANAGED_ENTRY_MIN_BYTES {
        return Err(format!("entry symbol lies outside its section: {name}"));
    }
    Ok(Some(ptr))
}
