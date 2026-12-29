//! Strongly-typed ABI status codes and effect opcodes.
//!
//! The managed C ABI boundary keeps raw `u32` values (`STATUS_*`, `EFFECT_*`),
//! while Rust internals decode into `#[repr(u32)]` enums via `TryFrom<u32>`
//! and match exhaustively. `EFFECT_TRY_FLAG` is validated during decoding so
//! unknown opcodes or illegal flag combinations fail closed without panicking
//! across the C ABI.

use std::fmt;

/// Managed C ABI execution status code (`0..=19`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum StatusCode {
    Ok = 0,
    Overflow = 1,
    DivisionByZero = 2,
    Cancelled = 3,
    BudgetExhausted = 4,
    InvalidControl = 5,
    StackExhausted = 6,
    HeapExhausted = 7,
    InvalidRoot = 8,
    EmptyList = 9,
    SendRejected = 10,
    SpawnRejected = 11,
    RequestRejected = 12,
    InvalidBytes = 13,
    ReplyRejected = 14,
    InvalidString = 15,
    InvalidStringIndex = 16,
    HostcallRejected = 17,
    Failed = 18,
    Timeout = 19,
}

/// Error returned when decoding an unknown raw `u32` ABI status code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidStatusCode(pub u32);

impl fmt::Display for InvalidStatusCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown scalar ABI status {}", self.0)
    }
}

impl std::error::Error for InvalidStatusCode {}

impl StatusCode {
    #[inline]
    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    #[inline]
    pub const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Ok),
            1 => Some(Self::Overflow),
            2 => Some(Self::DivisionByZero),
            3 => Some(Self::Cancelled),
            4 => Some(Self::BudgetExhausted),
            5 => Some(Self::InvalidControl),
            6 => Some(Self::StackExhausted),
            7 => Some(Self::HeapExhausted),
            8 => Some(Self::InvalidRoot),
            9 => Some(Self::EmptyList),
            10 => Some(Self::SendRejected),
            11 => Some(Self::SpawnRejected),
            12 => Some(Self::RequestRejected),
            13 => Some(Self::InvalidBytes),
            14 => Some(Self::ReplyRejected),
            15 => Some(Self::InvalidString),
            16 => Some(Self::InvalidStringIndex),
            17 => Some(Self::HostcallRejected),
            18 => Some(Self::Failed),
            19 => Some(Self::Timeout),
            _ => None,
        }
    }
}

impl From<StatusCode> for u32 {
    #[inline]
    fn from(code: StatusCode) -> Self {
        code.as_u32()
    }
}

impl TryFrom<u32> for StatusCode {
    type Error = InvalidStatusCode;

    #[inline]
    fn try_from(raw: u32) -> Result<Self, Self::Error> {
        Self::from_u32(raw).ok_or(InvalidStatusCode(raw))
    }
}

pub const STATUS_OK: u32 = StatusCode::Ok.as_u32();
pub const STATUS_OVERFLOW: u32 = StatusCode::Overflow.as_u32();
pub const STATUS_DIVISION_BY_ZERO: u32 = StatusCode::DivisionByZero.as_u32();
pub const STATUS_CANCELLED: u32 = StatusCode::Cancelled.as_u32();
pub const STATUS_BUDGET_EXHAUSTED: u32 = StatusCode::BudgetExhausted.as_u32();
pub const STATUS_INVALID_CONTROL: u32 = StatusCode::InvalidControl.as_u32();
pub const STATUS_STACK_EXHAUSTED: u32 = StatusCode::StackExhausted.as_u32();
pub const STATUS_HEAP_EXHAUSTED: u32 = StatusCode::HeapExhausted.as_u32();
pub const STATUS_INVALID_ROOT: u32 = StatusCode::InvalidRoot.as_u32();
pub const STATUS_EMPTY_LIST: u32 = StatusCode::EmptyList.as_u32();
pub const STATUS_SEND_REJECTED: u32 = StatusCode::SendRejected.as_u32();
pub const STATUS_SPAWN_REJECTED: u32 = StatusCode::SpawnRejected.as_u32();
pub const STATUS_REQUEST_REJECTED: u32 = StatusCode::RequestRejected.as_u32();
pub const STATUS_INVALID_BYTES: u32 = StatusCode::InvalidBytes.as_u32();
pub const STATUS_REPLY_REJECTED: u32 = StatusCode::ReplyRejected.as_u32();
pub const STATUS_INVALID_STRING: u32 = StatusCode::InvalidString.as_u32();
pub const STATUS_INVALID_STRING_INDEX: u32 = StatusCode::InvalidStringIndex.as_u32();
pub const STATUS_HOSTCALL_REJECTED: u32 = StatusCode::HostcallRejected.as_u32();
pub const STATUS_FAILED: u32 = StatusCode::Failed.as_u32();
pub const STATUS_TIMEOUT: u32 = StatusCode::Timeout.as_u32();

