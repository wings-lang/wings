use super::*;
use crate::Resources;

#[test]
fn embedded_bundle_reserves_before_parsing_and_refunds_failures() {
    let runtime = ResourceAccount::runtime_accounted(Resources {
        bytes: 8 << 20,
        ..Resources::default()
    })
    .unwrap();
    let before = runtime.used();
    let hold = runtime
        .reserve(Resources {
            bytes: runtime.limit().bytes - before.bytes - (2 << 20),
            ..Resources::default()
        })
        .unwrap();
    // SAFETY: Malformed manifest `b"{}"` fails quota admission before mapping or executing code.
    let error = unsafe { ScalarModule::load_embedded_accounted(b"{}", &[1], &runtime) }
        .err()
        .unwrap();
    assert!(error.contains("resource_exhausted"), "{error}");
    drop(hold);
    assert_eq!(runtime.used(), before);
    // SAFETY: Malformed manifest `b"{}"` fails JSON parsing before mapping or executing code.
    let error = unsafe { ScalarModule::load_embedded_accounted(b"{}", &[1], &runtime) }
        .err()
        .unwrap();
    assert!(!error.contains("resource_exhausted"));
    assert_eq!(runtime.used(), before);
}

#[test]
fn handler_lookup_rejects_invalid_external_names_without_entry() {
    let module = crate::tests::module();
    let known = module.handler("Get").unwrap();
    assert_eq!(known.schema().name, "Get");
    for name in [
        String::new(),
        "x".repeat(257),
        "界".repeat(86),
        "x\ny".into(),
        "x\0y".into(),
        "x\u{7f}y".into(),
    ] {
        assert_eq!(module.handler(&name).err().unwrap(), "invalid handler name");
    }
    for name in ["missing".into(), "x".repeat(256), "界".repeat(85) + "x"] {
        assert_eq!(
            module.handler(&name).err().unwrap(),
            format!("unknown handler {name}")
        );
    }
}

#[test]
fn module_control_admission_precedes_path_resolution_and_rolls_back() {
    let control = 2 << 20;
    let missing = Path::new("");
    for accounted in [false, true] {
        let bootstrap = if accounted {
            ResourceAccount::runtime_accounted(Resources {
                bytes: control,
                ..Resources::default()
            })
            .unwrap()
            .used()
            .bytes
        } else {
            0
        };
        for remaining in [0, control - 1, control] {
            let limits = Resources {
                bytes: bootstrap + remaining,
                ..Resources::default()
            };
            let runtime = if accounted {
                ResourceAccount::runtime_accounted(limits).unwrap()
            } else {
                ResourceAccount::runtime(limits)
            };
            let baseline = runtime.used();
            for _ in 0..2 {
                // SAFETY: Empty path `""` fails admission or path resolution before loading any native object.
                let error = unsafe { ScalarModule::load_accounted(missing, &runtime) }
                    .err()
                    .unwrap();
                assert_eq!(
                    error.contains("resource_exhausted at Runtime account"),
                    remaining < control
                );
                assert_eq!(runtime.used(), baseline);
            }
        }
    }
}

