mod bytes;
mod bytes_valid;
#[cfg(test)]
mod tests;
pub(crate) mod typed_list;
#[cfg(test)]
mod typed_list_tests;

pub(crate) use bytes::{BytePayload, SharedSegment};
pub use typed_list::TypedListReply;
pub(crate) use typed_list::{
    ScalarMapKind, SharedIntSlice, SharedScalarMap, TypedBuffer, TypedListEntry, TypedListPayload,
    TypedValue, TypedValueStats,
};
#[cfg(test)]
pub(crate) use typed_list::{TypedValidateError, VALIDATE_BATCH_NODES};

use wings_abi::{SchemaSet, ValueType};

pub(crate) const MAX_ARGUMENTS: usize = 64;
pub(crate) const MAX_LIST_ELEMENTS: usize = 64;
/// Default cross-actor typed-value node budget (keeps top-level scalar maps at 511 entries).
pub const DEFAULT_MESSAGE_NODES: usize = 1024;
/// Hard ceiling for configurable cross-actor typed-value node budgets.
pub const MAX_MESSAGE_NODES_LIMIT: usize = 262_144;
/// Default cross-actor message byte budget (64 KiB).
pub const DEFAULT_MESSAGE_BYTES: usize = 65_536;
/// Hard ceiling for configurable cross-actor message byte budgets (4 MiB).
pub const MAX_MESSAGE_BYTES_LIMIT: usize = 4 << 20;
#[cfg(test)]
pub(crate) const MAX_MESSAGE_BYTES: usize = DEFAULT_MESSAGE_BYTES;
pub(crate) const INLINE_MESSAGE_ARGUMENTS: usize = 4;

/// Configurable per-scheduler ceiling for cross-actor `tell`, `ask`, reply, and
/// `spawn` payloads. Defaults stay at 1,024 typed nodes and 64 KiB bytes;
/// hostcall and network-frame limits remain independently bounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageTransferBudget {
    pub max_nodes: usize,
    pub max_bytes: usize,
}

impl Default for MessageTransferBudget {
    fn default() -> Self {
        Self {
            max_nodes: DEFAULT_MESSAGE_NODES,
            max_bytes: DEFAULT_MESSAGE_BYTES,
        }
    }
}

impl MessageTransferBudget {
    pub fn new(max_nodes: usize, max_bytes: usize) -> Result<Self, &'static str> {
        Self {
            max_nodes,
            max_bytes,
        }
        .validate()
    }

    pub fn validate(self) -> Result<Self, &'static str> {
        if !(1..=MAX_MESSAGE_NODES_LIMIT).contains(&self.max_nodes) {
            return Err("message transfer max_nodes out of supported range");
        }
        if !(1..=MAX_MESSAGE_BYTES_LIMIT).contains(&self.max_bytes) {
            return Err("message transfer max_bytes out of supported range");
        }
        Ok(self)
    }
}

pub(crate) enum MessageArguments {
    Inline {
        values: [i64; INLINE_MESSAGE_ARGUMENTS],
        len: u8,
    },
    Overflow(Box<[i64]>),
}

impl MessageArguments {
    pub(crate) fn from_inline(arguments: &[i64]) -> Self {
        assert!(arguments.len() <= INLINE_MESSAGE_ARGUMENTS);
        let mut values = [0; INLINE_MESSAGE_ARGUMENTS];
        values[..arguments.len()].copy_from_slice(arguments);
        Self::Inline {
            values,
            len: arguments.len() as u8,
        }
    }

    pub(crate) fn try_from_slice(arguments: &[i64]) -> Result<Self, &'static str> {
        if arguments.len() > MAX_ARGUMENTS {
            return Err("message argument limit exceeded");
        }
        if arguments.len() <= INLINE_MESSAGE_ARGUMENTS {
            return Ok(Self::from_inline(arguments));
        }
        let mut overflow = Vec::new();
        overflow
            .try_reserve_exact(arguments.len())
            .map_err(|_| "message argument allocation failed")?;
        if overflow.capacity() != arguments.len() {
            return Err("allocator changed message argument capacity");
        }
        overflow.extend_from_slice(arguments);
        Ok(Self::Overflow(overflow.into_boxed_slice()))
    }

    pub(crate) fn overflow_bytes(argument_count: usize) -> u64 {
        if argument_count <= INLINE_MESSAGE_ARGUMENTS {
            0
        } else {
            argument_count.saturating_mul(std::mem::size_of::<i64>()) as u64
        }
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[i64] {
        match self {
            Self::Inline { values, len } => &values[..usize::from(*len)],
            Self::Overflow(overflow) => overflow,
        }
    }

    #[inline]
    pub(crate) fn as_mut_slice(&mut self) -> &mut [i64] {
        match self {
            Self::Inline { values, len } => &mut values[..usize::from(*len)],
            Self::Overflow(overflow) => overflow,
        }
    }
}