/// Managed C ABI base effect opcode (`0..=24`, without `EFFECT_TRY_FLAG`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum EffectOp {
    SendSelf = 0,
    SelfPid = 1,
    SpawnSelf = 2,
    Send = 3,
    Request = 4,
    CancelRequest = 5,
    SpawnActor = 6,
    SendActor = 7,
    RequestActor = 8,
    SendAfterSelf = 9,
    SendAfter = 10,
    SendAfterActor = 11,
    Monitor = 12,
    Hostcall = 13,
    AsyncHostcall = 14,
    SuperviseSpawn = 15,
    SuperviseChildPid = 16,
    StopSelf = 17,
    SuperviseStartDynamic = 18,
    SuperviseStopDynamic = 19,
    SuperviseDynamicCount = 20,
    CancelTimer = 21,
    Demonitor = 22,
    DeferReply = 23,
    CompleteReply = 24,
}

/// Error returned when decoding a raw `EffectRequest::operation` word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidEffectOp {
    UnknownOpcode(u32),
    UnsupportedTryFlag { op: EffectOp, raw: u32 },
}

impl fmt::Display for InvalidEffectOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownOpcode(raw) => write!(f, "unknown effect opcode {raw:#x}"),
            Self::UnsupportedTryFlag { op, raw } => {
                write!(
                    f,
                    "effect {op:?} does not support EFFECT_TRY_FLAG ({raw:#x})"
                )
            }
        }
    }
}

impl std::error::Error for InvalidEffectOp {}

impl EffectOp {
    #[inline]
    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    #[inline]
    pub const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::SendSelf),
            1 => Some(Self::SelfPid),
            2 => Some(Self::SpawnSelf),
            3 => Some(Self::Send),
            4 => Some(Self::Request),
            5 => Some(Self::CancelRequest),
            6 => Some(Self::SpawnActor),
            7 => Some(Self::SendActor),
            8 => Some(Self::RequestActor),
            9 => Some(Self::SendAfterSelf),
            10 => Some(Self::SendAfter),
            11 => Some(Self::SendAfterActor),
            12 => Some(Self::Monitor),
            13 => Some(Self::Hostcall),
            14 => Some(Self::AsyncHostcall),
            15 => Some(Self::SuperviseSpawn),
            16 => Some(Self::SuperviseChildPid),
            17 => Some(Self::StopSelf),
            18 => Some(Self::SuperviseStartDynamic),
            19 => Some(Self::SuperviseStopDynamic),
            20 => Some(Self::SuperviseDynamicCount),
            21 => Some(Self::CancelTimer),
            22 => Some(Self::Demonitor),
            23 => Some(Self::DeferReply),
            24 => Some(Self::CompleteReply),
            _ => None,
        }
    }

    /// Whether this effect accepts `EFFECT_TRY_FLAG` for non-faulting rejection.
    #[inline]
    pub const fn supports_try(self) -> bool {
        matches!(
            self,
            Self::SendSelf
                | Self::Send
                | Self::SendActor
                | Self::SendAfterSelf
                | Self::SendAfter
                | Self::SendAfterActor
                | Self::Request
                | Self::RequestActor
                | Self::SpawnSelf
                | Self::SpawnActor
                | Self::Monitor
                | Self::AsyncHostcall
        )
    }
}

impl From<EffectOp> for u32 {
    #[inline]
    fn from(op: EffectOp) -> Self {
        op.as_u32()
    }
}

impl TryFrom<u32> for EffectOp {
    type Error = InvalidEffectOp;

    #[inline]
    fn try_from(raw: u32) -> Result<Self, Self::Error> {
        Self::from_u32(raw).ok_or(InvalidEffectOp::UnknownOpcode(raw))
    }
}

/// Validated effect opcode together with its `EFFECT_TRY_FLAG` bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DecodedEffectOp {
    pub op: EffectOp,
    pub is_try: bool,
}

impl DecodedEffectOp {
    #[inline]
    pub const fn plain(op: EffectOp) -> Self {
        Self { op, is_try: false }
    }

    #[inline]
    pub const fn new(op: EffectOp, is_try: bool) -> Result<Self, InvalidEffectOp> {
        if is_try && !op.supports_try() {
            return Err(InvalidEffectOp::UnsupportedTryFlag {
                op,
                raw: op.as_u32() | EFFECT_TRY_FLAG,
            });
        }
        Ok(Self { op, is_try })
    }

    #[inline]
    pub const fn decode(raw: u32) -> Result<Self, InvalidEffectOp> {
        let is_try = (raw & EFFECT_TRY_FLAG) != 0;
        let base = raw & !EFFECT_TRY_FLAG;
        let Some(op) = EffectOp::from_u32(base) else {
            return Err(InvalidEffectOp::UnknownOpcode(raw));
        };
        if is_try && !op.supports_try() {
            return Err(InvalidEffectOp::UnsupportedTryFlag { op, raw });
        }
        Ok(Self { op, is_try })
    }

    #[inline]
    pub const fn encode(self) -> u32 {
        self.op.as_u32() | if self.is_try { EFFECT_TRY_FLAG } else { 0 }
    }
}