#[test]
fn accounted_roots_reject_tool_modules_without_entering_or_consuming_images() {
    use crate::{CancellationToken, PreemptionToken, ScalarTask, StackPool};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static ENTRIES: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn entry(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        ENTRIES.fetch_add(1, Ordering::SeqCst);
        // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
        unsafe {
            (*context).output = wings_abi::ScalarOutput {
                state,
                reply: state,
            }
        };
        wings_abi::STATUS_OK
    }
    let limits = Resources {
        bytes: 8 << 20,
        ..Resources::default()
    };
    let manifest = Manifest {
        records: Vec::new(),
        list_schemas: Vec::new(),
        map_schemas: Vec::new(),
        format: wings_artifact::FORMAT_VERSION,
        abi: wings_abi::SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "Tool".into(),
        state: wings_abi::ValueType::Int,
        init_parameters: Vec::new(),
        init_source_parameters: None,
        handlers: vec![Handler {
            public: true,
            source_line: None,
            name: "Get".into(),
            kind: wings_abi::HandlerKind::Request,
            parameters: vec![],
            reply: Some(wings_abi::ValueType::Int),
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        }],
        uses_heap: false,
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
    };
    let module = ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: entry,
            entries: vec![entry as ScalarEntry].into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            record_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    };
    let runtime = ResourceAccount::runtime_accounted(limits).unwrap();
    let bootstrap = runtime.used();
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let bound = pool.for_process(&account).unwrap();
    let baseline = runtime.used();
    let slots = bound.stats();
    assert!(module.instantiate_in_pool(&bound).is_err());
    assert!(module.instantiate_with_heap(&bound, &account, 4).is_err());
    assert_eq!(ENTRIES.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.used(), baseline);
    assert_eq!(bound.stats(), slots);
    let tools = StackPool::new(1, 0).unwrap();
    let mut process = module.instantiate_in_pool(&tools).unwrap();
    assert_eq!(ENTRIES.load(Ordering::SeqCst), 1);
    let cancellation = CancellationToken::default();
    let preemption = PreemptionToken::default();
    assert!(
        process
            .start_in_pool("Get", &[], 64, &cancellation, &preemption, &bound)
            .is_err()
    );
    let mut task = ScalarTask::new(process);
    let handler = module.handler("Get").unwrap();
    assert!(
        task.start(&handler, &[], 64, &cancellation, &preemption, &bound)
            .is_err()
    );
    assert!(!task.is_active());
    assert_eq!(ENTRIES.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.used(), baseline);
    assert_eq!(bound.stats(), slots);
    let mut image = task.into_process().detach();
    assert!(image.attach(&bound).is_err());
    assert_eq!(runtime.used(), baseline);
    assert_eq!(bound.stats(), slots);
    let mut process = image.attach(&tools).unwrap();
    assert!(image.attach(&tools).is_err());
    assert_eq!(process.invoke("Get", &[]).unwrap(), Some(0));
    assert_eq!(ENTRIES.load(Ordering::SeqCst), 2);
    drop((
        process, image, handler, module, tools, bound, pool, account, tenant,
    ));
    assert_eq!(runtime.used(), bootstrap);
}

