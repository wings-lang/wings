//! Coroutine-backed native actor execution, stack pooling, preemption, and ABI marshaling.

use crate::aot_heap::AotHeap;
use crate::message_values::{BytePayload, CompletionContext, ListPayload, MessageArguments};
use crate::reply::BufferReply;
use crate::stack_pool::{FiberStack, PooledStack};
use crate::{
    BytesReply, CancellationToken, HandlerId, HeapStats, IntListReply, PreemptionToken, ReplyValue,
    Reservation, ResourceAccount, ResourceLevel, Resources, ScalarModule, ScalarProcess, StackPool,
};
use corosensei::{Coroutine, CoroutineResult, Yielder};
use std::sync::atomic::Ordering;
use std::time::Instant;
use wings_abi::{
    FaultStack, STATUS_CANCELLED, STATUS_OK, ScalarContext, ScalarEntry, ScalarOutput,
};

thread_local! {
    static DEFAULT_STACK_POOL: std::cell::RefCell<Option<StackPool>> = const { std::cell::RefCell::new(None) };
}

#[doc(hidden)]
pub const INVOCATION_OVERHEAD: u64 = 4352;

pub(crate) enum ListReply {
    Int(IntListReply),
    Typed(crate::TypedListReply),
}

type InvocationResult = (
    u32,
    ScalarOutput,
    Option<Box<AotHeap>>,
    Checkpoint,
    FaultStack,
    Option<ListReply>,
    Option<BufferReply>,
    Option<crate::RecordReply>,
);
type ExecutionCoroutine = Coroutine<ResumeCommand, Checkpoint, InvocationResult, PooledStack>;
type ReusableCoroutine = Coroutine<FiberCommand, FiberEvent, (), FiberStack>;

mod abi;
mod callbacks;
mod direct;
mod fibers;
mod initialize;
mod inspect;
mod prepared;
mod task;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod prepared_tests;

pub(crate) use abi::{
    copy_effect_payload_with_target, runtime_checkpoint, runtime_checkpoint_batch,
};
use abi::{new_coroutine, resume_invocation, send_self_reusable, suspend_reusable};
pub(crate) use direct::DirectBatchContext;
use fibers::{ActiveReusableFiber, FiberCommand, FiberEvent, ReusableControl};
pub(crate) use fibers::{PreparedDirect, WorkerFibers};

enum InvocationBackend {
    OneShot(ExecutionCoroutine),
    Reusable(ActiveReusableFiber),
}

// SAFETY: All captured values are `Send`, managed handlers hold no TLS across yields,
// and each suspended coroutine is exclusively owned by one `Invocation`.
unsafe impl Send for InvocationBackend {}

struct Checkpoint {
    remaining_steps: u64,
    heap: Option<HeapStats>,
    effect: Option<Box<ProcessEffect>>,
    yield_requested: Option<Instant>,
}

struct InvocationControl<'scope> {
    yielder: &'scope Yielder<ResumeCommand, Checkpoint>,
    preemption: &'scope PreemptionToken,
    module: Option<&'scope ScalarModule>,
}

pub(crate) struct ProcessEffect {
    pub operation: wings_abi::DecodedEffectOp,
    pub target: i64,
    pub handler: usize,
    pub arguments: MessageArguments,
    pub context: Option<Box<CompletionContext>>,
    pub callback: usize,
    pub timeout_ms: i64,
    pub lists: ListPayload,
    pub bytes: BytePayload,
    pub record: Option<crate::RecordReply>,
}

pub use inspect::{ExecutionFault, ExecutionPhase, ExecutionSnapshot};
pub(crate) use inspect::{InvocationOutcome, ProcessStateMut};
pub(crate) use task::{DirectCall, FiberCall, FirstSliceControl, TaskCallInput};

pub(crate) fn default_stack_pool() -> Result<StackPool, String> {
    DEFAULT_STACK_POOL.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(StackPool::new(64, 2)?);
        }
        Ok(slot.as_ref().expect("initialized stack pool").clone())
    })
}

pub(crate) use initialize::{initialize_direct_with_args, initialize_with_args};

