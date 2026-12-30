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
        schemas: wings_abi::TypeSchemas::default(),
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
            type_schemas: std::sync::OnceLock::new(),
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
        schemas: wings_abi::TypeSchemas::default(),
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
            type_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: Some(Arc::new(ModuleLease {
                runtime: runtime.clone(),
                _library_charge: None,
                _image_charge: None,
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
                schemas: wings_abi::TypeSchemas::default(),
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
            type_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: Some(Arc::new(ModuleLease {
                runtime: runtime.clone(),
                _charge: charge,
                _library_charge: Some(library_charge),
                _image_charge: None,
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

fn load_test_fixture() -> (Vec<u8>, Vec<u8>) {
    use object::write::{Object, SectionId, StandardSection, Symbol, SymbolSection};
    use object::{Architecture, BinaryFormat, Endianness, SymbolFlags, SymbolKind, SymbolScope};

    let (format, architecture) = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        (BinaryFormat::MachO, Architecture::Aarch64)
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        (BinaryFormat::MachO, Architecture::X86_64)
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        (BinaryFormat::Elf, Architecture::Aarch64)
    } else {
        (BinaryFormat::Elf, Architecture::X86_64)
    };
    fn text_symbol(name: &[u8], section: SectionId, value: u64, size: u64) -> Symbol {
        Symbol {
            name: name.to_vec(),
            value,
            size,
            kind: SymbolKind::Text,
            scope: SymbolScope::Linkage,
            weak: false,
            section: SymbolSection::Section(section),
            flags: SymbolFlags::None,
        }
    }
    let mut obj = Object::new(format, architecture, Endianness::Little);
    let text = obj.section_id(StandardSection::Text);
    obj.append_section_data(text, &[0u8; 16], 4);
    obj.add_symbol(text_symbol(
        wings_artifact::initializer_symbol(0).as_bytes(),
        text,
        0,
        8,
    ));
    obj.add_symbol(text_symbol(
        wings_artifact::handler_symbol(0, 0).as_bytes(),
        text,
        8,
        8,
    ));
    let object = obj.write().unwrap();
    let manifest = wings_artifact::Manifest {
        format: wings_artifact::FORMAT_VERSION,
        abi: wings_abi::SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "Measure".into(),
        schemas: wings_abi::TypeSchemas::default(),
        state: wings_abi::ValueType::Int,
        init_parameters: Vec::new(),
        init_source_parameters: None,
        handlers: vec![wings_artifact::Handler {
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
    let manifest_bytes = wings_artifact::ArtifactManifest::single(manifest)
        .encode()
        .unwrap();
    (manifest_bytes, object)
}

#[test]
fn embedded_module_load_peak_includes_read_charge_and_retains_only_control_and_image() {
    let (manifest_bytes, object) = load_test_fixture();
    let runtime = ResourceAccount::runtime_accounted(Resources {
        bytes: 16 << 20,
        ..Resources::default()
    })
    .unwrap();
    let bootstrap = runtime.used().bytes;
    // SAFETY: The fixture object is a well-formed trusted module for this test.
    let (modules, entry) =
        unsafe { ScalarModule::load_embedded_accounted(&manifest_bytes, &object, &runtime) }
            .unwrap();
    assert_eq!(entry, 0);
    let mapped = modules[0].inner._image.as_ref().unwrap().mapped_bytes();
    let control = super::lease::MODULE_CONTROL_BYTES;
    let rounded = (object.len() as u64).div_ceil(4096) * 4096;
    assert_eq!(runtime.used().bytes - bootstrap, control + mapped);
    assert!(modules[0].has_symbol(&wings_artifact::initializer_symbol(0)));
    assert!(modules[0].has_symbol(&wings_artifact::handler_symbol(0, 0)));
    assert!(!modules[0].has_symbol("wings_actor_0_missing"));
    drop(modules);
    assert_eq!(runtime.used().bytes, bootstrap);

    // The transient read charge still has to fit the same load peak boundary.
    let peak = control + rounded + mapped;
    let probe = ResourceAccount::runtime_accounted(Resources {
        bytes: 16 << 20,
        ..Resources::default()
    })
    .unwrap();
    let probe_bootstrap = probe.used().bytes;
    drop(probe);
    let below = ResourceAccount::runtime_accounted(Resources {
        bytes: probe_bootstrap + peak - 1,
        ..Resources::default()
    })
    .unwrap();
    // SAFETY: The fixture object is a well-formed trusted module for this test.
    let error = unsafe { ScalarModule::load_embedded_accounted(&manifest_bytes, &object, &below) }
        .err()
        .unwrap();
    assert!(error.contains("resource_exhausted"), "{error}");
    assert_eq!(below.used().bytes, probe_bootstrap);
    let exact = ResourceAccount::runtime_accounted(Resources {
        bytes: probe_bootstrap + peak,
        ..Resources::default()
    })
    .unwrap();
    // SAFETY: The fixture object is a well-formed trusted module for this test.
    let (modules, _) =
        unsafe { ScalarModule::load_embedded_accounted(&manifest_bytes, &object, &exact) }.unwrap();
    assert_eq!(exact.used().bytes, probe_bootstrap + control + mapped);
    drop(modules);
    assert_eq!(exact.used().bytes, probe_bootstrap);
    drop((below, exact, runtime));

    // Failed loads refund every reservation.
    let runtime = ResourceAccount::runtime_accounted(Resources {
        bytes: 16 << 20,
        ..Resources::default()
    })
    .unwrap();
    let bootstrap = runtime.used().bytes;
    // SAFETY: The malformed object is rejected before any native code can run.
    let error = unsafe {
        ScalarModule::load_embedded_accounted(&manifest_bytes, b"not an object", &runtime)
    };
    assert!(error.is_err());
    assert_eq!(runtime.used().bytes, bootstrap);
    // SAFETY: The malformed manifest is rejected before any native code can run.
    let error = unsafe { ScalarModule::load_embedded_accounted(b"{}", &object, &runtime) };
    assert!(error.is_err());
    assert_eq!(runtime.used().bytes, bootstrap);
}

#[test]
fn file_module_load_matches_embedded_accounting_and_releases_on_unload() {
    let (manifest_bytes, object) = load_test_fixture();
    let dir = std::env::temp_dir().join(format!(
        "wings-module-load-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(wings_artifact::MANIFEST_FILE), &manifest_bytes).unwrap();
    std::fs::write(dir.join(wings_artifact::library_name()), &object).unwrap();
    let runtime = ResourceAccount::runtime_accounted(Resources {
        bytes: 16 << 20,
        ..Resources::default()
    })
    .unwrap();
    let bootstrap = runtime.used().bytes;
    // SAFETY: The temp directory holds a well-formed trusted module for this test.
    let module = unsafe { ScalarModule::load_accounted(&dir, &runtime) }.unwrap();
    let mapped = module.inner._image.as_ref().unwrap().mapped_bytes();
    assert_eq!(
        runtime.used().bytes - bootstrap,
        super::lease::MODULE_CONTROL_BYTES + mapped
    );
    assert!(module.has_symbol(&wings_artifact::handler_symbol(0, 0)));
    drop(module);
    assert_eq!(runtime.used().bytes, bootstrap);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn linked_module_load_accounts_image_without_mmap_and_validates_entries() {
    use super::LinkedActor;

    unsafe extern "C" fn dummy_init(
        _state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _args: *const i64,
        _ctx: *mut wings_abi::ScalarContext,
    ) -> u32 {
        wings_abi::STATUS_OK
    }
    unsafe extern "C" fn dummy_handler(
        _state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _args: *const i64,
        _ctx: *mut wings_abi::ScalarContext,
    ) -> u32 {
        wings_abi::STATUS_OK
    }
    unsafe extern "C" fn dummy_direct(
        _state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _cancel: *const std::sync::atomic::AtomicU32,
        _io: *mut wings_abi::DirectScalarIo,
    ) -> u32 {
        wings_abi::STATUS_OK
    }

    let (manifest_bytes, object) = load_test_fixture();
    let artifact = wings_artifact::ArtifactManifest::decode(&manifest_bytes).unwrap();
    let plan = wings_artifact::inspect_object_for_linking(&object, &artifact).unwrap();
    assert_eq!(plan.actors.len(), 1);
    assert_eq!(plan.actors[0].handler_count, 1);
    assert_eq!(plan.actors[0].direct_present, vec![false]);
    assert!(plan.image_bytes >= 4096);

    let handlers: [ScalarEntry; 1] = [dummy_handler];
    let directs: [Option<wings_abi::DirectScalarEntry>; 1] = [Some(dummy_direct)];
    let meta: [u64; 2] = [7, 0];
    let actors = [LinkedActor {
        initializer: dummy_init,
        handlers: handlers.as_ptr(),
        handler_count: 1,
        direct_handlers: directs.as_ptr(),
        direct_meta: meta.as_ptr(),
        direct_meta_bytes: std::mem::size_of_val(&meta),
    }];

    let runtime = ResourceAccount::runtime_accounted(Resources {
        bytes: 16 << 20,
        ..Resources::default()
    })
    .unwrap();
    let bootstrap = runtime.used().bytes;
    let image_bytes = plan.image_bytes;

    // SAFETY: `actors` references valid static function pointers and metadata matching `manifest_bytes`.
    let (modules, entry) = unsafe {
        ScalarModule::load_linked_accounted(&manifest_bytes, &actors, image_bytes, &runtime)
    }
    .unwrap();
    assert_eq!(entry, 0);
    assert!(
        modules[0].inner._image.is_none(),
        "linked executable module must not create an anonymous LoadedCodeImage mapping"
    );
    assert_eq!(
        runtime.used().bytes - bootstrap,
        super::lease::MODULE_CONTROL_BYTES + image_bytes
    );
    assert_eq!(modules[0].direct_max_steps(0, None), Some(7));
    drop(modules);
    assert_eq!(runtime.used().bytes, bootstrap);

    // Truncated metadata must fail and refund every reservation.
    let bad_meta = [LinkedActor {
        direct_meta_bytes: 8,
        ..actors[0]
    }];
    // SAFETY: Rejected on metadata length check before reading past bounds.
    let err = unsafe {
        ScalarModule::load_linked_accounted(&manifest_bytes, &bad_meta, image_bytes, &runtime)
    }
    .err()
    .unwrap();
    assert!(err.contains("shorter"), "{err}");
    assert_eq!(runtime.used().bytes, bootstrap);

    // Actor count mismatch must fail and refund every reservation.
    // SAFETY: Rejected on actor count check.
    let err =
        unsafe { ScalarModule::load_linked_accounted(&manifest_bytes, &[], image_bytes, &runtime) }
            .err()
            .unwrap();
    assert!(err.contains("actor count"), "{err}");
    assert_eq!(runtime.used().bytes, bootstrap);

    // Handler count mismatch must fail and refund every reservation.
    let bad_handlers = [LinkedActor {
        handler_count: 0,
        handlers: std::ptr::null(),
        direct_handlers: std::ptr::null(),
        ..actors[0]
    }];
    // SAFETY: Rejected on handler count check.
    let err = unsafe {
        ScalarModule::load_linked_accounted(&manifest_bytes, &bad_handlers, image_bytes, &runtime)
    }
    .err()
    .unwrap();
    assert!(err.contains("handler count"), "{err}");
    assert_eq!(runtime.used().bytes, bootstrap);

    // Quota exhaustion below `control + image_bytes` fails cleanly with full refund.
    let tight = ResourceAccount::runtime_accounted(Resources {
        bytes: bootstrap + super::lease::MODULE_CONTROL_BYTES + image_bytes - 1,
        ..Resources::default()
    })
    .unwrap();
    let tight_base = tight.used().bytes;
    // SAFETY: Fails during lease reservation before reading pointers.
    let err = unsafe {
        ScalarModule::load_linked_accounted(&manifest_bytes, &actors, image_bytes, &tight)
    }
    .err()
    .unwrap();
    assert!(err.contains("resource_exhausted"), "{err}");
    assert_eq!(tight.used().bytes, tight_base);
}

#[test]
fn inspect_object_for_linking_enforces_a2a_readonly_constraint() {
    use object::write::{Object, StandardSection, Symbol, SymbolSection};
    use object::{Architecture, BinaryFormat, Endianness, SymbolFlags, SymbolKind, SymbolScope};

    let (manifest_bytes, _) = load_test_fixture();
    let artifact = wings_artifact::ArtifactManifest::decode(&manifest_bytes).unwrap();
    let format = if cfg!(target_os = "macos") {
        BinaryFormat::MachO
    } else {
        BinaryFormat::Elf
    };
    let arch = if cfg!(target_arch = "aarch64") {
        Architecture::Aarch64
    } else {
        Architecture::X86_64
    };
    let mut obj = Object::new(format, arch, Endianness::Little);
    let text = obj.section_id(StandardSection::Text);
    let data = obj.section_id(StandardSection::Data);
    obj.append_section_data(text, &[0xd6, 0x5f, 0x03, 0xc0, 0xd6, 0x5f, 0x03, 0xc0], 4);
    obj.append_section_data(data, &[1, 2, 3, 4], 4);
    for (name, offset) in [
        (wings_artifact::initializer_symbol(0), 0u64),
        (wings_artifact::handler_symbol(0, 0), 4u64),
    ] {
        obj.add_symbol(Symbol {
            name: name.into_bytes(),
            value: offset,
            size: 4,
            kind: SymbolKind::Text,
            scope: SymbolScope::Linkage,
            weak: false,
            section: SymbolSection::Section(text),
            flags: SymbolFlags::None,
        });
    }
    let bytes = obj.write().unwrap();
    let err = wings_artifact::inspect_object_for_linking(&bytes, &artifact)
        .err()
        .unwrap();
    assert!(err.contains("writable section"), "{err}");
}
