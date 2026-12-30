use std::alloc::{GlobalAlloc, Layout, System};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use wings_runtime::{
    CancellationToken, ExecutionFault, ExecutionStatus, FieldType, MessageValue, PreemptionToken,
    RecordHeap, RecordValue, RequestOutcome, ResourceAccount, Resources, ScalarModule,
    ScalarProcess, ScalarTask, Scheduler, SchedulerConfig, SchedulerHandle, SchedulerPid,
    ShadowRoots, StackPool,
};

struct Allocator;

static COUNTDOWN: AtomicUsize = AtomicUsize::new(0);
static MATCH_BYTES: AtomicUsize = AtomicUsize::new(0);
static REMAINING: AtomicUsize = AtomicUsize::new(0);
static INJECTED: AtomicUsize = AtomicUsize::new(0);
static TOTAL_INJECTED: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicIsize = AtomicIsize::new(0);
static TRACE_ENABLED: AtomicBool = AtomicBool::new(false);
static TRACE_LEN: AtomicUsize = AtomicUsize::new(0);
const TRACE_CAPACITY: usize = 64;
static TRACE_SIZES: [AtomicUsize; TRACE_CAPACITY] = [const { AtomicUsize::new(0) }; TRACE_CAPACITY];

#[global_allocator]
static ALLOCATOR: Allocator = Allocator;

fn trace(size: usize) {
    if TRACE_ENABLED.load(Ordering::SeqCst) {
        let index = TRACE_LEN.fetch_add(1, Ordering::SeqCst);
        if index < TRACE_CAPACITY {
            TRACE_SIZES[index].store(size, Ordering::SeqCst);
        }
    }
}

fn trace_start() {
    TRACE_LEN.store(0, Ordering::SeqCst);
    TRACE_ENABLED.store(true, Ordering::SeqCst);
}

fn trace_finish() -> ([usize; TRACE_CAPACITY], usize) {
    TRACE_ENABLED.store(false, Ordering::SeqCst);
    let count = TRACE_LEN.load(Ordering::SeqCst).min(TRACE_CAPACITY);
    let mut sizes = [0usize; TRACE_CAPACITY];
    for (index, slot) in sizes.iter_mut().take(count).enumerate() {
        *slot = TRACE_SIZES[index].load(Ordering::SeqCst);
    }
    (sizes, count)
}

fn reject(size: usize) -> bool {
    if REMAINING.load(Ordering::SeqCst) == 0 {
        return false;
    }
    let expected = MATCH_BYTES.load(Ordering::SeqCst);
    if expected != 0 && expected != size {
        return false;
    }
    let count = COUNTDOWN.load(Ordering::SeqCst);
    if count > 1 {
        COUNTDOWN.store(count - 1, Ordering::SeqCst);
        return false;
    }
    REMAINING.fetch_sub(1, Ordering::SeqCst);
    INJECTED.fetch_add(1, Ordering::SeqCst);
    TOTAL_INJECTED.fetch_add(1, Ordering::SeqCst);
    true
}

// SAFETY: Delegates all allocations to `std::alloc::System` with identical
// arguments or returns null on injected failure without touching existing
// allocations, upholding the `GlobalAlloc` contract.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        trace(layout.size());
        if reject(layout.size()) {
            return std::ptr::null_mut();
        }
        // SAFETY: Caller upholds `GlobalAlloc::alloc` preconditions for `layout`.
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            LIVE.fetch_add(layout.size() as isize, Ordering::SeqCst);
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        trace(layout.size());
        if reject(layout.size()) {
            return std::ptr::null_mut();
        }
        // SAFETY: Caller upholds `GlobalAlloc::alloc_zeroed` preconditions for `layout`.
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            LIVE.fetch_add(layout.size() as isize, Ordering::SeqCst);
        }
        pointer
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        trace(size);
        if reject(size) {
            return std::ptr::null_mut();
        }
        // SAFETY: Caller upholds `GlobalAlloc::realloc` preconditions for
        // `pointer`, `layout`, and `size`.
        let resized = unsafe { System.realloc(pointer, layout, size) };
        if !resized.is_null() {
            LIVE.fetch_add(size as isize - layout.size() as isize, Ordering::SeqCst);
        }
        resized
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::SeqCst);
        // SAFETY: Caller upholds `GlobalAlloc::dealloc` preconditions for
        // `pointer` and `layout`, originally allocated by `System`.
        unsafe { System.dealloc(pointer, layout) };
    }
}