impl Default for MessageArguments {
    fn default() -> Self {
        Self::from_inline(&[])
    }
}

impl std::ops::Deref for MessageArguments {
    type Target = [i64];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

pub(crate) fn validate_scalar_arguments(
    parameters: &[(String, ValueType)],
    arguments: &[i64],
) -> Result<(), &'static str> {
    if arguments.len() != parameters.len() || arguments.len() > MAX_ARGUMENTS {
        return Err("handler argument count mismatch");
    }
    for (value, (_, ty)) in arguments.iter().zip(parameters) {
        if ty.is_reference() {
            return Err("reference payload mismatch");
        }
        if !ty.accepts(*value) {
            return Err("scalar argument mismatch");
        }
    }
    Ok(())
}

pub(crate) struct CompletionContext {
    pub(crate) arguments: MessageArguments,
    pub(crate) bytes: BytePayload,
}

pub(crate) fn validate_context_payload_with_limit(
    types: &[ValueType],
    arguments: &[i64],
    bytes: &BytePayload,
    max_bytes: usize,
) -> Result<(), &'static str> {
    if arguments.len() != types.len() || arguments.len() > MAX_ARGUMENTS {
        return Err("completion context argument count mismatch");
    }
    let mut expected_bytes = 0u64;
    let mut expected_strings = 0u64;
    for (index, (value, ty)) in arguments.iter().zip(types).enumerate() {
        match ty {
            ValueType::BytesRef => expected_bytes |= 1u64 << index,
            ValueType::StringRef | ValueType::JsonRef => {
                expected_bytes |= 1u64 << index;
                expected_strings |= 1u64 << index;
            }
            ValueType::Pid if *value >= 0 => {}
            ValueType::Int | ValueType::Bool if ty.accepts(*value) => {}
            _ => return Err("completion context argument mismatch"),
        }
    }
    if !bytes.valid_with_limit(arguments, expected_bytes, max_bytes)
        || bytes.string_mask != expected_strings
    {
        return Err("completion context reference payload mismatch");
    }
    Ok(())
}

