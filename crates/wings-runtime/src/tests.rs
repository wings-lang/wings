//! Runtime unit tests use small trusted Rust ABI entries, not generated native code.
//! Compiler safepoint coverage and real AOT execution remain in verify_scalar_aot.py.
use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;

use wings_abi::{
    SCALAR_ABI_VERSION, STATUS_BUDGET_EXHAUSTED, STATUS_CANCELLED, STATUS_DIVISION_BY_ZERO,
    STATUS_INVALID_CONTROL, STATUS_OK, STATUS_OVERFLOW, ScalarContext, ScalarEntry, ScalarOutput,
    ValueType,
};
use wings_artifact::{FORMAT_VERSION, Handler, Manifest};

use crate::module::ModuleData;
use crate::*;

pub(crate) mod async_io;
mod async_io_cancel;
mod batch7_runtime;
mod bytes_replies;
mod chunked_ops;
mod core_internals;
mod cross_actor_schemas;
mod direct_inline_effect;
mod io_buf_tcp;
mod limit_diagnostics;
mod list_replies;
mod map_transfers;
mod named_record_replies;
mod persistent_state;
mod preemption;
mod primitives;
mod request_context;
mod scheduler;
mod scheduler_scale;
mod shared_scalar_map;
mod spawn_and_lists;
mod stack_boundary;
mod string_replies;
mod string_values;
mod supervisor_declarative;
mod transfer_budgets;
mod transfer_budgets_io;
mod virtual_time;

fn limits(bytes: u64) -> Resources {
    Resources {
        bytes,
        processes: 16,
        messages: 16,
        requests: 16,
    }
}

fn accounts() -> [ResourceAccount; 3] {
    let runtime = ResourceAccount::runtime(limits(16 << 20));
    let tenant = runtime.tenant(limits(16 << 20)).unwrap();
    let process = tenant.process(limits(8 << 20)).unwrap();
    [runtime, tenant, process]
}

unsafe extern "C" fn initialize(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext` for this initializer invocation.
    unsafe { (*context).output = ScalarOutput { state: 0, reply: 0 } };
    STATUS_OK
}

// Keep all failure paths non-panicking: unwinding across ScalarEntry is forbidden.
unsafe fn checkpoint(context: *mut ScalarContext) -> u32 {
    // SAFETY: Caller passes the runtime's valid, unaliased `ScalarContext` for this invocation.
    let context = unsafe { &mut *context };
    loop {
        // SAFETY: Runtime populates `context.control` with a live `AtomicU32` for this execution.
        let control = unsafe { &*context.control };
        let flags = control.load(Ordering::SeqCst);
        if (flags & wings_abi::CONTROL_CANCELLED) != 0 {
            return STATUS_CANCELLED;
        }
        if context.remaining_steps == 0 {
            return STATUS_BUDGET_EXHAUSTED;
        }
        if context.slice_remaining == 0 || (flags & wings_abi::CONTROL_YIELD_REQUESTED) != 0 {
            let Some(slow_path) = context.slow_path else {
                return STATUS_INVALID_CONTROL;
            };
            // SAFETY: Reborrowing `context` as `*mut ScalarContext` yields exclusive access to `slow_path`.
            let status = unsafe { slow_path(context) };
            if status != STATUS_OK {
                return status;
            }
            continue;
        }
        context.remaining_steps -= 1;
        context.slice_remaining -= 1;
        return STATUS_OK;
    }
}

unsafe extern "C" fn increment(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    for _ in 0..4 {
        // SAFETY: `context` is the runtime's live `ScalarContext` for this handler invocation.
        let status = unsafe { checkpoint(context) };
        if status != STATUS_OK {
            return status;
        }
    }
    // SAFETY: Runtime passes a 1-element `args` array matching `"Bump"`/`"Add"` manifest parameters.
    let delta = unsafe { *args };
    let Some(next) = state.checked_add(delta) else {
        return STATUS_OVERFLOW;
    };
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state: next,
            reply: next,
        }
    };
    STATUS_OK
}

unsafe extern "C" fn add(
    state: i64,
    a0: i64,
    a1: i64,
    a2: i64,
    args: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Forwards the runtime-provided ABI arguments and `ScalarContext` to `increment`.
    let status = unsafe { increment(state, a0, a1, a2, args, context) };
    if status == STATUS_OK {
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe { ((*context).output).reply = 0 };
    }
    status
}

unsafe extern "C" fn get(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: `context` is the runtime's live `ScalarContext` for this handler invocation.
    let status = unsafe { checkpoint(context) };
    if status == STATUS_OK {
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput {
                state,
                reply: state,
            }
        };
    }
    status
}

unsafe extern "C" fn unit(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: `context` is the runtime's live `ScalarContext` for this handler invocation.
    let status = unsafe { checkpoint(context) };
    if status == STATUS_OK {
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe { (*context).output = ScalarOutput { state, reply: 0 } };
    }
    status
}

unsafe extern "C" fn fail(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // Even candidate output from a failed trusted entry must not be committed.
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state: 99,
            reply: 99,
        }
    };
    STATUS_DIVISION_BY_ZERO
}

unsafe extern "C" fn invalid_output(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe { (*context).output = ScalarOutput { state: 2, reply: 2 } };
    STATUS_OK
}

pub(crate) unsafe extern "C" fn list_reply(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext`; `encoded` is a writable output slot.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let mut encoded = 0;
        let status = heap_call(context, wings_abi::HEAP_EMPTY_INTS, 0, &mut encoded);
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state,
            reply: encoded as i64,
        };
    }
    STATUS_OK
}

