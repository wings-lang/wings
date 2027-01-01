use super::*;
use crate::Resources;
use wings_abi::{HEAP_COLLECT, HEAP_EMPTY_INTS, HEAP_PREPEND_INT, HEAP_TAIL_INTS};

mod crypto;
mod fast_paths;
mod string_ranges;
mod typed_transfer_matrix;

fn named_fixture(records: &[wings_abi::RecordSchema]) -> (ResourceAccount, Box<AotHeap>) {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    (
        runtime,
        AotHeap::new_with_records(&account, 16, records).unwrap(),
    )
}

fn raw_bytes(heap: &mut AotHeap, data: &[u8]) -> u64 {
    let mut buffer = heap.heap.prepare_bytes(data.len()).unwrap();
    buffer.as_mut_vec().extend_from_slice(data);
    heap.heap
        .allocate_bytes_chunk(&mut Some(buffer), &mut 0)
        .unwrap()
        .unwrap()
        .encoded()
}

fn fixture(capacity: usize) -> (ResourceAccount, Box<AotHeap>) {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let records = [wings_abi::RecordSchema {
        name: "Box".into(),
        fields: vec![("value".into(), wings_abi::ValueType::Int)],
    }];
    (
        runtime,
        AotHeap::new_with_records(&account, capacity, &records).unwrap(),
    )
}

fn context(heap: &mut AotHeap, flag: &std::sync::atomic::AtomicU32) -> ScalarContext {
    ScalarContext {
        control: flag,
        remaining_steps: 4096,
        slice_remaining: 1,
        slow_path: Some(collect_on_resume),
        data: std::ptr::null_mut(),
        stack_limit: 0,
        roots: std::ptr::null(),
        heap_call: None,
        heap_data: std::ptr::from_mut(heap).cast(),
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
    }
}

fn rebind_heap(context: &mut ScalarContext, heap: &mut AotHeap) {
    context.heap_data = std::ptr::from_mut(heap).cast();
}

unsafe extern "C" fn collect_on_resume(pointer: *mut ScalarContext) -> u32 {
    // SAFETY: `runtime_checkpoint` invokes `slow_path` with a valid, exclusive `ScalarContext`.
    let context = unsafe { &mut *pointer };
    // SAFETY: Test binds `context.heap_data` to a live `AotHeap` exclusively accessible here.
    let heap = unsafe { &mut *context.heap_data.cast::<AotHeap>() };
    // SAFETY: `context.roots` is null or points to a valid stack `ShadowFrame` chain.
    if unsafe { heap.collect(context.roots) }.is_err() {
        return STATUS_INVALID_ROOT;
    }
    context.slice_remaining = 1;
    STATUS_OK
}

unsafe extern "C" fn resume_one_step(pointer: *mut ScalarContext) -> u32 {
    // SAFETY: `runtime_checkpoint` invokes `slow_path` with a valid, exclusive `ScalarContext`.
    unsafe { (*pointer).slice_remaining = 1 };
    STATUS_OK
}

unsafe fn bytes(context: &mut ScalarContext, operation: u32, arguments: [i64; 3]) -> (u32, u64) {
    let mut output = 79;
    // SAFETY: Caller upholds valid `context` (`heap_data`, `control`, `roots`); `arguments` and `output` are live stack slots.
    let status = unsafe {
        heap_call(
            context,
            operation,
            arguments.as_ptr() as usize as u64,
            &mut output,
        )
    };
    (status, output)
}

mod byte_ops;
mod collection;
mod imports;
mod layouts;
mod list_roots;
mod payloads;
mod shared_values;
mod string_operations;
