use wings_abi::{FaultStack, ScalarOutput};

use crate::aot_heap::AotHeap;
use crate::reply::BufferReply;
use crate::{HeapStats, RecordReply, ScalarModule, ScalarProcess};

pub(crate) struct ProcessStateMut<'a> {
    pub module: &'a ScalarModule,
    pub state: &'a mut i64,
    pub failed: &'a mut bool,
    pub heap: &'a mut Option<Box<AotHeap>>,
}

pub(crate) struct InvocationOutcome {
    pub status: u32,
    pub output: ScalarOutput,
    pub list: Option<super::ListReply>,
    pub bytes: Option<BufferReply>,
    pub record: Option<RecordReply>,
}

impl InvocationOutcome {
    #[inline]
    pub(crate) const fn scalar(status: u32, output: ScalarOutput) -> Self {
        Self {
            status,
            output,
            list: None,
            bytes: None,
            record: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionPhase {
    Ready,
    Suspended,
    Complete,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionFault {
    Overflow,
    DivisionByZero,
    Cancelled,
    BudgetExhausted,
    InvalidControl,
    StackExhausted,
    HeapExhausted,
    InvalidRoot,
    InvalidOutput,
    EmptyList,
    InvalidBytes,
    InvalidString,
    InvalidStringIndex,
    ReplyRejected,
    SendRejected,
    SpawnRejected,
    RequestRejected,
    HostcallRejected,
    Failed,
    Timeout,
    UnknownStatus(u32),
}

impl ExecutionFault {
    pub(super) fn from_status(status: u32) -> Option<Self> {
        use wings_abi::StatusCode as S;
        Some(match S::try_from(status) {
            Err(_) => Self::UnknownStatus(status),
            Ok(S::Ok) => return None,
            Ok(S::Overflow) => Self::Overflow,
            Ok(S::DivisionByZero) => Self::DivisionByZero,
            Ok(S::Cancelled) => Self::Cancelled,
            Ok(S::BudgetExhausted) => Self::BudgetExhausted,
            Ok(S::InvalidControl) => Self::InvalidControl,
            Ok(S::StackExhausted) => Self::StackExhausted,
            Ok(S::HeapExhausted) => Self::HeapExhausted,
            Ok(S::InvalidRoot) => Self::InvalidRoot,
            Ok(S::EmptyList) => Self::EmptyList,
            Ok(S::InvalidBytes) => Self::InvalidBytes,
            Ok(S::InvalidString) => Self::InvalidString,
            Ok(S::InvalidStringIndex) => Self::InvalidStringIndex,
            Ok(S::ReplyRejected) => Self::ReplyRejected,
            Ok(S::SendRejected) => Self::SendRejected,
            Ok(S::SpawnRejected) => Self::SpawnRejected,
            Ok(S::RequestRejected) => Self::RequestRejected,
            Ok(S::HostcallRejected) => Self::HostcallRejected,
            Ok(S::Failed) => Self::Failed,
            Ok(S::Timeout) => Self::Timeout,
        })
    }

    pub(crate) fn exit_code(self) -> i64 {
        use wings_abi::StatusCode as S;
        let code = match self {
            Self::Overflow => S::Overflow,
            Self::DivisionByZero => S::DivisionByZero,
            Self::Cancelled => S::Cancelled,
            Self::BudgetExhausted => S::BudgetExhausted,
            Self::InvalidControl | Self::InvalidOutput => S::InvalidControl,
            Self::StackExhausted => S::StackExhausted,
            Self::HeapExhausted => S::HeapExhausted,
            Self::InvalidRoot => S::InvalidRoot,
            Self::EmptyList => S::EmptyList,
            Self::InvalidBytes => S::InvalidBytes,
            Self::InvalidString => S::InvalidString,
            Self::InvalidStringIndex => S::InvalidStringIndex,
            Self::ReplyRejected => S::ReplyRejected,
            Self::SendRejected => S::SendRejected,
            Self::SpawnRejected => S::SpawnRejected,
            Self::RequestRejected => S::RequestRejected,
            Self::HostcallRejected => S::HostcallRejected,
            Self::Failed => S::Failed,
            Self::Timeout => S::Timeout,
            Self::UnknownStatus(other) => return i64::from(other),
        };
        i64::from(code.as_u32())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionSnapshot {
    pub phase: ExecutionPhase,
    pub fault: Option<ExecutionFault>,
    pub max_steps: u64,
    pub remaining_steps: u64,
    pub heap: Option<HeapStats>,
    /// Managed call frames captured at completion or fault (innermost ring).
    pub fault_stack: FaultStack,
}

impl ExecutionSnapshot {
    pub fn consumed_steps(&self) -> u64 {
        self.max_steps.saturating_sub(self.remaining_steps)
    }
}

impl ScalarProcess {
    /// Returns the committed scalar map entries for map-typed state fields.
    #[doc(hidden)]
    pub fn committed_map_entries(&self) -> Vec<(usize, Vec<(i64, i64)>)> {
        self.heap.as_deref().map_or_else(Vec::new, |heap| {
            heap.committed_map_entries(self.module.manifest().state)
        })
    }
}
