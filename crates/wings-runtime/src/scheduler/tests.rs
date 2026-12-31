use super::*;
use crate::execution::INVOCATION_OVERHEAD as INVOCATION_BYTES;
use crate::{RequestOutcome, RuntimeError, module::ModuleData};
use wings_abi::{ScalarOutput, ValueType};
use wings_artifact::{Handler, Manifest};

fn test_completion(
    owner_account: ResourceAccount,
    handler: HandlerId,
    charge: Reservation,
) -> Option<Completion> {
    Some(Completion {
        io_cancel: None,
        owner_account,
        handler,
        max_steps: 32,
        charge,
        context: None,
    })
}

fn wait_for_actor_retirement(handle: &SchedulerHandle, pid: SchedulerPid) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle.snapshot(pid).is_ok() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(handle.snapshot(pid).is_err(), "not retired: {pid:?}");
}

unsafe extern "C" fn entry(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
    unsafe { (*context).output = ScalarOutput { state, reply: 0 } };
    wings_abi::STATUS_OK
}

pub(super) fn module() -> ScalarModule {
    let h =
        |name: &str, kind: wings_abi::HandlerKind, params: &[(&str, ValueType)], reply| Handler {
            public: !kind.is_system(),
            source_line: None,
            name: name.into(),
            kind,
            parameters: params.iter().map(|(n, t)| ((*n).into(), *t)).collect(),
            reply,
            source_parameters: None,
            context: Vec::new(),
            completion: (kind == wings_abi::HandlerKind::Reply)
                .then(|| params.get(2).map(|(_, t)| *t))
                .flatten(),
        };
    use ValueType::{Int, ListRef, RequestId};
    use wings_abi::HandlerKind::{Message, Reply, Request};
    let done_p = [("id", RequestId), ("status", Int), ("value", Int)];
    let store_p = [("record", Int), ("list", ListRef(0))];
    let manifest = Manifest {
        schemas: wings_abi::TypeSchemas {
            lists: vec![Int],
            ..wings_abi::TypeSchemas::default()
        },
        init_parameters: Vec::new(),
        init_source_parameters: None,
        format: wings_artifact::FORMAT_VERSION,
        abi: wings_abi::SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "SchedulerInvariant".into(),
        state: Int,
        handlers: vec![
            h("Done", Reply, &done_p, None),
            h("Store", Message, &store_p, None),
            h("Drop", Message, &[], None),
            h("Read", Request, &[], Some(Int)),
        ],
        uses_heap: true,
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
    };
    ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: entry,
            entries: vec![entry as wings_abi::ScalarEntry; 4].into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            type_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}

unsafe extern "C" fn invalid_scalar_reply(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
    unsafe {
        (*context).output = ScalarOutput {
            state: 77,
            reply: 2,
        };
    }
    wings_abi::STATUS_OK
}

unsafe extern "C" fn scalar_completion(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Runtime invokes `Done` completion handler with valid `context` and 3 `i64` args.
    unsafe {
        (*context).output = ScalarOutput {
            state: *arguments.add(1) * 100 + *arguments.add(2),
            reply: 0,
        };
    }
    wings_abi::STATUS_OK
}

mod backpressure;
mod cancel_exit;
mod deadlines;
mod delivery;
mod dst_model;
mod envelopes;
mod lifecycle;
mod mailbox_accounting;
mod miri_tests;
mod p1_7_structures;
mod queues;
mod runtime_isolation;
mod timers;
mod workers;

#[test]
fn worker_local_queue_reservation_covers_vecdeque_growth_capacity() {
    for capacity in [1usize, 10, 64, 65, 100, 1000, 16384] {
        let slots = capacity.min(MAX_SUSPENDED_PER_WORKER).next_power_of_two();
        let mut local = std::collections::VecDeque::<u64>::new();
        local.try_reserve_exact(capacity.min(64)).unwrap();
        assert_eq!(local.capacity(), capacity.min(64));
        for _ in 0..capacity {
            local.push_back(0);
        }
        assert!(
            local.capacity() <= slots,
            "capacity {capacity}: vecdeque capacity {} exceeds reserved {slots}",
            local.capacity()
        );
        let grown = local.capacity();
        local.clear();
        assert_eq!(local.capacity(), grown);

        let limits = Resources {
            bytes: 64 << 20,
            ..Resources::default()
        };
        let root = ResourceAccount::runtime(limits);
        let tenant = root.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity,
                requests: 1,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let expected =
            (THREAD_STACK + 65536 + slots * std::mem::size_of::<Option<run::Running>>()) as u64;
        assert_eq!(scheduler._threads_charge.amount().bytes, expected);
        drop(scheduler);
        drop(tenant);
        assert_eq!(root.used(), Resources::default());
    }
}