pub(crate) fn run_supervisor_start_direct(
    process: &mut ScalarProcess,
    handler: usize,
    cancellation: &crate::control_flag::FlagWord,
    effect_call: wings_abi::EffectCall,
    effect_data: *mut std::ffi::c_void,
) -> Result<(), String> {
    let stack_limit = crate::native::stack::current_managed_limit()?;
    let entry = *process
        .module
        .inner
        .entries
        .get(handler)
        .ok_or("supervisor start handler index out of range")?;
    let mut context = ScalarContext {
        control: cancellation.as_atomic(),
        remaining_steps: wings_abi::DEFAULT_MAX_STEPS,
        slice_remaining: u64::MAX,
        slow_path: Some(direct::direct_unexpected_slow),
        data: effect_data,
        stack_limit,
        roots: std::ptr::null(),
        heap_call: process
            .heap
            .as_ref()
            .map(|_| crate::aot_heap::heap_call as wings_abi::HeapCall),
        heap_data: process.heap.as_mut().map_or(std::ptr::null_mut(), |heap| {
            std::ptr::from_mut(&mut **heap).cast()
        }),
        heap_slots: std::ptr::null_mut(),
        heap_free_bits: std::ptr::null_mut(),
        heap_capacity: 0,
        heap_free_hint: 0,
        heap_inline_allocs: 0,
        heap_inline_reuses: 0,
        heap_empty_list: 0,
        self_pid: 0,
        effect_call: Some(effect_call),
        output: ScalarOutput::default(),
        fault_stack: wings_abi::FaultStack::default(),
    };
    // SAFETY: `entry` is a validated handler for `process.module` and `context` is valid for this call.
    let status = unsafe {
        AotHeap::sync_to_context_ptr(&mut context);
        let status = wings_abi::call_scalar_entry(entry, process.state, &[], &mut context);
        AotHeap::sync_from_context_ptr(&mut context);
        status
    };
    let status = if context.roots.is_null() {
        status
    } else {
        wings_abi::STATUS_INVALID_ROOT
    };
    if let Err(err) = crate::check_status(status) {
        if let Some(heap) = &mut process.heap {
            heap.rollback_byte_undos();
        }
        process.failed = true;
        return Err(err);
    }
    crate::commit_state(
        process.module.manifest().state,
        &mut process.heap,
        context.output.state,
    )?;
    if let Some(heap) = &mut process.heap {
        heap.commit_byte_undos();
    }
    process.state = context.output.state;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExecutionStatus {
    Suspended,
    Complete(Option<i64>),
    CompleteList(IntListReply),
    CompleteTypedList(crate::TypedListReply),
    CompleteBytes(BytesReply),
    CompleteString(crate::StringReply),
    CompleteRecord(crate::RecordReply),
}

impl ExecutionStatus {
    pub fn into_reply_value(
        self,
        reply_type: Option<wings_abi::ValueType>,
    ) -> Result<Option<ReplyValue>, &'static str> {
        match (self, reply_type) {
            (Self::Suspended, _) => Err("execution is still suspended"),
            (Self::Complete(None), None) => Ok(None),
            (Self::Complete(Some(raw)), Some(ty)) => ReplyValue::from_scalar(ty, raw).map(Some),
            (Self::CompleteList(v), Some(wings_abi::ValueType::ListRef(_))) => {
                Ok(Some(ReplyValue::IntList(v)))
            }
            (
                Self::CompleteTypedList(v),
                Some(wings_abi::ValueType::ListRef(_) | wings_abi::ValueType::MapRef(_)),
            ) => Ok(Some(ReplyValue::TypedList(v))),
            (Self::CompleteBytes(v), Some(wings_abi::ValueType::BytesRef)) => {
                Ok(Some(ReplyValue::Bytes(v)))
            }
            (
                Self::CompleteString(v),
                Some(wings_abi::ValueType::StringRef | wings_abi::ValueType::JsonRef),
            ) => Ok(Some(ReplyValue::String(v))),
            (Self::CompleteRecord(v), Some(wings_abi::ValueType::RecordRef(_))) => {
                Ok(Some(ReplyValue::Record(v)))
            }
            _ => Err("execution reply does not match handler schema"),
        }
    }
}

