use std::ffi::c_void;
use std::sync::atomic::AtomicU32;

use serde::{Deserialize, Serialize};

pub const SCALAR_ABI_VERSION: u32 = 50;
pub const CONTROL_CANCELLED: u32 = 1;
pub const CONTROL_YIELD_REQUESTED: u32 = 2;
pub const MAX_RECORD_FIELDS: usize = 16;
pub const MAX_RECORD_SCHEMAS: usize = 64;
pub const HEAP_SLOT_BYTES: u32 = 32;
pub const HEAP_SLOT_SHIFT: u32 = 5;
pub const HEAP_SLOT_INLINE_OFFSET: i32 = 0;
pub const HEAP_SLOT_INLINE_FIELDS: usize = 2;
pub const HEAP_SLOT_STRING_BYTE_LEN_OFFSET: i32 = 8;
pub const HEAP_SLOT_STRING_CHAR_LEN_OFFSET: i32 = 12;
pub const HEAP_SLOT_GENERATION_OFFSET: i32 = 24;

const _: () = assert!(cfg!(target_endian = "little"));
pub const HEAP_SLOT_LAYOUT_OFFSET: i32 = 28;
pub const HEAP_SLOT_OCCUPIED_OFFSET: i32 = 30;
pub const HEAP_SLOT_UNIQUE_OFFSET: i32 = 31;
pub const HEAP_LAYOUT_EMPTY_LIST: u16 = 0;
pub const HEAP_LAYOUT_CONS_LIST: u16 = 1;
pub const HEAP_LAYOUT_CONS_REF_LIST: u16 = 2;
pub const HEAP_LAYOUT_NAMED_BASE: u16 = 3;
pub const HEAP_LAYOUT_INT_SLICE: u16 = u16::MAX - 3;
pub const HEAP_LAYOUT_MAP: u16 = u16::MAX - 2;
pub const HEAP_LAYOUT_STRING: u16 = u16::MAX - 1;
pub const HEAP_LAYOUT_BYTES: u16 = u16::MAX;
pub const STATUS_OK: u32 = 0;
pub const STATUS_OVERFLOW: u32 = 1;
pub const STATUS_DIVISION_BY_ZERO: u32 = 2;
pub const STATUS_CANCELLED: u32 = 3;
pub const STATUS_BUDGET_EXHAUSTED: u32 = 4;
pub const STATUS_INVALID_CONTROL: u32 = 5;
pub const STATUS_STACK_EXHAUSTED: u32 = 6;
pub const STATUS_HEAP_EXHAUSTED: u32 = 7;
pub const STATUS_INVALID_ROOT: u32 = 8;
pub const STATUS_EMPTY_LIST: u32 = 9;
pub const STATUS_SEND_REJECTED: u32 = 10;
pub const STATUS_SPAWN_REJECTED: u32 = 11;
pub const STATUS_REQUEST_REJECTED: u32 = 12;
pub const STATUS_INVALID_BYTES: u32 = 13;
pub const STATUS_REPLY_REJECTED: u32 = 14;
pub const STATUS_INVALID_STRING: u32 = 15;
pub const STATUS_INVALID_STRING_INDEX: u32 = 16;
pub const STATUS_HOSTCALL_REJECTED: u32 = 17;
pub const STATUS_FAILED: u32 = 18;
pub const STATUS_TIMEOUT: u32 = 19;
pub const EFFECT_SEND_SELF: u32 = 0;
pub const EFFECT_SELF_PID: u32 = 1;
pub const EFFECT_SPAWN_SELF: u32 = 2;
pub const EFFECT_SEND: u32 = 3;
pub const EFFECT_REQUEST: u32 = 4;
pub const EFFECT_CANCEL_REQUEST: u32 = 5;
pub const EFFECT_SPAWN_ACTOR: u32 = 6;
pub const EFFECT_SEND_ACTOR: u32 = 7;
pub const EFFECT_REQUEST_ACTOR: u32 = 8;
pub const EFFECT_SEND_AFTER_SELF: u32 = 9;
pub const EFFECT_SEND_AFTER: u32 = 10;
pub const EFFECT_SEND_AFTER_ACTOR: u32 = 11;
pub const EFFECT_MONITOR: u32 = 12;
pub const EFFECT_HOSTCALL: u32 = 13;
pub const EFFECT_ASYNC_HOSTCALL: u32 = 14;
pub const EFFECT_SUPERVISE_SPAWN: u32 = 15;
pub const EFFECT_SUPERVISE_CHILD_PID: u32 = 16;
pub const EFFECT_STOP_SELF: u32 = 17;
pub const HEAP_COLLECT: u32 = 2;
pub const HEAP_EMPTY_INTS: u32 = 3;
pub const HEAP_PREPEND_INT: u32 = 4;
pub const HEAP_HEAD_INT: u32 = 5;
pub const HEAP_TAIL_INTS: u32 = 6;
pub const HEAP_IS_EMPTY_INTS: u32 = 7;
pub const HEAP_FILL_BYTES: u32 = 8;
pub const HEAP_BYTES_LEN: u32 = 9;
pub const HEAP_BYTE_AT: u32 = 10;
pub const HEAP_REPLACE_BYTE: u32 = 11;
pub const HEAP_READ_I64_BE: u32 = 12;
pub const HEAP_REPLACE_I64_BE: u32 = 13;
pub const HEAP_STRING_FROM_BYTES: u32 = 14;
pub const HEAP_STRING_BYTES: u32 = 15;
pub const HEAP_STRING_LEN: u32 = 16;
pub const HEAP_CONCAT_STRINGS: u32 = 17;
pub const HEAP_STRING_LITERAL: u32 = 18;
pub const HEAP_RECORD_NEW: u32 = 19;
pub const HEAP_RECORD_FIELD: u32 = 20;
pub const HEAP_EQUAL_STRINGS: u32 = 21;
pub const HEAP_STRING_AT: u32 = 22;
pub const HEAP_STRING_SLICE: u32 = 23;
pub const HEAP_INT_TO_STRING: u32 = 24;
pub const HEAP_BOOL_TO_STRING: u32 = 25;
pub const HEAP_BYTES_LITERAL: u32 = 26;
pub const HEAP_FORMAT_STRING: u32 = 27;
pub const HEAP_FLOAT_TO_STRING: u32 = 42;
pub const HEAP_FAIL_MESSAGE: u32 = 28;
pub const HEAP_PREPEND_REF: u32 = 29;
pub const HEAP_HEAD_REF: u32 = 30;
pub const HEAP_TAIL_REFS: u32 = 31;
pub const HEAP_BYTES_SLICE: u32 = 32;
pub const HEAP_CONCAT_BYTES: u32 = 33;
pub const HEAP_MAP_EMPTY: u32 = 34;
pub const HEAP_MAP_LEN: u32 = 35;
pub const HEAP_MAP_CONTAINS: u32 = 36;
pub const HEAP_MAP_GET: u32 = 37;
pub const HEAP_MAP_SET: u32 = 38;
pub const HEAP_MAP_REMOVE: u32 = 39;
pub const HEAP_MAP_KEY_AT: u32 = 40;
pub const HEAP_MAP_VAL_AT: u32 = 41;
/// Parses and canonicalizes a JSON document from a string argument, writing a
/// `$Opt$json` record: the first packed argument is the opt schema index, the
/// second is the source string. Parse failure yields the absent record.
pub const HEAP_JSON_PARSE: u32 = 43;
/// Canonical object/array/scalar constructors. `HEAP_JSON_INT` / `HEAP_JSON_FLOAT`
/// take the raw scalar; non-finite floats fault with `STATUS_INVALID_ROOT`.
pub const HEAP_JSON_NULL: u32 = 44;
pub const HEAP_JSON_BOOL: u32 = 45;
pub const HEAP_JSON_INT: u32 = 46;
pub const HEAP_JSON_FLOAT: u32 = 47;
/// Wraps string content into a canonical JSON string literal.
pub const HEAP_JSON_STR: u32 = 48;
/// Identity conversion exposing the canonical document as a plain string.
pub const HEAP_JSON_RENDER: u32 = 49;
/// Object/array construction from a typed json element list.
pub const HEAP_JSON_ARRAY: u32 = 50;
pub const HEAP_JSON_OBJECT: u32 = 51;
/// Nullable container access, writing the `$Opt$` record whose schema index is
/// packed ahead of the receiver/key/index arguments.
pub const HEAP_JSON_GET: u32 = 52;
pub const HEAP_JSON_AT: u32 = 53;
/// Nullable scalar probes, same `$Opt$` result shape.
pub const HEAP_JSON_AS_STR: u32 = 54;
pub const HEAP_JSON_AS_INT: u32 = 55;
pub const HEAP_JSON_AS_FLOAT: u32 = 56;
pub const HEAP_JSON_AS_BOOL: u32 = 57;
/// Total observers: entry count of containers (0 otherwise) and the kind tag
/// (0 null, 1 bool, 2 int, 3 float, 4 string, 5 array, 6 object).
pub const HEAP_JSON_LEN: u32 = 58;
pub const HEAP_JSON_KIND: u32 = 59;
/// Total combinators returning a new canonical document.
pub const HEAP_JSON_SET: u32 = 60;
pub const HEAP_JSON_PUSH: u32 = 61;
/// Object keys as a typed string list (empty for non-objects).
pub const HEAP_JSON_KEYS: u32 = 62;
pub const HEAP_INT_SLICE_AT: u32 = 63;
pub const HEAP_PACK_BYTES: u32 = 64;
pub const HEAP_PACK_OBJECT: u32 = 65;
pub const HEAP_JSON_ITEM: u32 = 66;
pub const HEAP_JSON_EXTEND: u32 = 67;
pub const HEAP_JSON_SCALAR: u32 = 68;
pub const HEAP_STDLIB_BASE: u32 = 0x100;
pub const PACK_U8: u64 = 1;
pub const PACK_I64_BE: u64 = 2;
pub const PACK_BYTES: u64 = 3;
pub const PACK_U16_BE: u64 = 4;
pub const PACK_U16_LE: u64 = 5;
pub const PACK_U32_BE: u64 = 6;
pub const PACK_U32_LE: u64 = 7;
pub const MAX_FAULT_MESSAGE_BYTES: usize = 256;
pub const MAX_FORMAT_PIECES: usize = 16;
pub const FORMAT_PIECE_LITERAL: u64 = 0;
pub const FORMAT_PIECE_STRING: u64 = 1;
pub const FORMAT_PIECE_INT: u64 = 2;
pub const FORMAT_PIECE_BOOL: u64 = 3;
pub const FORMAT_PIECE_FLOAT: u64 = 4;
/// Bit flag on `HEAP_REPLACE_BYTE` / `HEAP_REPLACE_I64_BE` indicating the
/// compiler proved the source reference is linearly consumed (dead after the
/// operation), permitting FBIP in-place mutation when uniquely owned.
pub const HEAP_OP_INPLACE_FLAG: u32 = 1 << 31;
pub const MAX_SHADOW_ROOTS: usize = 64;
pub const MAX_RECORD_REPLY_NODES: usize = 64;
pub const DEFAULT_MAX_STEPS: u64 = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ValueType {
    Int,
    Float,
    Bool,
    Unit,
    ListRef,
    TypedListRef(u16),
    BytesRef,
    StringRef,
    RecordRef(u16),
    MapRef(u16),
    JsonRef,
    Pid,
    RequestId,
}

