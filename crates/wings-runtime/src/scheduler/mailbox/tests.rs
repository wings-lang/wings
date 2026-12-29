use super::*;
use crate::RequestOutcome;
use std::sync::{Arc, Barrier};

#[test]
fn batch_publishes_a_prefix_and_rejects_invalid_rows_before_admission() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 128,
        requests: 16,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            capacity: 4,
            requests: 8,
            ..Default::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let add = module.handler("Add").unwrap();
    let pid = handle.spawn(&module, limits).unwrap();
    let boolean = module.handler("Bool").unwrap();
    assert!(handle.send_batch::<1>(pid, &add, &[], 64).is_err());
    assert!(handle.send_batch(pid, &add, &[[1]; 9], 64).is_err());
    assert!(handle.send_batch(pid, &add, &[[1; 5]], 64).is_err());
    assert!(handle.send_batch(pid, &boolean, &[[1], [2]], 64).is_err());
    let small = handle
        .spawn(
            &module,
            Resources {
                messages: 2,
                ..limits
            },
        )
        .unwrap();
    assert!(handle.send_batch(small, &add, &[[1]; 3], 64).is_err());
    assert_eq!(handle.send_batch(pid, &add, &[[1]; 3], 64).unwrap(), 3);
    assert_eq!(handle.send_batch(pid, &add, &[[2]; 8], 64).unwrap(), 5);
    assert_eq!(handle.send_batch(pid, &add, &[[2]; 3], 64).unwrap(), 3);
    let timeout = Duration::from_secs(5);
    let mut check = handle
        .request(pid, &module.handler("Get").unwrap(), &[], 64, timeout)
        .unwrap();
    assert_eq!(
        check.wait(timeout).unwrap(),
        Some(RequestOutcome::Reply(19))
    );
    drop((check, handle, scheduler, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scalar_send_refunds_closed_and_failed_chunk_reservations() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 128,
        requests: 16,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(&tenant, SchedulerConfig::default()).unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let add = module.handler("Add").unwrap();
    let process = Resources {
        bytes: 1 << 20,
        ..limits
    };
    let pid = handle.spawn(&module, process).unwrap();
    {
        let state = handle.shared.lock();
        let actor = state.actor(handle.shared.identity, pid).unwrap();
        let mailbox = &actor.mailbox;
        let accounts = [actor.account(), &tenant, &runtime];
        let baseline = accounts.map(ResourceAccount::used);
        let closed = AtomicBool::new(true);
        let send = |row: &[i64]| mailbox.try_send_scalar(&closed, &add, row, 64);
        let values = [i64::MIN, 0, 1, i64::MAX, -7];
        for len in 0..=values.len() {
            assert_eq!(send(&values[..len]).unwrap(), None);
            assert_eq!(accounts.map(ResourceAccount::used), baseline);
        }
        closed.store(false, Ordering::Release);
        let rows = (0..=values.len())
            .map(|len| &values[..len])
            .cycle()
            .take(MAILBOX_CHUNK_SIZE);
        for (index, row) in rows.clone().enumerate() {
            assert_eq!(send(row).unwrap(), Some(index != 0));
        }
        let remaining = process.bytes - actor.account().used().bytes;
        let pin = actor
            .account()
            .reserve_bytes(remaining - size_of::<Envelope>() as u64)
            .unwrap();
        let full = accounts.map(ResourceAccount::used);
        assert!(send(&[1]).is_err());
        assert_eq!(mailbox.queued(), MAILBOX_CHUNK_SIZE);
        assert_eq!(accounts.map(ResourceAccount::used), full);
        drop(pin);
        assert_eq!(send(&[1]).unwrap(), Some(true));
        for row in rows {
            assert_eq!(mailbox.pop().arguments(), row);
        }
        assert_eq!(mailbox.pop().arguments(), &[1]);
        assert_eq!(mailbox.queued(), 0);
        assert_eq!(actor.account().used().messages, 0);
    }
    drop((handle, scheduler, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn competing_producers_preserve_each_senders_fifo_across_chunks() {
    const PRODUCERS: usize = 8;
    const PER_SENDER: usize = 256;
    let limits = Resources {
        bytes: 32 << 20,
        processes: 2,
        messages: (PRODUCERS * PER_SENDER) as u64,
        requests: 16,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 2,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let pid = handle.spawn(&crate::tests::module(), limits).unwrap();
    let mailbox = {
        let state = handle.shared.lock();
        state
            .actor(handle.shared.identity, pid)
            .unwrap()
            .mailbox
            .clone()
    };
    let barrier = Barrier::new(PRODUCERS);
    let closed = AtomicBool::new(false);
    let add = mailbox.inner.module.handler("Add").unwrap();
    std::thread::scope(|scope| {
        for sender in 0..PRODUCERS {
            let mailbox = &mailbox;
            let barrier = &barrier;
            let closed = &closed;
            let add = &add;
            scope.spawn(move || {
                barrier.wait();
                if sender % 2 == 0 {
                    let mut start = 0;
                    while start < PER_SENDER {
                        let rows: [[i64; 1]; 7] = std::array::from_fn(|offset| {
                            [((start + offset) * PRODUCERS + sender + 1) as i64]
                        });
                        let count = rows.len().min(PER_SENDER - start);
                        start += mailbox.push_batch(add, &rows[..count], 64).unwrap().0;
                    }
                    return;
                }
                for sequence in 0..PER_SENDER {
                    let tag = (sequence * PRODUCERS + sender + 1) as u64;
                    if sender % 4 == 1 {
                        assert!(
                            mailbox
                                .try_send_scalar(closed, add, &[tag as i64], 64)
                                .unwrap()
                                .is_some()
                        );
                        continue;
                    }
                    let charge = mailbox
                        .inner
                        .account
                        .reserve_envelope_raw(std::mem::size_of::<Envelope>() as u64)
                        .unwrap();
                    let message = Envelope::from_parts(
                        0,
                        true,
                        &[],
                        tag,
                        None,
                        Reply::NONE,
                        EnvelopeAccounting::message(charge),
                    )
                    .unwrap();
                    mailbox.push(message).unwrap();
                }
            });
        }
    });
    assert_eq!(mailbox.queued(), PRODUCERS * PER_SENDER);
    let mut next = [0; PRODUCERS];
    for _ in 0..PRODUCERS * PER_SENDER {
        let message = mailbox.pop();
        let tag = message
            .arguments()
            .first()
            .copied()
            .map_or(message.max_steps, |value| value as u64) as usize
            - 1;
        let sender = tag % PRODUCERS;
        assert_eq!(tag / PRODUCERS, next[sender]);
        next[sender] += 1;
    }
    assert_eq!(next, [PER_SENDER; PRODUCERS]);
    assert_eq!(mailbox.queued(), 0);
    assert_eq!(mailbox.inner.account.used().messages, 0);
    drop((mailbox, handle, scheduler, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn segmented_mailbox_allocates_segments_lazily() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 512,
        requests: 32,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 2,
            requests: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let bump = module.handler("Bump").unwrap();
    let pid = handle.spawn(&module, limits).unwrap();
    let wait_idle = || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.snapshot(pid).unwrap().owner.is_some() {
            assert!(
                Instant::now() < deadline,
                "worker did not release the actor"
            );
            std::thread::yield_now();
        }
    };
    {
        let state = handle.shared.lock();
        let actor = state.actor(handle.shared.identity, pid).unwrap();
        assert!(state.capability_grant(pid.slot).is_none());
        assert_eq!(actor.mailbox.allocated_chunks(), 0);
    }
    let mut req = handle
        .request(pid, &bump, &[1], 64, Duration::from_secs(5))
        .unwrap();
    assert_eq!(
        req.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(1))
    );
    wait_idle();
    assert!(handle.snapshot(pid).unwrap().execution.is_none());
    {
        let state = handle.shared.lock();
        let actor = state.actor(handle.shared.identity, pid).unwrap();
        assert_eq!(actor.mailbox.allocated_chunks(), 0);
    }
    for expected in 2..=9 {
        let mut r = handle
            .request(pid, &bump, &[1], 64, Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            r.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Reply(expected))
        );
        if expected == 3 || expected == 8 {
            wait_idle();
            assert!(handle.trim_idle(pid).unwrap());
            assert!(!handle.trim_idle(pid).unwrap());
        }
    }
    // Sweeping past the first chunk allocates the next chunk and retires the
    // first one; once the actor goes idle its cached spare chunk is freed too,
    // keeping steady-state chunk count bounded at 1 instead of growing forever.
    assert!(handle.drain(Duration::from_secs(5)).drained);
    {
        let state = handle.shared.lock();
        let actor = state.actor(handle.shared.identity, pid).unwrap();
        assert_eq!(actor.mailbox.allocated_chunks(), 1);
        assert_eq!(actor.mailbox.inner.growth_charged_bytes(), 0);
    }
    drop((req, handle, scheduler, module, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn cold_mailboxes_release_repeated_activation_storage_and_resume() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 512,
        messages: 256,
        requests: 256,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 256,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let handler = module.handler("Bump").unwrap();
    let pids: Vec<_> = (0..256)
        .map(|_| handle.spawn(&module, limits).unwrap())
        .collect();
    let timeout = Duration::from_secs(5);
    for round in 1..=3 {
        for &pid in &pids {
            let mut request = handle.request(pid, &handler, &[1], 64, timeout).unwrap();
            assert_eq!(
                request.wait(timeout).unwrap(),
                Some(RequestOutcome::Reply(round))
            );
        }
        if round == 2 {
            let state = handle.shared.lock();
            let retained: usize = pids
                .iter()
                .map(|&pid| {
                    state
                        .actor(handle.shared.identity, pid)
                        .unwrap()
                        .mailbox
                        .allocated_chunks()
                })
                .sum();
            assert!(retained <= crate::scheduler::ready::WARM_MAILBOX_CAPACITY + 1);
        }
    }
    drop((handle, scheduler, module, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn optional_prefetch_reserves_only_while_active_and_falls_back_at_quota() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 16,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(&tenant, SchedulerConfig::default()).unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let handler = module.handler("Bump").unwrap();
    let process = Resources {
        bytes: 1 << 20,
        ..limits
    };
    let pid = handle.spawn(&module, process).unwrap();
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        let baseline = actor.account().used();
        for sequence in 1..=CLAIM_PREFETCH {
            let message = envelope_precopied(
                actor.account(),
                &handler,
                &[1],
                sequence as u64,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(message).unwrap();
        }
        let queued = actor.account().used();
        let pin = actor
            .account()
            .reserve_bytes(process.bytes - queued.bytes)
            .unwrap();
        let claimed = actor.mailbox.pop_for_claim();
        assert_eq!(actor.mailbox.stash_capacity(), 0);
        actor.mailbox.restore(claimed);
        assert_eq!(actor.mailbox.pop().max_steps, 1);
        drop(pin);
        let before = actor.account().used().bytes;
        let claimed = actor.mailbox.pop_for_claim();
        assert_eq!(actor.mailbox.stash_capacity(), CLAIM_PREFETCH);
        assert_eq!(
            actor.account().used().bytes - before,
            (size_of::<Prefetch>() + CLAIM_PREFETCH * size_of::<Envelope>()) as u64
        );
        actor.mailbox.restore(claimed);
        for sequence in 2..=CLAIM_PREFETCH {
            let queued = CLAIM_PREFETCH + 1 - sequence;
            assert!(
                actor
                    .mailbox
                    .try_pop_batch_fast(queued + 1, CLAIM_PREFETCH)
                    .is_none()
            );
            let mut message = actor
                .mailbox
                .try_pop_batch_fast(queued, CLAIM_PREFETCH)
                .unwrap();
            assert_eq!(message.max_steps, sequence as u64);
            message.refund(actor.account());
            assert_eq!(actor.mailbox.queued(), queued - 1);
        }
        assert!(!actor.mailbox.release_active_if_empty_owner(false));
        assert_eq!(actor.account().used(), baseline);
    }
    drop((handle, scheduler, module, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn idle_boundary_reuses_prepaid_chunk_and_still_trims() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 16,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(&tenant, SchedulerConfig::default()).unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let handler = module.handler("Bump").unwrap();
    let process = Resources {
        bytes: 1 << 20,
        ..limits
    };
    let pid = handle.spawn(&module, process).unwrap();
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        let baseline = actor.account().used();
        let pin = actor
            .account()
            .reserve(Resources {
                bytes: process.bytes - baseline.bytes - std::mem::size_of::<Envelope>() as u64,
                ..Resources::default()
            })
            .unwrap();
        for sequence in 1..=3 * MAILBOX_CHUNK_SIZE {
            let message = envelope_precopied(
                actor.account(),
                &handler,
                &[1],
                sequence as u64,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(message).unwrap();
            assert_eq!(actor.mailbox.pop().max_steps, sequence as u64);
            assert!(!actor.mailbox.release_active_if_empty_owner(false));
            assert_eq!(actor.mailbox.inner.growth_charged_bytes(), 0);
        }
        drop(pin);
        assert_eq!(actor.account().used(), baseline);
        assert_eq!(actor.mailbox.allocated_chunks(), 1);
    }
    assert!(handle.trim_idle(pid).unwrap());
    assert!(!handle.trim_idle(pid).unwrap());
    drop((handle, scheduler, module, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn fast_slots_pack_four_per_cache_line() {
    assert_eq!(std::mem::size_of::<FastSlot>(), 16);
    let row = [
        FastSlot::default(),
        FastSlot::default(),
        FastSlot::default(),
        FastSlot::default(),
    ];
    let addr0 = std::ptr::from_ref(&row[0]) as usize;
    let addr3 = std::ptr::from_ref(&row[3]) as usize;
    assert_eq!(addr3 - addr0, 48);
}

#[test]
fn fast_slot_epoch_reclamation_synchronizes_readers_and_writers() {
    let slot = Arc::new(FastSlot::default());
    let contention = Arc::new(locks::ContentionCounters::default());
    let barrier = Arc::new(Barrier::new(5));

    let mut handles = Vec::new();
    for _ in 0..4 {
        let slot = Arc::clone(&slot);
        let contention = Arc::clone(&contention);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for iter in 1..=1000u32 {
                // `with_mailbox` must be safe under concurrent generation
                // churn and `clear` without ever writing to `FastSlot`.
                let _ = slot.with_mailbox(iter, Some(&contention), |mb| mb.queued());
            }
        }));
    }
    let writer_slot = Arc::clone(&slot);
    let writer_contention = Arc::clone(&contention);
    let writer_barrier = Arc::clone(&barrier);
    handles.push(std::thread::spawn(move || {
        writer_barrier.wait();
        for iter in 1..=400u32 {
            writer_slot.generation.store(iter, Ordering::Release);
            writer_slot.clear(Some(&writer_contention));
        }
    }));

    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(slot.generation.load(Ordering::Acquire), 0);
}

#[test]
fn cold_mailbox_does_not_activate_on_inspection() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 16,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(&tenant, SchedulerConfig::default()).unwrap();
    let handle = scheduler.handle();
    let pid = handle.spawn(&crate::tests::module(), limits).unwrap();
    assert_eq!(handle.snapshot(pid).unwrap().queued, 0);
    let state = handle.shared.lock();
    let actor = state.actor(handle.shared.identity, pid).unwrap();
    assert!(actor.mailbox.inner.active_queue().is_none());
}

#[test]
fn actor_exec_state_stays_compact() {
    assert!(std::mem::size_of::<ActorExecState>() <= 24);
}

#[test]
fn active_mailbox_separates_producer_and_consumer_cache_lines() {
    let boxed = crate::heap::try_box(super::ActiveMailbox::default()).unwrap();
    let base = std::ptr::from_ref(&*boxed) as usize;
    let align = std::mem::align_of::<super::ActiveMailbox>();
    assert_eq!(base % align, 0);
    let tail_line = (std::ptr::from_ref(&boxed.tail) as usize) / align;
    let chunk_line = (std::ptr::from_ref(&boxed.tail_chunk) as usize) / align;
    let first_line = (std::ptr::from_ref(&boxed.first_chunk) as usize) / align;
    let head_line = (std::ptr::from_ref(&boxed.head) as usize) / align;
    let stash_line = (std::ptr::from_ref(&boxed.stash) as usize) / align;
    assert_eq!(tail_line, chunk_line);
    assert_ne!(tail_line, first_line);
    assert_eq!(first_line, head_line);
    assert_eq!(first_line, stash_line);
}

#[test]
fn heap_payload_copy_runs_outside_rcu_and_preserves_retire_gen_reuse_and_refunds() {
    use wings_abi::{HandlerKind, ScalarOutput, ValueType};
    use wings_artifact::{Handler, Manifest};

    unsafe extern "C" fn count_blob_msg(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
        unsafe {
            (*context).output = ScalarOutput {
                state: state + 1,
                reply: 0,
            };
        }
        wings_abi::STATUS_OK
    }

    unsafe extern "C" fn count_blob_ask(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
        unsafe {
            (*context).output = ScalarOutput {
                state: state + 1,
                reply: state + 1,
            };
        }
        wings_abi::STATUS_OK
    }

    unsafe extern "C" fn read_count(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
        unsafe {
            (*context).output = ScalarOutput {
                state,
                reply: state,
            };
        }
        wings_abi::STATUS_OK
    }

    let manifest = Manifest {
        schemas: wings_abi::TypeSchemas {
            lists: vec![ValueType::Int],
            ..wings_abi::TypeSchemas::default()
        },
        init_parameters: Vec::new(),
        init_source_parameters: None,
        format: wings_artifact::FORMAT_VERSION,
        abi: wings_abi::SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "RcuDetachSafety".into(),
        state: ValueType::Int,
        handlers: vec![
            Handler {
                public: true,
                source_line: None,
                name: "Blob".into(),
                kind: HandlerKind::Message,
                parameters: vec![("b".into(), ValueType::BytesRef)],
                reply: None,
                source_parameters: None,
                context: Vec::new(),
                completion: None,
            },
            Handler {
                public: true,
                source_line: None,
                name: "BlobAsk".into(),
                kind: HandlerKind::Request,
                parameters: vec![("b".into(), ValueType::BytesRef)],
                reply: Some(ValueType::Int),
                source_parameters: None,
                context: Vec::new(),
                completion: None,
            },
            Handler {
                public: true,
                source_line: None,
                name: "List".into(),
                kind: HandlerKind::Message,
                parameters: vec![("xs".into(), ValueType::ListRef(0))],
                reply: None,
                source_parameters: None,
                context: Vec::new(),
                completion: None,
            },
            Handler {
                public: true,
                source_line: None,
                name: "Count".into(),
                kind: HandlerKind::Request,
                parameters: vec![],
                reply: Some(ValueType::Int),
                source_parameters: None,
                context: Vec::new(),
                completion: None,
            },
        ],
        uses_heap: true,
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
    };
    let module = ScalarModule {
        inner: Arc::new(crate::module::ModuleData {
            routes: Default::default(),
            manifest,
            initializer: read_count,
            entries: vec![
                count_blob_msg as wings_abi::ScalarEntry,
                count_blob_ask as wings_abi::ScalarEntry,
                count_blob_msg as wings_abi::ScalarEntry,
                read_count as wings_abi::ScalarEntry,
            ]
            .into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            type_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    };
    let h_blob = module.handler("Blob").unwrap();
    let h_blob_ask = module.handler("BlobAsk").unwrap();
    let h_list = module.handler("List").unwrap();
    let h_count = module.handler("Count").unwrap();

    let limits = Resources {
        bytes: 64 << 20,
        processes: 8,
        messages: 4096,
        requests: 64,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 8,
            requests: 32,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();

    // 1. Concurrent retirement & slot-generation reuse: hammering a retired
    // generation with 32 KiB bytes and lists must never leak quota or deliver
    // to a new actor reusing the same slot.
    let blob = vec![0xCDu8; 32 * 1024];
    let list_data = [7i64; 32];
    for _ in 0..20 {
        let old_pid = handle.spawn(&module, limits).unwrap();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = stop_flag.clone();
        let h_clone = handle.clone();
        let hb = h_blob.clone();
        let hba = h_blob_ask.clone();
        let hl = h_list.clone();
        let blob_clone = blob.clone();
        let sender = std::thread::spawn(move || {
            let mut idx = 0usize;
            while !stop_clone.load(Ordering::Relaxed) {
                match idx % 3 {
                    0 => {
                        let _ = h_clone.send_values(
                            old_pid,
                            &hb,
                            &[crate::MessageValue::Bytes(&blob_clone)],
                            10_000,
                        );
                    }
                    1 => {
                        let _ = h_clone.send_values(
                            old_pid,
                            &hl,
                            &[crate::MessageValue::IntList(&list_data)],
                            10_000,
                        );
                    }
                    _ => {
                        if let Ok(mut req) = h_clone.request_values(
                            old_pid,
                            &hba,
                            &[crate::MessageValue::Bytes(&blob_clone)],
                            10_000,
                            Duration::from_millis(50),
                        ) {
                            let _ = req.wait(Duration::from_millis(50));
                        }
                    }
                }
                idx += 1;
            }
        });
        std::thread::yield_now();
        handle.stop(old_pid).unwrap_or_else(|e| {
            panic!(
                "stop(old_pid) failed: {e}; faults={:?}",
                handle.recent_faults()
            )
        });
        let retire_deadline = Instant::now() + Duration::from_secs(2);
        while handle.snapshot(old_pid).is_ok() {
            assert!(Instant::now() < retire_deadline, "old actor did not retire");
            std::thread::yield_now();
        }
        let new_pid = handle.spawn(&module, limits).unwrap();
        assert_eq!(new_pid.slot, old_pid.slot);
        assert_ne!(new_pid.generation, old_pid.generation);
        std::thread::sleep(Duration::from_millis(2));
        stop_flag.store(true, Ordering::Relaxed);
        sender.join().unwrap();

        let mut check = handle
            .request(new_pid, &h_count, &[], 64, Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            check.wait(Duration::from_secs(2)).unwrap(),
            Some(crate::RequestOutcome::Reply(0)),
            "stale generation send must never reach a reused slot"
        );
        handle.stop(new_pid).unwrap();
        let new_retire_deadline = Instant::now() + Duration::from_secs(2);
        while handle.snapshot(new_pid).is_ok() {
            assert!(
                Instant::now() < new_retire_deadline,
                "new actor did not retire"
            );
            std::thread::yield_now();
        }
    }

    // 2. Tight byte-quota enqueue failure must roll back completely on detached copy.
    let tight = Resources {
        bytes: 512 * 1024,
        ..limits
    };
    let tight_pid = handle.spawn(&module, tight).unwrap();
    let pin = {
        let state = handle.shared.lock();
        let acc = state
            .actor(handle.shared.identity, tight_pid)
            .unwrap()
            .account()
            .clone();
        let avail = acc.limit().bytes - acc.used().bytes;
        acc.reserve(Resources {
            bytes: avail - 1024,
            ..Resources::default()
        })
        .unwrap()
    };
    assert!(
        handle
            .send_values(tight_pid, &h_blob, &[crate::MessageValue::Bytes(&blob)], 64)
            .is_err()
    );
    assert!(
        handle
            .request_values(
                tight_pid,
                &h_blob_ask,
                &[crate::MessageValue::Bytes(&blob)],
                64,
                Duration::from_secs(1),
            )
            .is_err()
    );
    drop(pin);
    handle.stop(tight_pid).unwrap();

    assert!(handle.drain(Duration::from_secs(5)).drained);
    drop((handle, scheduler, module, tenant));
    assert_eq!(runtime.used(), Resources::default());
}