pub(crate) unsafe extern "C" fn list_completion(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid `ScalarContext` and 3-word reply completion `arguments`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let mut empty = 0;
        let status = heap_call(
            context,
            wings_abi::HEAP_IS_EMPTY_INTS,
            *arguments.add(2) as u64,
            &mut empty,
        );
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state: *arguments.add(1) * 100 + 1 - empty as i64,
            reply: 0,
        };
    }
    STATUS_OK
}

pub(crate) unsafe extern "C" fn bytes_reply(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext` for this invocation.
    let Some(call) = (unsafe { (*context).heap_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    let scratch = [0i64; 3];
    let mut reference = 0;
    // SAFETY: `context` is valid, `scratch` is a stack `[i64; 3]`, and `reference` is writable.
    let status = unsafe {
        call(
            context,
            wings_abi::HEAP_FILL_BYTES,
            scratch.as_ptr() as usize as u64,
            &mut reference,
        )
    };
    if status == STATUS_OK {
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput {
                state,
                reply: reference as i64,
            }
        };
    }
    status
}

pub(crate) unsafe extern "C" fn string_reply(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext` for this invocation.
    let Some(call) = (unsafe { (*context).heap_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    let scratch = [b"".as_ptr() as usize as i64, 0, 0];
    let mut reference = 0;
    // SAFETY: `context` is valid, `scratch` holds an empty static UTF-8 slice, and `reference` is writable.
    let status = unsafe {
        call(
            context,
            wings_abi::HEAP_STRING_LITERAL,
            scratch.as_ptr() as usize as u64,
            &mut reference,
        )
    };
    if status == STATUS_OK {
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput {
                state,
                reply: reference as i64,
            };
        }
    }
    status
}

pub(crate) unsafe extern "C" fn string_completion(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext` for this invocation.
    let Some(call) = (unsafe { (*context).heap_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    // SAFETY: Reply completion handlers always receive 3 words `(id, status, value)`.
    let value = unsafe { *arguments.add(2) };
    let scratch = [value, 0, 0];
    let mut length = 0;
    // SAFETY: `context` is valid, `scratch` is a stack `[i64; 3]`, and `length` is writable.
    let status = unsafe {
        call(
            context,
            wings_abi::HEAP_STRING_LEN,
            scratch.as_ptr() as usize as u64,
            &mut length,
        )
    };
    if status == STATUS_OK {
        // SAFETY: `context` is writable and `arguments[1]` is the completion status word.
        unsafe {
            (*context).output = ScalarOutput {
                state: *arguments.add(1) * 100 + length as i64,
                reply: 0,
            };
        }
    }
    status
}

pub(crate) fn copied_string_reply(account: &ResourceAccount, text: &str) -> StringReply {
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = ScalarContext {
        control: &flag,
        remaining_steps: 4096,
        slice_remaining: 4096,
        slow_path: None,
        data: std::ptr::null_mut(),
        stack_limit: 0,
        roots: std::ptr::null(),
        heap_call: None,
        heap_data: std::ptr::null_mut(),
        heap_slots: std::ptr::null_mut(),
        heap_free_bits: std::ptr::null_mut(),
        heap_capacity: 0,
        heap_free_hint: 0,
        heap_inline_allocs: 0,
        heap_inline_reuses: 0,
        heap_empty_list: 0,
        self_pid: 0,
        effect_call: None,
        output: wings_abi::ScalarOutput::default(),
        fault_stack: wings_abi::FaultStack::default(),
    };
    let mut payload = crate::message_values::BytePayload::new(account, 1, text.len()).unwrap();
    payload.string_mask = 1;
    payload.data.extend_from_slice(text.as_bytes());
    StringReply::from_payload(account, payload, &mut context).unwrap()
}

pub(crate) unsafe extern "C" fn bytes_completion(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext` for this invocation.
    let Some(call) = (unsafe { (*context).heap_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    // SAFETY: Reply completion handlers always receive 3 words `(id, status, value)`.
    let value = unsafe { *arguments.add(2) };
    let scratch = [value, 0, 0];
    let mut length = 0;
    // SAFETY: `context` is valid, `scratch` is a stack `[i64; 3]`, and `length` is writable.
    let status = unsafe {
        call(
            context,
            wings_abi::HEAP_BYTES_LEN,
            scratch.as_ptr() as usize as u64,
            &mut length,
        )
    };
    if status == STATUS_OK {
        // SAFETY: `context` is writable and `arguments[1]` is the completion status word.
        unsafe {
            (*context).output = ScalarOutput {
                state: *arguments.add(1) * 100 + length as i64,
                reply: 0,
            }
        };
    }
    status
}

pub(crate) fn module() -> ScalarModule {
    let p = |ty| vec![("value".into(), ty)];
    let handlers = [
        ("Add", p(ValueType::Int), None, add as ScalarEntry),
        (
            "Bump",
            p(ValueType::Int),
            Some(ValueType::Int),
            increment as ScalarEntry,
        ),
        ("Get", vec![], Some(ValueType::Int), get as ScalarEntry),
        ("Ack", vec![], Some(ValueType::Unit), unit as ScalarEntry),
        ("Fail", vec![], None, fail as ScalarEntry),
        (
            "FailRequest",
            vec![],
            Some(ValueType::Int),
            fail as ScalarEntry,
        ),
        ("Bool", p(ValueType::Bool), None, unit as ScalarEntry),
        ("Unit", p(ValueType::Unit), None, unit as ScalarEntry),
    ];
    let manifest = Manifest {
        schemas: wings_abi::TypeSchemas::default(),
        init_parameters: Vec::new(),
        init_source_parameters: None,
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "RuntimeFixture".into(),
        state: ValueType::Int,
        handlers: handlers
            .iter()
            .map(|(name, parameters, reply, _)| Handler {
                public: true,
                source_line: Some(7),
                name: (*name).into(),
                kind: reply.map_or(wings_abi::HandlerKind::Message, |_| {
                    wings_abi::HandlerKind::Request
                }),
                parameters: parameters.clone(),
                reply: *reply,
                source_parameters: None,
                context: Vec::new(),
                completion: None,
            })
            .collect(),
        uses_heap: false,
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
    };
    manifest.validate().unwrap();
    ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: initialize,
            entries: handlers.into_iter().map(|(_, _, _, entry)| entry).collect(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            type_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}

mod execution_tasks;
mod instances;
