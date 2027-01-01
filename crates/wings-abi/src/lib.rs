//! Managed C ABI contract between compiled Wings native modules and
//! `wings-runtime`: status/effect opcodes, shadow frames, and value schemas.

use std::ffi::c_void;
use std::sync::atomic::AtomicU32;

use serde::{Deserialize, Serialize};

pub const SCALAR_ABI_VERSION: u32 = 54;
pub const CONTROL_CANCELLED: u32 = 1;
pub const CONTROL_YIELD_REQUESTED: u32 = 2;
pub const MAX_RECORD_FIELDS: usize = 32;
pub const MAX_RECORD_SCHEMAS: usize = 64;
pub const MAX_HANDLERS: usize = 128;
pub const MAX_PARAMETERS: usize = 64;
pub const MAX_CAPABILITY_NAME_BYTES: usize = 128;
pub const HEAP_SLOT_BYTES: u32 = 32;
pub const HEAP_SLOT_SHIFT: u32 = 5;
pub const HEAP_SLOT_INLINE_OFFSET: i32 = 0;
pub const HEAP_SLOT_INLINE_FIELDS: usize = 2;
pub const HEAP_SLOT_STRING_BYTE_LEN_OFFSET: i32 = 8;
pub const HEAP_SLOT_STRING_CHAR_LEN_OFFSET: i32 = 12;
pub const HEAP_SLOT_INT_SLICE_LEN_OFFSET: i32 = 8;
pub const HEAP_SLOT_INT_SLICE_START_OFFSET: i32 = 12;
pub const HEAP_SLOT_EXTRA_KIND_OFFSET: i32 = 16;
pub const HEAP_SLOT_EXTRA_NONE: u32 = 0;
pub const HEAP_SLOT_EXTRA_BUFFER: u32 = 2;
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
pub const MAX_SHADOW_ROOTS: usize = 64;
pub const MAX_RECORD_REPLY_NODES: usize = 64;
pub const DEFAULT_MAX_STEPS: u64 = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ValueType {
    Int,
    Float,
    Bool,
    Unit,
    ListRef(u16),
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
            Self::ListRef(_)
            | Self::BytesRef
            | Self::StringRef
            | Self::RecordRef(_)
            | Self::MapRef(_)
            | Self::JsonRef
            | Self::Pid
            | Self::RequestId => false,
        }
    }

    pub fn accepts_state(self, value: i64) -> bool {
        match self {
            Self::Pid => value >= 0,
            Self::RequestId => value == 0 || is_request_handle(value),
            _ => self.accepts(value),
        }
    }

    pub fn is_reference(self) -> bool {
        matches!(
            self,
            Self::ListRef(_)
                | Self::BytesRef
                | Self::StringRef
                | Self::RecordRef(_)
                | Self::MapRef(_)
                | Self::JsonRef
        )
    }

    pub fn is_list(self) -> bool {
        matches!(self, Self::ListRef(_))
    }

    pub fn is_map(self) -> bool {
        matches!(self, Self::MapRef(_))
    }

    pub fn uses_list_payload(self) -> bool {
        matches!(self, Self::ListRef(_) | Self::MapRef(_))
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

pub fn valid_capability_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_CAPABILITY_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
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
    pub self_pid: i64,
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
        ("linux", "aarch64") if cfg!(target_env = "gnu") => Ok("aarch64-unknown-linux-gnu"),
        _ => {
            Err("native compilation requires macOS AArch64, Linux x86-64, or Linux AArch64".into())
        }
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

mod capability;
pub use capability::*;
mod codes;
pub use codes::*;
mod heap_codes;
pub use heap_codes::*;