fn arm(index: usize, size: usize, count: usize) {
    assert_eq!(REMAINING.load(Ordering::SeqCst), 0);
    assert!(index > 0 && count > 0);
    COUNTDOWN.store(index, Ordering::SeqCst);
    MATCH_BYTES.store(size, Ordering::SeqCst);
    INJECTED.store(0, Ordering::SeqCst);
    REMAINING.store(count, Ordering::SeqCst);
}

fn disarm(expected: usize) {
    let remaining = REMAINING.swap(0, Ordering::SeqCst);
    assert_eq!(remaining, 0);
    assert_eq!(INJECTED.load(Ordering::SeqCst), expected);
}

fn require_limits() {
    for (resource, maximum) in [(libc::RLIMIT_CPU, 20), (libc::RLIMIT_CORE, 0)] {
        let mut limits = std::mem::MaybeUninit::<libc::rlimit>::uninit();
        // SAFETY: `limits.as_mut_ptr()` points to aligned, writable `libc::rlimit` storage.
        let status = unsafe { libc::getrlimit(resource, limits.as_mut_ptr()) };
        assert_eq!(status, 0);
        // SAFETY: `getrlimit` returned `0` above, initializing `limits`.
        let limits = unsafe { limits.assume_init() };
        assert!(limits.rlim_cur <= maximum);
    }
}

fn limits() -> Resources {
    Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    }
}

fn fixed_heap(accounts: [&ResourceAccount; 3]) {
    let before = accounts.map(ResourceAccount::used);
    // Capacity > 64 keeps both allocation bitmaps out of line, so this loop
    // exercises slots, free bits, schemas and nursery bits separately.
    for index in 1..=4 {
        let live = LIVE.load(Ordering::SeqCst);
        arm(index, 0, 1);
        let result = RecordHeap::new(accounts[2], 128, 4);
        disarm(1);
        let error = result.err().expect("injected heap allocation must fail");
        assert!(!error.is_empty());
        drop(error);
        assert_eq!(accounts.map(ResourceAccount::used), before);
        assert_eq!(LIVE.load(Ordering::SeqCst), live);
    }
    let mut heap = RecordHeap::new(accounts[2], 8, 4).unwrap();
    let layout = heap.register_layout(&[FieldType::Int]).unwrap();
    let reference = heap.allocate(layout, &[RecordValue::Int(7)]).unwrap();
    let before = accounts.map(ResourceAccount::used);
    let live = LIVE.load(Ordering::SeqCst);
    arm(1, 0, 1);
    let result = ShadowRoots::new(&heap, 8);
    disarm(1);
    drop(result.err().expect("injected roots allocation must fail"));
    assert_eq!(accounts.map(ResourceAccount::used), before);
    assert_eq!(LIVE.load(Ordering::SeqCst), live);
    let mut roots = ShadowRoots::new(&heap, 8).unwrap();
    let mut frame = roots.frame();
    frame.push(&heap, reference).unwrap();
    assert_eq!(frame.collect(&mut heap).unwrap().retained, 1);
    assert_eq!(heap.get(reference, 0).unwrap(), RecordValue::Int(7));
}