impl TryFrom<u32> for DecodedEffectOp {
    type Error = InvalidEffectOp;

    #[inline]
    fn try_from(raw: u32) -> Result<Self, Self::Error> {
        Self::decode(raw)
    }
}

pub const EFFECT_SEND_SELF: u32 = EffectOp::SendSelf.as_u32();
pub const EFFECT_SELF_PID: u32 = EffectOp::SelfPid.as_u32();
pub const EFFECT_SPAWN_SELF: u32 = EffectOp::SpawnSelf.as_u32();
pub const EFFECT_SEND: u32 = EffectOp::Send.as_u32();
pub const EFFECT_REQUEST: u32 = EffectOp::Request.as_u32();
pub const EFFECT_CANCEL_REQUEST: u32 = EffectOp::CancelRequest.as_u32();
pub const EFFECT_SPAWN_ACTOR: u32 = EffectOp::SpawnActor.as_u32();
pub const EFFECT_SEND_ACTOR: u32 = EffectOp::SendActor.as_u32();
pub const EFFECT_REQUEST_ACTOR: u32 = EffectOp::RequestActor.as_u32();
pub const EFFECT_SEND_AFTER_SELF: u32 = EffectOp::SendAfterSelf.as_u32();
pub const EFFECT_SEND_AFTER: u32 = EffectOp::SendAfter.as_u32();
pub const EFFECT_SEND_AFTER_ACTOR: u32 = EffectOp::SendAfterActor.as_u32();
pub const EFFECT_MONITOR: u32 = EffectOp::Monitor.as_u32();
pub const EFFECT_HOSTCALL: u32 = EffectOp::Hostcall.as_u32();
pub const EFFECT_ASYNC_HOSTCALL: u32 = EffectOp::AsyncHostcall.as_u32();
pub const EFFECT_SUPERVISE_SPAWN: u32 = EffectOp::SuperviseSpawn.as_u32();
pub const EFFECT_SUPERVISE_CHILD_PID: u32 = EffectOp::SuperviseChildPid.as_u32();
pub const EFFECT_STOP_SELF: u32 = EffectOp::StopSelf.as_u32();
pub const EFFECT_SUPERVISE_START_DYNAMIC: u32 = EffectOp::SuperviseStartDynamic.as_u32();
pub const EFFECT_SUPERVISE_STOP_DYNAMIC: u32 = EffectOp::SuperviseStopDynamic.as_u32();
pub const EFFECT_SUPERVISE_DYNAMIC_COUNT: u32 = EffectOp::SuperviseDynamicCount.as_u32();
pub const EFFECT_CANCEL_TIMER: u32 = EffectOp::CancelTimer.as_u32();
pub const EFFECT_DEMONITOR: u32 = EffectOp::Demonitor.as_u32();
pub const EFFECT_DEFER_REPLY: u32 = EffectOp::DeferReply.as_u32();
pub const EFFECT_COMPLETE_REPLY: u32 = EffectOp::CompleteReply.as_u32();

/// Flag bit on `EffectRequest::handler` for `EFFECT_COMPLETE_REPLY` indicating
/// that `arguments[0]` is a managed `RecordRef(schema)` handle whose schema
/// index is stored in the low 16 bits.
pub const COMPLETE_REPLY_RECORD_FLAG: u32 = 1 << 16;

#[inline]
pub const fn encode_complete_reply_record(schema: u16) -> u32 {
    COMPLETE_REPLY_RECORD_FLAG | (schema as u32)
}

#[inline]
pub const fn decode_complete_reply_record(handler: u32) -> Result<Option<u16>, u32> {
    if handler == 0 {
        Ok(None)
    } else if (handler & !0xFFFF) == COMPLETE_REPLY_RECORD_FLAG {
        Ok(Some((handler & 0xFFFF) as u16))
    } else {
        Err(STATUS_INVALID_CONTROL)
    }
}

/// Flag bit on `EffectRequest::operation` requesting non-faulting admission
/// rejection: on admission failure the runtime returns `STATUS_OK` and writes
/// one of the negative `SUBMIT_REJECT_*` codes into `*output`.
pub const EFFECT_TRY_FLAG: u32 = 1 << 31;
pub const SUBMIT_REJECT_TARGET_FULL: i64 = -1;
pub const SUBMIT_REJECT_TARGET_DEAD: i64 = -2;
pub const SUBMIT_REJECT_LOCAL_QUOTA: i64 = -3;
pub const SUBMIT_REJECT_OTHER: i64 = -4;

/// Language request completion status codes delivered as the `status` word of
/// `on reply` callbacks. Distinct from managed execution `StatusCode` and
/// language-level `Reply<T>` enum discriminants.
pub const COMPLETION_STATUS_OK: i64 = 0;
pub const COMPLETION_STATUS_TIMEOUT: i64 = 1;
pub const COMPLETION_STATUS_CANCELLED: i64 = 2;
pub const COMPLETION_STATUS_FAILED: i64 = 3;
pub const COMPLETION_STATUS_DEAD: i64 = 4;
