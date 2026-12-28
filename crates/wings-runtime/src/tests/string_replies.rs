use super::*;

unsafe extern "C" fn return_string(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    static TEXT: [u8; 65536] = [97u8; 65536];
    // SAFETY: Runtime passes a 1-element `arguments` array matching the `"Get"` manifest signature.
    let length = unsafe { *arguments };
    let scratch = [TEXT.as_ptr() as usize as i64, length, 0];
    let mut reference = 0;
    // SAFETY: Runtime passes a valid mutable `ScalarContext` for this handler invocation.
    let Some(call) = (unsafe { (*context).heap_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    // SAFETY: `context` is valid, `scratch` points to static UTF-8 bytes, and `reference` is writable.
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
                state: 77,
                reply: reference as i64,
            }
        };
    }
    status
}

fn fixture() -> (
    ResourceAccount,
    ResourceAccount,
    ResourceAccount,
    StackPool,
    ScalarProcess,
) {
    let runtime = ResourceAccount::runtime(limits(32 << 20));
    let tenant = runtime.tenant(limits(24 << 20)).unwrap();
    let account = tenant.process(limits(16 << 20)).unwrap();
    let pool = StackPool::new_accounted(&tenant, 1, 0)
        .unwrap()
        .for_process(&account)
        .unwrap();
    let mut module = module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.manifest.handlers = vec![Handler {
        public: true,
        source_line: None,
        name: "Get".into(),
        kind: wings_abi::HandlerKind::Request,
        parameters: vec![("length".into(), ValueType::Int)],
        reply: Some(ValueType::StringRef),
        source_parameters: None,
        context: Vec::new(),
        completion: None,
    }];
    data.entries = vec![return_string as ScalarEntry].into_boxed_slice();
    data.manifest.validate().unwrap();
    let process = module.instantiate_with_heap(&pool, &account, 4).unwrap();
    (runtime, tenant, account, pool, process)
}

#[test]
fn string_replies_copy_exact_content_and_outlive_process_without_releasing_storage() {
    for length in [0, 1, 255, 256, 257, 65536] {
        let (runtime, tenant, account, pool, mut process) = fixture();
        assert!(
            process
                .invoke("Get", &[length])
                .unwrap_err()
                .contains("invoke_string")
        );
        assert!(!process.failed);
        let reply = process
            .invoke_string("Get", &[length], 4096, &CancellationToken::default())
            .unwrap();
        assert_eq!(reply.as_str(), "a".repeat(length as usize));
        assert_eq!(process.state, 77);
        let retained = reply.clone();
        assert_eq!(retained.as_str().as_ptr(), reply.as_str().as_ptr());
        drop((reply, process, pool, account, tenant));
        assert!(runtime.used().bytes >= length as u64);
        assert_eq!(retained.as_str(), "a".repeat(length as usize));
        drop(retained);
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn string_export_checks_total_budget_cancel_and_drop_without_committing_candidates() {
    for boundary in [0, 1, 16, 255, 256, 257, 300, 511] {
        let (runtime, tenant, account, pool, mut process) = fixture();
        let cancellation = CancellationToken::default();
        let mut execution = process
            .start_controlled(
                "Get",
                &[65536],
                4096,
                &cancellation,
                &PreemptionToken::default(),
            )
            .unwrap();
        for _ in 0..boundary {
            assert_eq!(execution.resume(1).unwrap(), ExecutionStatus::Suspended);
        }
        cancellation.cancel();
        assert!(execution.resume(1).unwrap_err().contains("cancelled"));
        assert_eq!(execution.snapshot().fault, Some(ExecutionFault::Cancelled));
        drop(execution);
        assert_eq!(process.state, 0);
        drop((process, pool, account, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
    for budget in [255, 256, 257, 512, 513, 515] {
        let (runtime, tenant, account, pool, mut process) = fixture();
        let result = process.invoke_string("Get", &[65536], budget, &CancellationToken::default());
        if budget == 515 {
            assert_eq!(result.unwrap().as_str(), "a".repeat(65536));
            assert_eq!(process.state, 77);
        } else {
            assert!(result.unwrap_err().contains("budget exhausted"));
            assert_eq!(process.state, 0);
        }
        drop((process, pool, account, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
    let (runtime, tenant, account, pool, mut process) = fixture();
    {
        let mut execution = process
            .start_controlled(
                "Get",
                &[65536],
                4096,
                &CancellationToken::default(),
                &PreemptionToken::default(),
            )
            .unwrap();
        for _ in 0..300 {
            assert_eq!(execution.resume(1).unwrap(), ExecutionStatus::Suspended);
        }
    }
    assert!(process.failed);
    assert_eq!(process.state, 0);
    drop((process, pool, account, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn string_reply_control_rejection_after_copy_rolls_back_and_preserves_old_state() {
    for level in 0..3 {
        let (runtime, tenant, account, pool, mut process) = fixture();
        let mut execution = process
            .start_controlled(
                "Get",
                &[65536],
                4096,
                &CancellationToken::default(),
                &PreemptionToken::default(),
            )
            .unwrap();
        for _ in 0..300 {
            assert_eq!(execution.resume(1).unwrap(), ExecutionStatus::Suspended);
        }
        let denied = [&runtime, &tenant, &account][level];
        let blocker = denied
            .reserve(Resources {
                bytes: denied.limit().bytes - denied.used().bytes,
                ..Resources::default()
            })
            .unwrap();
        assert!(
            execution
                .resume(u64::MAX)
                .unwrap_err()
                .contains("heap exhausted")
        );
        drop((execution, blocker));
        assert_eq!(process.state, 0);
        drop((process, pool, account, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}