fn aot_heap(module: &ScalarModule, accounts: [&ResourceAccount; 3], pool: &StackPool) {
    assert_eq!(module.manifest().schemas.records.len(), 1);
    let before = accounts.map(ResourceAccount::used);
    let expect_failure = |index: usize, stack| {
        let live = LIVE.load(Ordering::SeqCst);
        arm(index, 0, 1);
        let result = module.instantiate_with_heap(pool, accounts[2], 8);
        disarm(1);
        drop(
            result
                .err()
                .expect("injected AOT heap allocation must fail"),
        );
        assert_eq!(accounts.map(ResourceAccount::used), before);
        assert_eq!(pool.stats(), stack);
        assert_eq!(LIVE.load(Ordering::SeqCst), live);
    };

    // The first two fallible allocations build the module-shared schema and
    // named-layout tables. Arc's final slice/control-block allocation is
    // infallible initialization, so do not inject it as a recoverable error.
    expect_failure(1, pool.stats());
    expect_failure(2, pool.stats());

    let warm = module.instantiate_with_heap(pool, accounts[2], 8).unwrap();
    drop(warm);
    assert_eq!(accounts.map(ResourceAccount::used), before);

    // Capacity 8 keeps both GC bitmaps inline. Once shared layouts are warm,
    // the remaining fallible allocations are slots and the AOT control block.
    expect_failure(1, pool.stats());
    expect_failure(2, pool.stats());
}

fn invocation(module: &ScalarModule, accounts: [&ResourceAccount; 3], pool: &StackPool) {
    let cancellation = CancellationToken::new_accounted(accounts[2]).unwrap();
    let preemption = PreemptionToken::new_accounted(accounts[2]).unwrap();
    let process = module.instantiate_with_heap(pool, accounts[2], 8).unwrap();
    let mut task = ScalarTask::new(process);
    let handler = module.handler("touch").unwrap();
    let before = accounts.map(ResourceAccount::used);
    let heap = task.heap_stats();
    let stack = pool.stats();
    let live = LIVE.load(Ordering::SeqCst);
    arm(1, std::mem::size_of::<i64>(), 1);
    let result = task.start(&handler, &[1], 4096, &cancellation, &preemption, pool);
    disarm(1);
    drop(result.expect_err("injected invocation argument allocation must fail"));
    assert!(!task.is_active());
    assert_eq!(task.heap_stats(), heap);
    assert_eq!(accounts.map(ResourceAccount::used), before);
    assert_eq!(pool.stats(), stack);
    assert_eq!(LIVE.load(Ordering::SeqCst), live);
    task.start(&handler, &[1], 4096, &cancellation, &preemption, pool)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        assert!(Instant::now() < deadline);
        match task.resume(64).unwrap() {
            ExecutionStatus::Suspended => {}
            ExecutionStatus::Complete(Some(value)) => {
                assert_eq!(value, 8);
                break;
            }
            unexpected => panic!("unexpected invocation outcome {unexpected:?}"),
        }
    }
}