pub(crate) fn validate_message_payload_with_schemas(
    parameters: &[(String, ValueType)],
    arguments: &[i64],
    system: bool,
    allow_pid: bool,
    lists: &ListPayload,
    bytes: &BytePayload,
    schemas: SchemaSet<'_>,
) -> Result<(), &'static str> {
    validate_message_payload_with_budget(
        parameters,
        arguments,
        system,
        allow_pid,
        lists,
        bytes,
        schemas,
        MessageTransferBudget::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn validate_message_payload_with_budget(
    parameters: &[(String, ValueType)],
    arguments: &[i64],
    system: bool,
    allow_pid: bool,
    lists: &ListPayload,
    bytes: &BytePayload,
    schemas: SchemaSet<'_>,
    budget: MessageTransferBudget,
) -> Result<(), &'static str> {
    if arguments.len() != parameters.len() || arguments.len() > MAX_ARGUMENTS {
        return Err("handler argument count mismatch");
    }
    let mut expected_list = 0u64;
    let mut expected_bytes = 0u64;
    let mut expected_strings = 0u64;
    for (index, (value, (_, ty))) in arguments.iter().zip(parameters).enumerate() {
        match ty {
            ValueType::ListRef(_) | ValueType::MapRef(_) => expected_list |= 1u64 << index,
            ValueType::BytesRef => expected_bytes |= 1u64 << index,
            ValueType::StringRef | ValueType::JsonRef => {
                expected_bytes |= 1u64 << index;
                expected_strings |= 1u64 << index;
            }
            ValueType::RequestId if system && *value > 0 => {}
            ValueType::Pid if allow_pid && *value >= 0 => {}
            _ if ty.accepts(*value) => {}
            _ => return Err("scalar argument mismatch"),
        }
    }
    if !lists.valid(arguments, expected_list)
        || !bytes.valid_with_limit(arguments, expected_bytes, budget.max_bytes)
        || bytes.string_mask != expected_strings
    {
        return Err("reference payload mismatch");
    }
    if expected_list != 0 {
        let mut nodes = 0usize;
        let mut total_bytes = 0usize;
        for (index, (value, (_, ty))) in arguments.iter().zip(parameters).enumerate() {
            if !ty.uses_list_payload() {
                continue;
            }
            if let Some(typed) = lists.typed.as_ref()
                && typed.contains_arg(index)
            {
                typed.validate_arg_against_budget(
                    index,
                    *ty,
                    schemas,
                    &mut nodes,
                    &mut total_bytes,
                    budget,
                )?;
            } else if ty.is_map() {
                return Err("reference payload mismatch");
            } else if let ValueType::ListRef(schema_idx) = *ty {
                let Some(elem_ty) = schemas.list_element(schema_idx) else {
                    return Err("invalid typed list schema");
                };
                let (start, length) = ListPayload::segment(*value);
                if length > 0 {
                    if elem_ty.is_reference() {
                        return Err("reference payload mismatch");
                    }
                    if matches!(elem_ty, ValueType::Int | ValueType::Float) {
                        continue;
                    }
                    let check_scalar = |v: i64| match elem_ty {
                        ValueType::Bool => matches!(v, 0 | 1),
                        ValueType::Unit => v == 0,
                        ValueType::Pid => v >= 0,
                        _ => false,
                    };
                    if let Some(shared) = lists
                        .shared_ints
                        .as_ref()
                        .filter(|s| usize::from(s.arg_index) == index)
                    {
                        for off in 0..shared.len as usize {
                            if !check_scalar(shared.value_at(off)) {
                                return Err("scalar argument mismatch");
                            }
                        }
                    } else {
                        for &v in &lists.values[start..start + length] {
                            if !check_scalar(v) {
                                return Err("scalar argument mismatch");
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) const INLINE_LIST_ELEMENTS: usize = 8;

#[derive(Clone)]
pub(crate) struct ListValues {
    inline: [i64; INLINE_LIST_ELEMENTS],
    overflow: Option<Vec<i64>>,
    pub(crate) len: usize,
}

impl ListValues {
    fn try_reserve(&mut self, additional: usize) -> Result<(), &'static str> {
        if self.len + additional > MAX_LIST_ELEMENTS {
            return Err("list element limit exceeded");
        }
        if let Some(overflow) = self.overflow.as_mut() {
            overflow
                .try_reserve(additional)
                .map_err(|_| "list element allocation failed")
        } else if self.len + additional <= INLINE_LIST_ELEMENTS {
            Ok(())
        } else {
            let mut overflow = Vec::new();
            let target = (self.len + additional)
                .next_power_of_two()
                .min(MAX_LIST_ELEMENTS);
            overflow
                .try_reserve_exact(target)
                .map_err(|_| "list element allocation failed")?;
            if overflow.capacity() != target {
                return Err("allocator changed list element capacity");
            }
            overflow.extend_from_slice(&self.inline[..self.len]);
            self.overflow = Some(overflow);
            Ok(())
        }
    }

    pub(crate) fn try_extend(&mut self, values: &[i64]) -> Result<(), &'static str> {
        self.try_reserve(values.len())?;
        if let Some(overflow) = self.overflow.as_mut() {
            overflow.extend_from_slice(values);
        } else {
            self.inline[self.len..self.len + values.len()].copy_from_slice(values);
        }
        self.len += values.len();
        Ok(())
    }

    pub(crate) fn as_slice(&self) -> &[i64] {
        match &self.overflow {
            Some(overflow) => overflow.as_slice(),
            None => &self.inline[..self.len],
        }
    }

    fn overflow_bytes(&self) -> u64 {
        if self.len > INLINE_LIST_ELEMENTS {
            self.len as u64 * std::mem::size_of::<i64>() as u64
        } else {
            0
        }
    }
}

impl Default for ListValues {
    fn default() -> Self {
        Self {
            inline: [0; INLINE_LIST_ELEMENTS],
            overflow: None,
            len: 0,
        }
    }
}

impl std::ops::Deref for ListValues {
    type Target = [i64];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

/// Zero-copy shared backing for a single contiguous scalar list (`[int]` /
/// `[float]` / `[bool]` / `[pid]`), stored as `Arc<[u8]>` (native-endian `i64`
/// lanes) so repeated fanout sends share the exact same `Arc` and receivers
/// import it in O(1) as a single `INT_SLICE_LAYOUT` slot.
#[derive(Clone)]
pub(crate) struct SharedIntList {
    pub(crate) data: crate::heap::SharedBytes,
    pub(crate) start: u32,
    pub(crate) len: u32,
    pub(crate) arg_index: u8,
}

impl SharedIntList {
    #[inline]
    pub(crate) fn value_at(&self, offset: usize) -> i64 {
        crate::heap::decode_int_slice_at(&self.data, self.start as usize + offset)
    }

    #[inline]
    pub(crate) fn bit(&self) -> u64 {
        1u64 << self.arg_index
    }
}

#[derive(Clone, Default)]
pub(crate) struct ListPayload {
    pub mask: u64,
    pub values: ListValues,
    pub shared_ints: Option<SharedIntList>,
    pub typed: Option<Box<TypedListPayload>>,
}

impl ListPayload {
    pub(crate) fn empty_ref() -> &'static Self {
        static EMPTY: ListPayload = ListPayload {
            mask: 0,
            values: ListValues {
                inline: [0; INLINE_LIST_ELEMENTS],
                overflow: None,
                len: 0,
            },
            shared_ints: None,
            typed: None,
        };
        &EMPTY
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.values.len + self.shared_ints.as_ref().map_or(0, |s| s.len as usize)
    }

    #[cfg(test)]
    pub(crate) fn to_vec(&self) -> Vec<i64> {
        if let Some(shared) = &self.shared_ints {
            let mut out = Vec::with_capacity(self.len());
            out.extend_from_slice(self.values.as_slice());
            for i in 0..shared.len as usize {
                out.push(shared.value_at(i));
            }
            out
        } else {
            self.values.as_slice().to_vec()
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.values.len == 0
            && self.shared_ints.is_none()
            && self.typed.as_ref().is_none_or(|t| t.is_empty())
    }

    pub(crate) fn check_receiver_admission(
        &self,
        receiver: &crate::ResourceAccount,
    ) -> Result<(), crate::RuntimeError> {
        if let Some(typed) = &self.typed {
            typed.check_receiver_admission(receiver)?;
        }
        Ok(())
    }

    pub(crate) fn is_single_shared_int_only(&self) -> bool {
        self.values.len == 0
            && self.typed.is_none()
            && self
                .shared_ints
                .as_ref()
                .is_some_and(|s| self.mask == s.bit())
    }

    pub(crate) fn overflow_bytes(&self) -> u64 {
        let shared = self.shared_ints.as_ref().map_or(0, |s| s.data.len() as u64);
        self.values.overflow_bytes().saturating_add(shared)
    }

    pub(crate) fn max_overflow_bytes() -> u64 {
        MAX_LIST_ELEMENTS as u64 * std::mem::size_of::<i64>() as u64
    }

    pub(crate) fn valid(&self, arguments: &[i64], expected_mask: u64) -> bool {
        if arguments.len() > 64
            || self.mask != expected_mask
            || self.len() > MAX_LIST_ELEMENTS
            || (arguments.len() < 64 && self.mask >> arguments.len() != 0)
        {
            return false;
        }
        let shared_bit = self.shared_ints.as_ref().map_or(0, SharedIntList::bit);
        if (shared_bit & !self.mask) != 0 {
            return false;
        }
        if let Some(shared) = &self.shared_ints {
            let total_elems = shared.data.len() / 8;
            let start = shared.start as usize;
            let len = shared.len as usize;
            if shared.data.len() % 8 != 0
                || len == 0
                || len > MAX_LIST_ELEMENTS
                || start.checked_add(len).is_none_or(|end| end > total_elems)
                || self.values.len.saturating_add(len) > MAX_LIST_ELEMENTS
            {
                return false;
            }
        }
        let typed_mask = self.typed.as_ref().map_or(0, |t| t.mask());
        if (typed_mask & !self.mask) != 0 || (typed_mask & shared_bit) != 0 {
            return false;
        }
        let mut cursor = 0;
        for (index, argument) in arguments.iter().enumerate() {
            let bit = 1u64 << index;
            if self.mask & bit != 0 {
                if typed_mask & bit != 0 {
                    continue;
                }
                if shared_bit & bit != 0 {
                    let shared = self.shared_ints.as_ref().unwrap();
                    if Self::segment(*argument) != (0, shared.len as usize) {
                        return false;
                    }
                    continue;
                }
                let (start, length) = Self::segment(*argument);
                if start != cursor || length > self.values.len - cursor {
                    return false;
                }
                cursor += length;
            }
        }
        cursor == self.values.len
    }

    pub(crate) fn segment(encoded: i64) -> (usize, usize) {
        (encoded as u32 as usize, ((encoded as u64) >> 32) as usize)
    }

    pub(crate) fn encode(start: usize, length: usize) -> i64 {
        ((length as u64) << 32 | start as u64) as i64
    }
}