type EffectAcknowledgement = (u32, i64, Option<Box<[u8]>>);

enum ResumeCommand {
    Run(u64),
    Effect(u32, i64, Option<Box<[u8]>>, u64),
    Cancel,
}

pub struct ScalarExecution<'process> {
    process: &'process mut ScalarProcess,
    invocation: Option<Invocation>,
    last: Option<ExecutionSnapshot>,
}

pub struct ScalarTask {
    invocation: Option<Invocation>,
    process: ScalarProcess,
    last: Option<ExecutionSnapshot>,
    effects_enabled: bool,
}

struct Invocation {
    handler: usize,
    backend: Option<InvocationBackend>,
    snapshot: ExecutionSnapshot,
    effect: Option<Box<ProcessEffect>>,
    acknowledgement: Option<EffectAcknowledgement>,
    preemption: PreemptionToken,
    _charge: Option<Reservation>,
}

impl ScalarProcess {
    pub fn heap_charge_breakdown(&self) -> Option<crate::HeapChargeBreakdown> {
        self.heap.as_deref().map(AotHeap::charge_breakdown)
    }

    pub fn start_controlled(
        &mut self,
        name: &str,
        arguments: &[i64],
        max_steps: u64,
        cancellation: &CancellationToken,
        preemption: &PreemptionToken,
    ) -> Result<ScalarExecution<'_>, String> {
        let handler = self.validate_invocation(name, arguments)?;
        if self.module.manifest().handlers[handler].reply == Some(wings_abi::ValueType::Pid) {
            return Err("Pid reply requires an actor worker or scheduler".into());
        }
        self.start_index(handler, arguments, max_steps, || {
            (cancellation.clone(), preemption.clone())
        })
    }

    pub(crate) fn start_index(
        &mut self,
        handler: usize,
        arguments: &[i64],
        max_steps: u64,
        controls: impl FnOnce() -> (CancellationToken, PreemptionToken),
    ) -> Result<ScalarExecution<'_>, String> {
        let pool = match self.pool.as_ref() {
            Some(pool) => pool.clone(),
            None => default_stack_pool()?,
        };
        let mut empty_bytes = BytePayload::default();
        let invocation = Invocation::new(
            self,
            InvocationOptions {
                handler,
                inline_small: false,
                effects_enabled: false,
            },
            TaskCallInput {
                arguments,
                max_steps,
                lists: ListPayload::empty_ref(),
                bytes: &mut empty_bytes,
            },
            controls,
            &pool,
        )?;
        Ok(ScalarExecution {
            process: self,
            invocation: Some(invocation),
            last: None,
        })
    }

    pub fn start_in_pool(
        &mut self,
        name: &str,
        arguments: &[i64],
        max_steps: u64,
        cancellation: &CancellationToken,
        preemption: &PreemptionToken,
        pool: &StackPool,
    ) -> Result<ScalarExecution<'_>, String> {
        let handler = self.validate_invocation(name, arguments)?;
        if self.module.manifest().handlers[handler].reply == Some(wings_abi::ValueType::Pid) {
            return Err("Pid reply requires an actor worker or scheduler".into());
        }
        let mut empty_bytes = BytePayload::default();
        let invocation = Invocation::new(
            self,
            InvocationOptions {
                handler,
                inline_small: false,
                effects_enabled: false,
            },
            TaskCallInput {
                arguments,
                max_steps,
                lists: ListPayload::empty_ref(),
                bytes: &mut empty_bytes,
            },
            || (cancellation.clone(), preemption.clone()),
            pool,
        )?;
        Ok(ScalarExecution {
            process: self,
            invocation: Some(invocation),
            last: None,
        })
    }
}

enum InvocationArgs {
    Inline([i64; 8], u8),
    Heap(Vec<i64>),
}

impl InvocationArgs {
    fn from_slice(arguments: &[i64], inline_small: bool) -> Result<Self, String> {
        if inline_small && arguments.len() <= 8 {
            let mut inline = [0i64; 8];
            inline[..arguments.len()].copy_from_slice(arguments);
            return Ok(Self::Inline(inline, arguments.len() as u8));
        }
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(arguments.len())
            .map_err(|error| error.to_string())?;
        owned.extend_from_slice(arguments);
        Ok(Self::Heap(owned))
    }