fn wait_idle(handle: &SchedulerHandle, pid: SchedulerPid, deadline: Instant) {
    while handle.snapshot(pid).unwrap().owner.is_some() {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}

fn managed_buffer(module: &ScalarModule, tenant: &ResourceAccount, failures: usize) {
    let before = tenant.used();
    let scheduler = Scheduler::new(
        tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 2,
            requests: 4,
            slice_steps: 64,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let failing = handle.spawn_with_heap(module, limits(), 8).unwrap();
    let healthy = handle.spawn_with_heap(module, limits(), 8).unwrap();
    let replace = module.handler("replace").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let old = handle.byte_state_snapshot(failing).unwrap().unwrap();
    assert_eq!(old.length, 256);
    assert_eq!(&old.prefix[..8], &7i64.to_be_bytes());
    arm(1, 65536, failures);
    let mut request = handle
        .request(failing, &replace, &[65536], 4096, Duration::from_secs(3))
        .unwrap();
    let outcome = request.wait(Duration::from_secs(3)).unwrap();
    disarm(failures);
    drop(request);
    if failures == 1 {
        assert_eq!(outcome, Some(RequestOutcome::Reply(65536)));
        wait_idle(&handle, failing, deadline);
        let state = handle.byte_state_snapshot(failing).unwrap().unwrap();
        assert_eq!(state.length, 65536);
        assert_eq!(state.prefix, [9; 32]);
    } else {
        assert_eq!(outcome, Some(RequestOutcome::Failed));
        let exit = loop {
            if let Some(exit) = handle.last_exit() {
                break exit;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        };
        assert_eq!(exit.pid, failing);
        assert_eq!(
            exit.execution.unwrap().fault,
            Some(ExecutionFault::HeapExhausted)
        );
        let state = exit.byte_state.unwrap();
        assert_eq!(state.length, old.length);
        assert_eq!(state.prefix, old.prefix);
        while handle.metrics().live_actors != 1 {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }
    let mut request = handle
        .request(
            healthy,
            &module.handler("touch").unwrap(),
            &[1],
            4096,
            Duration::from_secs(3),
        )
        .unwrap();
    assert_eq!(
        request.wait(Duration::from_secs(3)).unwrap(),
        Some(RequestOutcome::Reply(8))
    );
    drop(request);
    wait_idle(&handle, healthy, deadline);
    assert_eq!(
        handle.byte_state_snapshot(healthy).unwrap().unwrap().length,
        256
    );
    drop(handle);
    drop(scheduler);
    assert_eq!(tenant.used(), before);
}

fn host_payload(module: &ScalarModule, accounts: [&ResourceAccount; 3]) {
    let scheduler = Scheduler::new(
        accounts[1],
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: 2,
            slice_steps: 64,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let pid = handle.spawn_with_heap(module, limits(), 8).unwrap();
    let handler = module.handler("echo").unwrap();
    let payload = vec![5; 65536];
    let before = accounts.map(ResourceAccount::used);
    let snapshot = handle.byte_state_snapshot(pid).unwrap();
    let live = LIVE.load(Ordering::SeqCst);
    arm(1, 65536, 1);
    let result = handle.request_values(
        pid,
        &handler,
        &[MessageValue::Bytes(&payload)],
        4096,
        Duration::from_secs(3),
    );
    disarm(1);
    let _ = result.err().expect("injected host payload copy must fail");
    assert_eq!(accounts.map(ResourceAccount::used), before);
    assert_eq!(handle.snapshot(pid).unwrap().queued, 0);
    assert_eq!(handle.byte_state_snapshot(pid).unwrap(), snapshot);
    assert_eq!(LIVE.load(Ordering::SeqCst), live);
    let mut request = handle
        .request_values(
            pid,
            &handler,
            &[MessageValue::Bytes(&payload)],
            4096,
            Duration::from_secs(3),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    assert_eq!(
        request.wait(Duration::from_secs(3)).unwrap(),
        Some(RequestOutcome::Reply(65536))
    );
    drop(request);
    wait_idle(&handle, pid, deadline);
    let state = handle.byte_state_snapshot(pid).unwrap().unwrap();
    assert_eq!(state.length, 65536);
    assert_eq!(state.prefix, [5; 32]);
    drop(scheduler);
}

fn reply_payload(module: &ScalarModule, tenant: &ResourceAccount) {
    let before = tenant.used();
    let scheduler = Scheduler::new(
        tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: 2,
            slice_steps: 64,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let pid = handle.spawn_with_heap(module, limits(), 8).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let replace = module.handler("replace").unwrap();
    let mut grow = handle
        .request(pid, &replace, &[4096], 4096, Duration::from_secs(3))
        .unwrap();
    assert_eq!(
        grow.wait(Duration::from_secs(3)).unwrap(),
        Some(RequestOutcome::Reply(4096))
    );
    drop(grow);
    wait_idle(&handle, pid, deadline);
    let old = handle.byte_state_snapshot(pid).unwrap();
    assert_eq!(old.as_ref().unwrap().length, 4096);
    let reply_candidate = module.handler("reply_candidate").unwrap();
    // The in-place update records byte undo and forbids zero-copy reply
    // sharing. Fail both the copy allocation and its spare-eviction retry.
    arm(1, 4096, 2);
    let mut request = handle
        .request(pid, &reply_candidate, &[], 4096, Duration::from_secs(3))
        .unwrap();
    let outcome = request.wait(Duration::from_secs(3)).unwrap();
    disarm(2);
    drop(request);
    assert_eq!(outcome, Some(RequestOutcome::Failed));
    let exit = loop {
        if let Some(exit) = handle.last_exit() {
            break exit;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    };
    assert_eq!(
        exit.execution.unwrap().fault,
        Some(ExecutionFault::HeapExhausted)
    );
    assert_eq!(exit.byte_state, old);
    drop(handle);
    drop(scheduler);
    assert_eq!(tenant.used(), before);
}

const MAP_KEYS: [i64; 9] = [6, 29, 38, 103, 131, 149, 155, 160, 164];
const MAP_UPDATE_REPLY: i64 = 38 * 1_000_000 + 3800 * 1000 + 1;

fn map_base_entries() -> Vec<(i64, i64)> {
    MAP_KEYS.iter().map(|&key| (key, key)).collect()
}

fn map_updated_entries() -> Vec<(i64, i64)> {
    let mut entries: Vec<(i64, i64)> = MAP_KEYS
        .iter()
        .map(|&key| (key, if key == 38 { 3800 } else { key }))
        .collect();
    entries.push((1, 1));
    entries.sort_unstable();
    entries
}

fn committed_maps(process: &ScalarProcess) -> Vec<(usize, Vec<(i64, i64)>)> {
    process
        .committed_map_entries()
        .into_iter()
        .map(|(field, mut entries)| {
            entries.sort_unstable();
            (field, entries)
        })
        .collect()
}

fn run_map_handler(
    process: &mut ScalarProcess,
    name: &str,
    cancellation: &CancellationToken,
    preemption: &PreemptionToken,
) -> Result<Option<i64>, String> {
    let mut execution = process.start_controlled(name, &[], 4096, cancellation, preemption)?;
    loop {
        match execution.resume(u64::MAX)? {
            ExecutionStatus::Complete(reply) => return Ok(reply),
            ExecutionStatus::Suspended => {}
            other => panic!("unexpected map handler outcome {other:?}"),
        }
    }
}

fn prepared_map_process(
    module: &ScalarModule,
    account: &ResourceAccount,
    pool: &StackPool,
    cancellation: &CancellationToken,
    preemption: &PreemptionToken,
) -> ScalarProcess {
    let mut process = module.instantiate_with_heap(pool, account, 32).unwrap();
    assert_eq!(
        run_map_handler(&mut process, "prepare", cancellation, preemption).unwrap(),
        Some(909)
    );
    process
}

fn map_allocation_failures(
    module: &ScalarModule,
    accounts: [&ResourceAccount; 3],
    pool: &StackPool,
) {
    let cancellation = CancellationToken::default();
    let preemption = PreemptionToken::default();
    let account = accounts[2];
    let baseline = accounts.map(ResourceAccount::used);
    {
        let mut warm = prepared_map_process(module, account, pool, &cancellation, &preemption);
        assert_eq!(
            committed_maps(&warm),
            vec![(0, map_base_entries()), (1, map_base_entries())]
        );
        assert_eq!(
            run_map_handler(&mut warm, "check", &cancellation, &preemption).unwrap(),
            Some(38 * 1_000_000 + 38 * 1000 - 1)
        );
        assert_eq!(
            run_map_handler(&mut warm, "update", &cancellation, &preemption).unwrap(),
            Some(MAP_UPDATE_REPLY)
        );
        assert_eq!(
            committed_maps(&warm),
            vec![(0, map_base_entries()), (1, map_updated_entries())]
        );
        drop(warm);
    }
    assert_eq!(accounts.map(ResourceAccount::used), baseline);
    let live = LIVE.load(Ordering::SeqCst);

    // Determine the target operation's allocation sequence with tracing enabled.
    let mut process = prepared_map_process(module, account, pool, &cancellation, &preemption);
    assert_eq!(
        committed_maps(&process),
        vec![(0, map_base_entries()), (1, map_base_entries())]
    );
    assert_eq!(
        run_map_handler(&mut process, "check", &cancellation, &preemption).unwrap(),
        Some(38 * 1_000_000 + 38 * 1000 - 1)
    );
    trace_start();
    let reply = run_map_handler(&mut process, "update", &cancellation, &preemption).unwrap();
    let (sequence, sequence_len) = trace_finish();
    assert_eq!(reply, Some(MAP_UPDATE_REPLY));
    assert_eq!(
        committed_maps(&process),
        vec![(0, map_base_entries()), (1, map_updated_entries())]
    );
    assert_eq!(
        run_map_handler(&mut process, "check", &cancellation, &preemption).unwrap(),
        Some(MAP_UPDATE_REPLY)
    );
    drop(process);
    assert_eq!(LIVE.load(Ordering::SeqCst), live);
    assert_eq!(accounts.map(ResourceAccount::used), baseline);
    assert_eq!(
        &sequence[..sequence_len],
        &[80, 96, 184],
        "map allocation sequence {sequence:?}"
    );

    // Fail each allocation in the target sequence once, confirming the hit.
    let mut recovered = 0usize;
    for index in 0..sequence_len {
        let live = LIVE.load(Ordering::SeqCst);
        let mut process = prepared_map_process(module, account, pool, &cancellation, &preemption);
        arm(index + 1, 0, 1);
        let result = run_map_handler(&mut process, "update", &cancellation, &preemption);
        disarm(1);
        match result {
            Ok(Some(reply)) => {
                assert_eq!(reply, MAP_UPDATE_REPLY);
                assert_eq!(
                    committed_maps(&process),
                    vec![(0, map_base_entries()), (1, map_updated_entries())],
                    "fallback success at allocation {}",
                    index + 1
                );
                assert_eq!(
                    run_map_handler(&mut process, "check", &cancellation, &preemption).unwrap(),
                    Some(MAP_UPDATE_REPLY)
                );
                recovered += 1;
            }
            Ok(other) => panic!("unexpected reply {other:?} at allocation {}", index + 1),
            Err(error) => {
                assert!(!error.is_empty());
                assert_eq!(
                    committed_maps(&process),
                    vec![(0, map_base_entries()), (1, map_base_entries())],
                    "terminal failure at allocation {}",
                    index + 1
                );
            }
        }
        drop(process);
        assert_eq!(
            LIVE.load(Ordering::SeqCst),
            live,
            "leak at allocation {}",
            index + 1
        );
        assert_eq!(
            accounts.map(ResourceAccount::used),
            baseline,
            "account leak at allocation {}",
            index + 1
        );
        let mut follow = prepared_map_process(module, account, pool, &cancellation, &preemption);
        assert_eq!(
            run_map_handler(&mut follow, "update", &cancellation, &preemption).unwrap(),
            Some(MAP_UPDATE_REPLY)
        );
        assert_eq!(
            run_map_handler(&mut follow, "check", &cancellation, &preemption).unwrap(),
            Some(MAP_UPDATE_REPLY)
        );
        drop(follow);
        assert_eq!(LIVE.load(Ordering::SeqCst), live);
        assert_eq!(accounts.map(ResourceAccount::used), baseline);
    }
    assert_eq!(recovered, sequence_len);

    // Exhaust the bounded retries for each node size to force terminal failure.
    let mut terminal = 0usize;
    for (size, count) in [(80usize, 2usize), (96, 3), (184, 3)] {
        let live = LIVE.load(Ordering::SeqCst);
        let mut process = prepared_map_process(module, account, pool, &cancellation, &preemption);
        arm(1, size, count);
        let result = run_map_handler(&mut process, "update", &cancellation, &preemption);
        disarm(count);
        let error = result.expect_err("exhausted map allocation retries must fail");
        assert!(!error.is_empty());
        drop(error);
        assert_eq!(
            committed_maps(&process),
            vec![(0, map_base_entries()), (1, map_base_entries())],
            "terminal failure for size {size}"
        );
        drop(process);
        assert_eq!(LIVE.load(Ordering::SeqCst), live, "leak for size {size}");
        assert_eq!(
            accounts.map(ResourceAccount::used),
            baseline,
            "account leak for size {size}"
        );
        let mut follow = prepared_map_process(module, account, pool, &cancellation, &preemption);
        assert_eq!(
            run_map_handler(&mut follow, "update", &cancellation, &preemption).unwrap(),
            Some(MAP_UPDATE_REPLY)
        );
        assert_eq!(
            run_map_handler(&mut follow, "check", &cancellation, &preemption).unwrap(),
            Some(MAP_UPDATE_REPLY)
        );
        drop(follow);
        assert_eq!(LIVE.load(Ordering::SeqCst), live);
        assert_eq!(accounts.map(ResourceAccount::used), baseline);
        terminal += 1;
    }
    assert_eq!(terminal, 3);
}

fn module_loading(directory: &Path, accounts: [&ResourceAccount; 3]) -> ScalarModule {
    let canonical = directory.canonicalize().unwrap();
    let requested = canonical.as_os_str().len();
    assert!(requested > 0);
    drop(canonical);
    let before = accounts.map(ResourceAccount::used);
    let live = LIVE.load(Ordering::SeqCst);
    arm(1, requested, 1);
    // SAFETY: `directory` is the trusted `--trusted` CLI artifact and remains
    // unmodified while `load_accounted` runs under injected allocation failure.
    let result = unsafe { ScalarModule::load_accounted(directory, accounts[0]) };
    disarm(1);
    let error = result
        .err()
        .expect("injected module path storage allocation must fail");
    assert_eq!(error, "module path storage allocation failed");
    drop(error);
    assert_eq!(accounts.map(ResourceAccount::used), before);
    assert_eq!(LIVE.load(Ordering::SeqCst), live);
    // SAFETY: `directory` is the trusted `--trusted` CLI artifact and remains
    // unmodified while loaded into `accounts[0]`.
    unsafe { ScalarModule::load_accounted(directory, accounts[0]) }.unwrap()
}

fn main() {
    require_limits();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    assert!(arguments.len() == 4 && arguments[0] == "--trusted" && arguments[2] == "--maps");
    let runtime = ResourceAccount::runtime_accounted(limits()).unwrap();
    let bootstrap = runtime.used();
    let tenant = runtime.tenant_accounted(limits()).unwrap();
    let account = tenant.process_accounted(limits()).unwrap();
    let accounts = [&runtime, &tenant, &account];
    let account_baselines = accounts.map(ResourceAccount::used);
    fixed_heap(accounts);
    let module = module_loading(Path::new(&arguments[1]), accounts);
    // SAFETY: `arguments[3]` is the trusted `--maps` Wings artifact passed on
    // the CLI and remains unchanged during validation and loading.
    let map_module =
        unsafe { ScalarModule::load_accounted(Path::new(&arguments[3]), accounts[0]) }.unwrap();
    let pool = StackPool::new_accounted(&tenant, 1, 1).unwrap();
    let bound = pool.for_process(&account).unwrap();
    aot_heap(&module, accounts, &bound);
    invocation(&module, accounts, &bound);
    managed_buffer(&module, &tenant, 1);
    managed_buffer(&module, &tenant, 2);
    host_payload(&module, accounts);
    reply_payload(&module, &tenant);
    map_allocation_failures(&map_module, accounts, &bound);
    drop((bound, pool, module, map_module));
    assert_eq!(accounts.map(ResourceAccount::used), account_baselines);
    drop((account, tenant));
    assert_eq!(runtime.used(), bootstrap);
    assert_eq!(TOTAL_INJECTED.load(Ordering::SeqCst), 28);
    println!(
        "{}",
        json!({
            "status": "ok", "fixed_heap_failures": 4, "root_failures": 1,
            "module_path_failures": 1,
            "aot_heap_failures": 4, "invocation_failures": 1, "managed_recovered_failures": 1,
            "managed_terminal_failures": 2, "healthy_replies": 2, "invocation_retry_value": 8,
            "host_payload_failures": 1, "reply_payload_failures": 2,
            "map_allocation_sequence": [80, 96, 184],
            "map_recovered_failures": 3, "map_terminal_failures": 3,
            "total_injected_failures": TOTAL_INJECTED.load(Ordering::SeqCst),
            "resources_released": true, "bootstrap_bytes": bootstrap.bytes,
            "remaining_bytes": runtime.used().bytes, "metric": "rust_requested_storage_not_rss_or_complete_resource_acceptance"
        })
    );
}