impl ValueType {
    pub fn accepts(self, value: i64) -> bool {
        match self {
            Self::Int | Self::Float => true,
            Self::Bool => matches!(value, 0 | 1),
            Self::Unit => value == 0,
            Self::ListRef
            | Self::TypedListRef(_)
            | Self::BytesRef
            | Self::StringRef
            | Self::RecordRef(_)
            | Self::MapRef(_)
            | Self::JsonRef
            | Self::Pid
            | Self::RequestId => false,
        }
    }

    pub fn is_reference(self) -> bool {
        matches!(
            self,
            Self::ListRef
                | Self::TypedListRef(_)
                | Self::BytesRef
                | Self::StringRef
                | Self::RecordRef(_)
                | Self::MapRef(_)
                | Self::JsonRef
        )
    }

    pub fn is_list(self) -> bool {
        matches!(self, Self::ListRef | Self::TypedListRef(_))
    }

    pub fn is_map(self) -> bool {
        matches!(self, Self::MapRef(_))
    }

    pub fn uses_list_payload(self) -> bool {
        matches!(
            self,
            Self::ListRef | Self::TypedListRef(_) | Self::MapRef(_)
        )
    }

    pub fn is_supported_reply(self) -> bool {
        !matches!(self, Self::RequestId)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HandlerKind {
    Message,
    Request,
    Reply,
    Down,
    Supervisor,
}

impl HandlerKind {
    pub const fn is_system(self) -> bool {
        matches!(self, Self::Reply | Self::Down | Self::Supervisor)
    }
}

pub const MAX_NAME_BYTES: usize = 256;

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_NAME_BYTES && !name.chars().any(char::is_control)
}

/// Resolves the reply type a completion event carries: explicit record
/// completion metadata wins, otherwise the canonical `(req, int, value, ...ctx)`
/// parameter shape on a `Reply` handler (or legacy completion shape) carries
/// the scalar/reference reply at index 2.
pub fn completion_reply(
    completion: Option<ValueType>,
    reply: Option<ValueType>,
    parameters: &[(String, ValueType)],
) -> Option<ValueType> {
    completion_reply_with_context(completion, reply, parameters, 0)
}

pub fn completion_reply_with_context(
    completion: Option<ValueType>,
    reply: Option<ValueType>,
    parameters: &[(String, ValueType)],
    context_len: usize,
) -> Option<ValueType> {
    completion.or_else(|| {
        if reply.is_some() || parameters.len() != 3 + context_len {
            return None;
        }
        match (parameters[0].1, parameters[1].1, parameters[2].1) {
            (
                ValueType::RequestId,
                ValueType::Int,
                ty @ (ValueType::Int
                | ValueType::Float
                | ValueType::Bool
                | ValueType::Unit
                | ValueType::ListRef
                | ValueType::TypedListRef(_)
                | ValueType::MapRef(_)
                | ValueType::BytesRef
                | ValueType::StringRef
                | ValueType::JsonRef
                | ValueType::Pid),
            ) => Some(ty),
            _ => None,
        }
    })
}

pub const fn is_supported_context_type(ty: ValueType) -> bool {
    matches!(
        ty,
        ValueType::Int
            | ValueType::Float
            | ValueType::Bool
            | ValueType::StringRef
            | ValueType::BytesRef
            | ValueType::JsonRef
            | ValueType::Pid
    )
}

mod schema;
pub use schema::*;

mod supervisor;
pub use supervisor::*;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ScalarOutput {
    pub state: i64,
    pub reply: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DirectScalarIo {
    pub output: ScalarOutput,
    pub budget: u64,
    pub args_ptr: *const i64,
}

/// Number of most-recent managed call frames retained in [`FaultStack`].
/// The stack is a ring buffer, so deeper recursion keeps the innermost frames.
pub const MAX_FAULT_FRAMES: usize = 32;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultStack {
    /// Number of active pushed frames; saturates only on `u32` overflow.
    pub depth: u32,
    /// Ring buffer of frame identifiers; slot `index & (MAX_FAULT_FRAMES - 1)`.
    pub frames: [u32; MAX_FAULT_FRAMES],
}

impl Default for FaultStack {
    fn default() -> Self {
        Self {
            depth: 0,
            frames: [0; MAX_FAULT_FRAMES],
        }
    }
}

impl FaultStack {
    pub fn clear(&mut self) {
        self.depth = 0;
    }

    /// Returns the retained frames from innermost to outermost.
    pub fn frames(&self) -> impl Iterator<Item = u32> + '_ {
        let count = (self.depth as usize).min(MAX_FAULT_FRAMES);
        (0..count).map(move |offset| {
            let index = (self.depth as usize - 1 - offset) & (MAX_FAULT_FRAMES - 1);
            self.frames[index]
        })
    }
}

#[repr(C)]
#[derive(Default)]
pub struct ScalarContext {
    pub control: *const AtomicU32,
    pub remaining_steps: u64,
    pub slice_remaining: u64,
    pub slow_path: Option<ScalarSlowPath>,
    pub data: *mut c_void,
    pub stack_limit: usize,
    pub roots: *const ShadowFrame,
    pub heap_call: Option<HeapCall>,
    pub heap_data: *mut c_void,
    pub heap_slots: *mut u8,
    pub heap_free_bits: *mut u64,
    pub heap_capacity: u32,
    pub heap_free_hint: u32,
    pub heap_inline_allocs: u32,
    pub heap_inline_reuses: u32,
    pub heap_empty_list: u64,
    pub effect_call: Option<EffectCall>,
    pub output: ScalarOutput,
    pub fault_stack: FaultStack,
}

#[repr(C)]
pub struct ShadowFrame {
    pub previous: *const ShadowFrame,
    pub slots: *const u64,
    pub count: usize,
}

pub type HeapCall = unsafe extern "C" fn(*mut ScalarContext, u32, u64, *mut u64) -> u32;

#[repr(C)]
pub struct EffectRequest {
    pub operation: u32,
    pub handler: u32,
    pub target: i64,
    pub arguments: *const i64,
    pub count: usize,
    pub context_count: usize,
    pub callback: u32,
    pub timeout_ms: i64,
    pub list_mask: u64,
    pub bytes_mask: u64,
    pub string_mask: u64,
}

pub type EffectCall =
    unsafe extern "C" fn(*mut ScalarContext, *const EffectRequest, *mut i64) -> u32;

pub type ScalarSlowPath = unsafe extern "C" fn(*mut ScalarContext) -> u32;

/// Managed handler / initializer entry point (ABI v28).
///
/// Arguments 0..3 are passed directly in integer registers (`a0`, `a1`, `a2`)
/// alongside `state`, `args_ptr` (used when arity > 3), and `context` (which
/// carries `ScalarContext::output`). All 6 parameters fit in caller-saved
/// argument registers on both x86-64 System V and AArch64.
pub type ScalarEntry =
    unsafe extern "C" fn(i64, i64, i64, i64, *const i64, *mut ScalarContext) -> u32;

/// Zero-context direct entry for pure-scalar acyclic DAG handlers (ABI v28).
///
/// Arguments 0..3 are passed directly in registers (`a0`, `a1`, `a2`); outputs,
/// step budget, and fallback `args_ptr` (arity > 3) live in `DirectScalarIo`.
pub type DirectScalarEntry =
    unsafe extern "C" fn(i64, i64, i64, i64, *const AtomicU32, *mut DirectScalarIo) -> u32;

/// Invokes a `ScalarEntry` with up to 3 leading arguments unpacked into
/// registers and the full slice pointer passed for arity > 3.
///
/// # Safety
/// Caller must uphold the `ScalarEntry` ABI contract for `entry` and `context`.
#[inline(always)]
pub unsafe fn call_scalar_entry(
    entry: ScalarEntry,
    state: i64,
    args: &[i64],
    context: *mut ScalarContext,
) -> u32 {
    let a0 = args.first().copied().unwrap_or(0);
    let a1 = args.get(1).copied().unwrap_or(0);
    let a2 = args.get(2).copied().unwrap_or(0);
    unsafe { entry(state, a0, a1, a2, args.as_ptr(), context) }
}

/// Invokes a `DirectScalarEntry` with up to 3 leading arguments unpacked into
/// registers.
///
/// # Safety
/// Caller must uphold the `DirectScalarEntry` ABI contract.
#[inline(always)]
pub unsafe fn call_direct_scalar_entry(
    entry: DirectScalarEntry,
    state: i64,
    args: &[i64],
    cancellation: *const AtomicU32,
    io: *mut DirectScalarIo,
) -> u32 {
    let a0 = args.first().copied().unwrap_or(0);
    let a1 = args.get(1).copied().unwrap_or(0);
    let a2 = args.get(2).copied().unwrap_or(0);
    unsafe { entry(state, a0, a1, a2, cancellation, io) }
}

pub fn host_target() -> Result<&'static str, String> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("linux", "x86_64") if cfg!(target_env = "gnu") => Ok("x86_64-unknown-linux-gnu"),
        _ => Err("native compilation requires macOS AArch64 or Linux x86-64".into()),
    }
}