    fn as_mut_slice(&mut self) -> &mut [i64] {
        match self {
            Self::Inline(values, len) => &mut values[..usize::from(*len)],
            Self::Heap(values) => values.as_mut_slice(),
        }
    }
}

struct InvocationOptions {
    handler: usize,
    inline_small: bool,
    effects_enabled: bool,
}

impl Invocation {
    fn new(
        process: &mut ScalarProcess,
        options: InvocationOptions,
        input: TaskCallInput<'_>,
        controls: impl FnOnce() -> (CancellationToken, PreemptionToken),
        pool: &StackPool,
    ) -> Result<Self, String> {
        let InvocationOptions {
            handler,
            inline_small,
            effects_enabled,
        } = options;
        let TaskCallInput {
            arguments,
            max_steps,
            lists,
            bytes,
        } = input;
        process.module.validate_pool(pool)?;
        if process
            .account
            .as_ref()
            .is_some_and(|account| !pool.is_for_process(account))
        {
            return Err(
                "scalar process execution requires its original process-accounted stack pool"
                    .into(),
            );
        }
        if process
            .heap
            .as_ref()
            .is_some_and(|heap| !pool.is_for_process(heap.account()))
        {
            return Err("AOT heap execution requires its process-accounted stack pool".into());
        }
        let charge = reserve_control(pool)?;
        let snapshot = ExecutionSnapshot {
            phase: ExecutionPhase::Ready,
            fault: None,
            max_steps,
            remaining_steps: max_steps,
            heap: process.heap_stats(),
            fault_stack: FaultStack::default(),
        };
        let stack = pool.acquire()?;
        let owned_arguments = InvocationArgs::from_slice(arguments, inline_small)?;
        let (cancellation, preemption) = controls();
        let coroutine = new_coroutine(
            abi::CoroutineSpec {
                entry: process.module.inner.entries[handler],
                state: process.state,
                arguments: owned_arguments,
                max_steps,
                effects_enabled,
                lists: lists.clone(),
                bytes: std::mem::take(bytes),
                module: Some(process.module.clone()),
                handler_index: Some(handler),
                output_types: [
                    process.module.manifest().state,
                    process.module.manifest().handlers[handler]
                        .reply
                        .unwrap_or(wings_abi::ValueType::Unit),
                ],
            },
            &cancellation,
            &preemption,
            stack,
            &mut process.heap,
        )?;
        Ok(Self {
            handler,
            backend: Some(InvocationBackend::OneShot(coroutine)),
            snapshot,
            effect: None,
            acknowledgement: None,
            preemption,
            _charge: charge,
        })
    }
}

pub(super) fn reserve_control(pool: &StackPool) -> Result<Option<Reservation>, String> {
    pool.account()
        .map(|account| {
            if account.level() != ResourceLevel::Process {
                return Err(crate::RuntimeError::StackPoolUnbound.into());
            }
            account
                .reserve_bytes(INVOCATION_OVERHEAD)
                .map_err(String::from)
        })
        .transpose()
}

impl ScalarExecution<'_> {
    pub fn snapshot(&self) -> ExecutionSnapshot {
        self.invocation
            .as_ref()
            .map(|active| active.snapshot)
            .or(self.last)
            .expect("started execution snapshot")
    }

    pub fn resume(&mut self, max_slice_steps: u64) -> Result<ExecutionStatus, String> {
        resume_invocation(
            self.process,
            &mut self.invocation,
            &mut self.last,
            max_slice_steps,
            None,
        )
    }
}

impl Drop for ScalarExecution<'_> {
    fn drop(&mut self) {
        if self.invocation.is_some() {
            self.process.failed = true;
        }
    }
}

impl Drop for Invocation {
    fn drop(&mut self) {
        let Some(backend) = self.backend.as_mut() else {
            return;
        };
        if let InvocationBackend::OneShot(coroutine) = backend
            && coroutine.started()
            && !matches!(
                coroutine.resume(ResumeCommand::Cancel),
                CoroutineResult::Return(_)
            )
        {
            std::process::abort();
        }
    }
}