#[test]
fn accounted_modules_reject_tool_pools_before_entering_or_consuming_images() {
    use crate::{CancellationToken, PreemptionToken, ScalarTask, StackPool};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static ENTRIES: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn entry(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        ENTRIES.fetch_add(1, Ordering::SeqCst);
        // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
        unsafe {
            (*context).output = wings_abi::ScalarOutput {
                state,
                reply: state,
            }
        };
        wings_abi::STATUS_OK
    }
    let limits = Resources {
        bytes: 8 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime_accounted(limits).unwrap();
    let bootstrap = runtime.used();
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let manifest = Manifest {
        format: wings_artifact::FORMAT_VERSION,
        abi: wings_abi::SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "Bounded".into(),
        records: Vec::new(),
        list_schemas: Vec::new(),
        map_schemas: Vec::new(),
        state: wings_abi::ValueType::Int,
        init_parameters: Vec::new(),
        init_source_parameters: None,
        handlers: vec![Handler {
            public: true,
            source_line: None,
            name: "Get".into(),
            kind: wings_abi::HandlerKind::Request,
            parameters: vec![],
            reply: Some(wings_abi::ValueType::Int),
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        }],
        uses_heap: false,
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
    };
    let module = ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: entry,
            entries: vec![entry as ScalarEntry].into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            record_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: Some(Arc::new(ModuleLease {
                runtime: runtime.clone(),
                _library_charge: None,
                _charge: runtime
                    .reserve(Resources {
                        bytes: 1024,
                        ..Resources::default()
                    })
                    .unwrap(),
            })),
        }),
    };
    let baseline = runtime.used();
    assert!(module.instantiate().is_err());
    assert_eq!(ENTRIES.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.used(), baseline);
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let bound = pool.for_process(&account).unwrap();
    let tools = StackPool::new(1, 0).unwrap();
    let baseline = runtime.used();
    for invalid in [&tools, &pool] {
        let slots = invalid.stats();
        assert!(module.instantiate_in_pool(invalid).is_err());
        assert_eq!(ENTRIES.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.used(), baseline);
        assert_eq!(invalid.stats(), slots);
    }
    let mut process = module.instantiate_in_pool(&bound).unwrap();
    assert_eq!(ENTRIES.load(Ordering::SeqCst), 1);
    let cancellation = CancellationToken::default();
    let preemption = PreemptionToken::default();
    for invalid in [&tools, &pool] {
        let slots = invalid.stats();
        assert!(
            process
                .start_in_pool("Get", &[], 64, &cancellation, &preemption, invalid)
                .is_err()
        );
        assert_eq!(ENTRIES.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.used(), baseline);
        assert_eq!(invalid.stats(), slots);
    }
    let mut task = ScalarTask::new(process);
    let handler = module.handler("Get").unwrap();
    assert!(
        task.start(&handler, &[], 64, &cancellation, &preemption, &tools)
            .is_err()
    );
    assert!(!task.is_active());
    assert_eq!(runtime.used(), baseline);
    assert_eq!(ENTRIES.load(Ordering::SeqCst), 1);
    let mut image = task.into_process().detach();
    for invalid in [&tools, &pool] {
        assert!(image.attach(invalid).is_err());
        assert_eq!(runtime.used(), baseline);
    }
    let mut process = image.attach(&bound).unwrap();
    assert!(image.attach(&bound).is_err());
    assert_eq!(process.invoke("Get", &[]).unwrap(), Some(0));
    assert_eq!(ENTRIES.load(Ordering::SeqCst), 2);
    assert_eq!(runtime.used(), baseline);
    drop((
        process, image, handler, module, bound, pool, tools, account, tenant,
    ));
    assert_eq!(runtime.used(), bootstrap);
}

#[test]
fn module_data_and_charge_share_one_last_owner_even_across_threads() {
    let runtime = ResourceAccount::runtime(Resources {
        bytes: 4096,
        ..Resources::default()
    });
    let charge = runtime
        .reserve(Resources {
            bytes: 512,
            ..Resources::default()
        })
        .unwrap();
    let library_charge = runtime
        .reserve(Resources {
            bytes: 512,
            ..Resources::default()
        })
        .unwrap();
    unsafe extern "C" fn entry(
        _state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        _context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        wings_abi::STATUS_OK
    }
    let module = ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest: Manifest {
                format: wings_artifact::FORMAT_VERSION,
                abi: wings_abi::SCALAR_ABI_VERSION,
                target: wings_abi::host_target().unwrap().into(),
                process: "Lease".into(),
                records: Vec::new(),
                list_schemas: Vec::new(),
                map_schemas: Vec::new(),
                state: wings_abi::ValueType::Int,
                init_parameters: Vec::new(),
                init_source_parameters: None,
                handlers: vec![],
                uses_heap: false,
                capabilities: vec![],
                supervisor: None,
                functions: Vec::new(),
            },
            initializer: entry,
            entries: Box::new([]),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            record_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: Some(Arc::new(ModuleLease {
                runtime: runtime.clone(),
                _charge: charge,
                _library_charge: Some(library_charge),
            })),
        }),
    };
    let data = module.inner.clone();
    let weak = Arc::downgrade(&module.inner);
    let barrier = Arc::new(std::sync::Barrier::new(5));
    let mut threads = Vec::new();
    for _ in 0..4 {
        let module = module.clone();
        let barrier = barrier.clone();
        threads.push(std::thread::spawn(move || {
            barrier.wait();
            drop(module);
        }));
    }
    drop(module);
    barrier.wait();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(runtime.used().bytes, 1024);
    assert_eq!(weak.strong_count(), 1);
    std::thread::spawn(move || drop(data)).join().unwrap();
    assert!(weak.upgrade().is_none());
    assert_eq!(runtime.used(), Resources::default());
}