pub fn encode_actor_handler(actor: usize, handler: usize) -> Result<u32, String> {
    let actor = u16::try_from(actor).map_err(|_| String::from("actor index exceeds u16"))?;
    let handler = u16::try_from(handler).map_err(|_| String::from("handler index exceeds u16"))?;
    Ok((u32::from(actor) << 16) | u32::from(handler))
}

pub const fn decode_actor_handler(encoded: usize) -> (usize, usize) {
    ((encoded >> 16) & 0xFFFF, encoded & 0xFFFF)
}

// Capability word layout (always positive as an `i64`):
//
// | bits   | actor capability        | request capability       |
// |--------|-------------------------|--------------------------|
// | 63     | 0                       | 0                        |
// | 62     | 0                       | 1                        |
// | 50..62 | scheduler instance tag  | scheduler instance tag   |
// | ..50   | generation 29 / slot 21 | generation 36 / slot 14  |
//
// Actor slots get 21 bits so one scheduler can address about two million
// actors; requests keep 14 slot bits and spend the rest on generation, since
// request slots churn far faster than actor slots. A generation of zero is
// never minted; the runtime retires a slot permanently when its generation
// would exceed the field instead of wrapping into reuse.
const CAPABILITY_REQUEST_BIT: u64 = 1 << 62;
const CAPABILITY_INSTANCE_SHIFT: u32 = 50;
const CAPABILITY_INSTANCE_MASK: u64 = 0xFFF;
pub const ACTOR_CAPABILITY_SLOT_BITS: u32 = 21;
pub const MAX_ACTOR_SLOTS: u32 = 1 << ACTOR_CAPABILITY_SLOT_BITS;
pub const MAX_ACTOR_GENERATION: u32 =
    (1 << (CAPABILITY_INSTANCE_SHIFT - ACTOR_CAPABILITY_SLOT_BITS)) - 1;
pub const REQUEST_CAPABILITY_SLOT_BITS: u32 = 14;
pub const MAX_REQUEST_SLOTS: u32 = 1 << REQUEST_CAPABILITY_SLOT_BITS;
pub const MAX_REQUEST_GENERATION: u64 =
    (1 << (CAPABILITY_INSTANCE_SHIFT - REQUEST_CAPABILITY_SLOT_BITS)) - 1;

#[inline]
const fn capability_tag(instance: u64) -> u64 {
    (instance & CAPABILITY_INSTANCE_MASK) << CAPABILITY_INSTANCE_SHIFT
}

pub const fn encode_capability(instance: u64, slot: u32, generation: u32) -> Option<i64> {
    if slot >= MAX_ACTOR_SLOTS || generation == 0 || generation > MAX_ACTOR_GENERATION {
        return None;
    }
    let raw = capability_tag(instance)
        | ((generation as u64) << ACTOR_CAPABILITY_SLOT_BITS)
        | (slot as u64);
    Some(raw as i64)
}

pub const fn encode_request_capability(instance: u64, slot: u32, generation: u64) -> Option<i64> {
    if slot >= MAX_REQUEST_SLOTS || generation == 0 || generation > MAX_REQUEST_GENERATION {
        return None;
    }
    let raw = CAPABILITY_REQUEST_BIT
        | capability_tag(instance)
        | (generation << REQUEST_CAPABILITY_SLOT_BITS)
        | (slot as u64);
    Some(raw as i64)
}

#[inline]
const fn capability_matches(instance: u64, raw: u64, request: bool) -> bool {
    ((raw & CAPABILITY_REQUEST_BIT) != 0) == request
        && (raw >> CAPABILITY_INSTANCE_SHIFT) & CAPABILITY_INSTANCE_MASK
            == instance & CAPABILITY_INSTANCE_MASK
}

pub const fn decode_capability(instance: u64, encoded: i64) -> Option<(usize, u32)> {
    if encoded <= 0 {
        return None;
    }
    let raw = encoded as u64;
    if !capability_matches(instance, raw, false) {
        return None;
    }
    let field = raw & ((1 << CAPABILITY_INSTANCE_SHIFT) - 1);
    let generation = (field >> ACTOR_CAPABILITY_SLOT_BITS) as u32;
    if generation == 0 {
        return None;
    }
    Some(((field & (MAX_ACTOR_SLOTS as u64 - 1)) as usize, generation))
}

pub const fn decode_request_capability(instance: u64, encoded: i64) -> Option<(usize, u64)> {
    if encoded <= 0 {
        return None;
    }
    let raw = encoded as u64;
    if !capability_matches(instance, raw, true) {
        return None;
    }
    let field = raw & ((1 << CAPABILITY_INSTANCE_SHIFT) - 1);
    let generation = field >> REQUEST_CAPABILITY_SLOT_BITS;
    if generation == 0 {
        return None;
    }
    Some((
        (field & (MAX_REQUEST_SLOTS as u64 - 1)) as usize,
        generation,
    ))
}
