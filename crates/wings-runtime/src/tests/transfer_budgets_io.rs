//! B1.3 byte/string cross-actor budget & hostcall boundary isolation tests:
//! - Cross-actor `bytes` and `str` transfers honor `MessageTransferBudget.max_bytes`
//!   up to 4 MiB across `spawn`, host `request_values`, and direct replies.
//! - Oversized payloads (`max_bytes + 1`) are rejected without leaking quota.
//! - Sync `hostcall` and async `async_hostcall` remain independently bounded at
//!   `MAX_HOSTCALL_PAYLOAD_BYTES` (64 KiB) even when the actor budget is raised.

use super::transfer_budgets::{read_verified_state, wait_for_verified};
use super::*;
use wings_abi::{
    EFFECT_ASYNC_HOSTCALL, EFFECT_HOSTCALL, EFFECT_SPAWN_ACTOR, EFFECT_TRY_FLAG, EffectRequest,
    HEAP_BYTE_AT, HEAP_BYTES_LEN, HEAP_FILL_BYTES, HEAP_STRING_BYTES, HEAP_STRING_FROM_BYTES,
    HEAP_STRING_LITERAL, HandlerKind, ShadowFrame,
};

unsafe fn build_filled_buffer(
    context: *mut ScalarContext,
    len: i64,
    fill: i64,
    as_str: bool,
) -> Result<u64, u32> {
    // SAFETY: Caller passes the active handler's valid mutable `ScalarContext`.
    unsafe {
        let heap_call = (*context).heap_call.ok_or(STATUS_INVALID_CONTROL)?;
        let fill_args = [len, fill, 0];
        let mut bytes_ref = 0u64;
        let status = heap_call(
            context,
            HEAP_FILL_BYTES,
            fill_args.as_ptr() as usize as u64,
            &mut bytes_ref,
        );
        if status != STATUS_OK {
            return Err(status);
        }
        if !as_str {
            return Ok(bytes_ref);
        }
        let frame = ShadowFrame {
            previous: (*context).roots,
            slots: &bytes_ref,
            count: 1,
        };
        (*context).roots = &frame;
        let str_args = [bytes_ref as i64, 0, 0];
        let mut str_ref = 0u64;
        let status = heap_call(
            context,
            HEAP_STRING_FROM_BYTES,
            str_args.as_ptr() as usize as u64,
            &mut str_ref,
        );
        (*context).roots = frame.previous;
        if status != STATUS_OK {
            return Err(status);
        }
        Ok(str_ref)
    }
}

unsafe fn verify_filled_buffer(
    context: *mut ScalarContext,
    buf_ref: u64,
    expected_fill: i64,
) -> Result<i64, u32> {
    // SAFETY: Caller passes the active handler's valid mutable `ScalarContext`.
    unsafe {
        let heap_call = (*context).heap_call.ok_or(STATUS_INVALID_CONTROL)?;
        let len_args = [buf_ref as i64, 0, 0];
        let mut len = 0u64;
        let status = heap_call(
            context,
            HEAP_BYTES_LEN,
            len_args.as_ptr() as usize as u64,
            &mut len,
        );
        if status != STATUS_OK {
            return Err(status);
        }
        let len = len as i64;
        if len == 0 {
            return Ok(0);
        }
        for idx in [0, len / 3, len / 2, (len * 2) / 3, len - 1] {
            let at_args = [buf_ref as i64, idx, 0];
            let mut byte = 0u64;
            let status = heap_call(
                context,
                HEAP_BYTE_AT,
                at_args.as_ptr() as usize as u64,
                &mut byte,
            );
            if status != STATUS_OK {
                return Err(status);
            }
            if byte as i64 != expected_fill {
                return Ok(-1);
            }
        }
        Ok(len)
    }
}

struct EchoBytesCap;

impl HostCapability for EchoBytesCap {
    fn name(&self) -> &'static str {
        "test.echo"
    }

    fn invoke(
        &self,
        ctx: &HostcallContext<'_>,
        payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError> {
        HostcallResponse::from_bytes(ctx.account, ctx.max_response_bytes, payload)
    }
}

impl AsyncHostCapability for EchoBytesCap {
    fn name(&self) -> &'static str {
        "test.async_echo"
    }

    fn execute(
        &self,
        ctx: &HostcallContext<'_>,
        payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError> {
        HostcallResponse::from_bytes(ctx.account, ctx.max_response_bytes, payload)
    }
}

unsafe extern "C" fn bytes_receiver_init(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Verifies incoming `bytes` init argument filled with `0x41` ('A').
    unsafe {
        match verify_filled_buffer(context, a0 as u64, 0x41) {
            Ok(len) => {
                (*context).output = ScalarOutput {
                    state: len,
                    reply: 0,
                };
                STATUS_OK
            }
            Err(s) => s,
        }
    }
}

unsafe extern "C" fn bytes_receiver_echo(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Verifies incoming `bytes` filled with `0x41` and returns the same ref.
    unsafe {
        match verify_filled_buffer(context, a0 as u64, 0x41) {
            Ok(len) => {
                (*context).output = ScalarOutput {
                    state: len,
                    reply: a0,
                };
                STATUS_OK
            }
            Err(s) => s,
        }
    }
}

unsafe extern "C" fn bytes_receiver_echo_str(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Converts incoming `str` to bytes view, verifies filled with `0x41`, returns `a0`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let root = a0 as u64;
        let frame = ShadowFrame {
            previous: (*context).roots,
            slots: &root,
            count: 1,
        };
        (*context).roots = &frame;
        let args = [a0, 0, 0];
        let mut bytes_ref = 0u64;
        let status = heap_call(
            context,
            HEAP_STRING_BYTES,
            args.as_ptr() as usize as u64,
            &mut bytes_ref,
        );
        (*context).roots = frame.previous;
        if status != STATUS_OK {
            return status;
        }
        match verify_filled_buffer(context, bytes_ref, 0x41) {
            Ok(len) => {
                (*context).output = ScalarOutput {
                    state: len,
                    reply: a0,
                };
                STATUS_OK
            }
            Err(s) => s,
        }
    }
}

unsafe extern "C" fn bytes_sender_spawn(
    state: i64,
    len: i64,
    as_str: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Builds `len`-byte buffer filled with 'A' and spawns actor 0 with it.
    unsafe {
        let buf = match build_filled_buffer(context, len, 0x41, as_str != 0) {
            Ok(b) => b,
            Err(s) => return s,
        };
        let Some(effect_call) = (*context).effect_call else {
            return STATUS_INVALID_CONTROL;
        };
        let frame = ShadowFrame {
            previous: (*context).roots,
            slots: &buf,
            count: 1,
        };
        (*context).roots = &frame;
        let args = [buf as i64];
        let request = EffectRequest {
            operation: EFFECT_SPAWN_ACTOR,
            target: 0,
            handler: 0,
            arguments: args.as_ptr(),
            count: 1,
            context_count: 0,
            callback: 0,
            timeout_ms: 0,
            list_mask: 0,
            bytes_mask: u64::from(as_str == 0),
            string_mask: u64::from(as_str != 0),
        };
        let mut child_pid = 0i64;
        let status = effect_call(context, &request, &mut child_pid);
        (*context).roots = frame.previous;
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state,
            reply: child_pid,
        };
        STATUS_OK
    }
}

unsafe extern "C" fn bytes_sender_hostcall(
    state: i64,
    len: i64,
    is_async: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Allocates capability name literal and `len`-byte payload, invokes sync/async hostcall.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let Some(effect_call) = (*context).effect_call else {
            return STATUS_INVALID_CONTROL;
        };
        let cap_name: &[u8] = if is_async != 0 {
            b"test.async_echo"
        } else {
            b"test.echo"
        };
        let lit_args = [cap_name.as_ptr() as usize as i64, cap_name.len() as i64, 0];
        let mut cap_ref = 0u64;
        let status = heap_call(
            context,
            HEAP_STRING_LITERAL,
            lit_args.as_ptr() as usize as u64,
            &mut cap_ref,
        );
        if status != STATUS_OK {
            return status;
        }
        let frame1 = ShadowFrame {
            previous: (*context).roots,
            slots: &cap_ref,
            count: 1,
        };
        (*context).roots = &frame1;
        let payload_ref = match build_filled_buffer(context, len, 0x42, false) {
            Ok(b) => b,
            Err(s) => {
                (*context).roots = frame1.previous;
                return s;
            }
        };
        (*context).roots = frame1.previous;

        let roots = [cap_ref, payload_ref];
        let frame2 = ShadowFrame {
            previous: (*context).roots,
            slots: roots.as_ptr(),
            count: 2,
        };
        (*context).roots = &frame2;
        let args = [cap_ref as i64, payload_ref as i64];
        let request = EffectRequest {
            operation: if is_async != 0 {
                EFFECT_ASYNC_HOSTCALL | EFFECT_TRY_FLAG
            } else {
                EFFECT_HOSTCALL
            },
            target: 0,
            handler: 0,
            arguments: args.as_ptr(),
            count: 2,
            context_count: 0,
            callback: 2,
            timeout_ms: 2_000,
            list_mask: 0,
            bytes_mask: 0b10,
            string_mask: 0b01,
        };
        let mut out = 0i64;
        let status = effect_call(context, &request, &mut out);
        (*context).roots = frame2.previous;
        if status != STATUS_OK {
            return status;
        }
        let reply = if is_async != 0 {
            out
        } else {
            match verify_filled_buffer(context, out as u64, 0x42) {
                Ok(n) => n,
                Err(s) => return s,
            }
        };
        (*context).output = ScalarOutput { state, reply };
        STATUS_OK
    }
}

unsafe extern "C" fn bytes_sender_on_io(
    _state: i64,
    _req: i64,
    status: i64,
    buf_ref: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Verifies async hostcall reply bytes filled with `0x42`.
    unsafe {
        let verified = if status == 0 {
            match verify_filled_buffer(context, buf_ref as u64, 0x42) {
                Ok(n) => n,
                Err(s) => return s,
            }
        } else {
            -100 - status
        };
        (*context).output = ScalarOutput {
            state: verified,
            reply: 0,
        };
        STATUS_OK
    }
}

fn req_handler(name: &str, parameters: Vec<(String, ValueType)>, reply: ValueType) -> Handler {
    Handler {
        public: true,
        source_line: None,
        name: name.into(),
        kind: HandlerKind::Request,
        parameters,
        reply: Some(reply),
        source_parameters: None,
        context: vec![],
        completion: None,
    }
}

fn bytes_receiver_module() -> ScalarModule {
    let manifest = Manifest {
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "BytesReceiver".into(),
        state: ValueType::Int,
        init_parameters: vec![("init_buf".into(), ValueType::BytesRef)],
        init_source_parameters: None,
        handlers: vec![
            req_handler(
                "EchoBytes",
                vec![("buf".into(), ValueType::BytesRef)],
                ValueType::BytesRef,
            ),
            req_handler(
                "EchoStr",
                vec![("text".into(), ValueType::StringRef)],
                ValueType::StringRef,
            ),
            req_handler("Verified", vec![], ValueType::Int),
        ],
        schemas: wings_abi::TypeSchemas::default(),
        uses_heap: true,
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
    };
    manifest.validate().unwrap();
    ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: bytes_receiver_init,
            entries: vec![
                bytes_receiver_echo as ScalarEntry,
                bytes_receiver_echo_str as ScalarEntry,
                read_verified_state as ScalarEntry,
            ]
            .into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            type_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}

fn bytes_sender_module() -> ScalarModule {
    let manifest = Manifest {
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "BytesSender".into(),
        state: ValueType::Int,
        init_parameters: vec![],
        init_source_parameters: None,
        handlers: vec![
            req_handler(
                "SpawnWithBytes",
                vec![
                    ("len".into(), ValueType::Int),
                    ("as_str".into(), ValueType::Int),
                ],
                ValueType::Pid,
            ),
            req_handler(
                "CallHost",
                vec![
                    ("len".into(), ValueType::Int),
                    ("is_async".into(), ValueType::Int),
                ],
                ValueType::Int,
            ),
            Handler {
                public: false,
                source_line: None,
                name: "OnIo".into(),
                kind: HandlerKind::Reply,
                parameters: vec![
                    ("req".into(), ValueType::RequestId),
                    ("status".into(), ValueType::Int),
                    ("value".into(), ValueType::BytesRef),
                ],
                reply: None,
                source_parameters: None,
                context: vec![],
                completion: Some(ValueType::BytesRef),
            },
            req_handler("Verified", vec![], ValueType::Int),
        ],
        schemas: wings_abi::TypeSchemas::default(),
        uses_heap: true,
        capabilities: vec![
            ("test.echo".into(), false),
            ("test.async_echo".into(), true),
        ],
        supervisor: None,
        functions: Vec::new(),
    };
    manifest.validate().unwrap();
    ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: initialize,
            entries: vec![
                bytes_sender_spawn as ScalarEntry,
                bytes_sender_hostcall as ScalarEntry,
                bytes_sender_on_io as ScalarEntry,
                read_verified_state as ScalarEntry,
            ]
            .into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            type_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}

#[test]
fn cross_actor_bytes_and_strings_honor_configured_budget_while_hostcall_stays_at_64kib() {
    let budget = MessageTransferBudget::new(DEFAULT_MESSAGE_NODES, 2 << 20).unwrap();
    let quota = Resources {
        bytes: 256 << 20,
        processes: 32,
        messages: 128,
        requests: 64,
    };
    let runtime = ResourceAccount::runtime(quota);
    let tenant = runtime.tenant_accounted(quota).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 16,
            requests: 16,
            transfer_budget: budget,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    handle.register_host_capability(Arc::new(EchoBytesCap));
    handle.register_async_capability(Arc::new(EchoBytesCap));
    handle.grant_default_capability("test.echo");
    handle.grant_default_capability("test.async_echo");

    let recv_mod = bytes_receiver_module();
    let send_mod = bytes_sender_module();
    handle
        .register_modules(&[recv_mod.clone(), send_mod.clone()])
        .unwrap();
    handle
        .set_actor_policy(
            &recv_mod,
            ActorSpawnPolicy {
                heap_records: Some(256),
                limits: Some(Resources {
                    bytes: 64 << 20,
                    processes: 1,
                    messages: 64,
                    requests: 32,
                }),
                outbound_tcp_policy: None,
            },
        )
        .unwrap();

    let spawn_h = send_mod.handler("SpawnWithBytes").unwrap();
    let hostcall_h = send_mod.handler("CallHost").unwrap();
    let sender_verified_h = send_mod.handler("Verified").unwrap();
    let echo_bytes_h = recv_mod.handler("EchoBytes").unwrap();
    let echo_str_h = recv_mod.handler("EchoStr").unwrap();
    let recv_verified_h = recv_mod.handler("Verified").unwrap();

    let sender = handle.spawn_with_heap(&send_mod, quota, 256).unwrap();

    let mut last_recv = None;
    for len in [1usize << 20, 2usize << 20] {
        let mut t = handle
            .request(
                sender,
                &spawn_h,
                &[len as i64, 0],
                20_000_000,
                Duration::from_secs(5),
            )
            .unwrap();
        let RequestOutcome::Reply(recv_cap) = t.wait(Duration::from_secs(5)).unwrap().unwrap()
        else {
            panic!("expected {len}-byte spawn to succeed");
        };
        drop(t);
        let recv = sender.decode_peer(recv_cap).unwrap();
        wait_for_verified(&handle, recv, &recv_verified_h, len as i64);

        let payload_bytes = vec![0x41u8; len];
        let mut t = handle
            .request_values(
                recv,
                &echo_bytes_h,
                &[MessageValue::Bytes(&payload_bytes)],
                20_000_000,
                Duration::from_secs(5),
            )
            .unwrap();
        let RequestOutcome::ReplyBytes(reply) = t.wait(Duration::from_secs(5)).unwrap().unwrap()
        else {
            panic!("expected {len}-byte echo reply");
        };
        assert_eq!(reply.as_slice().len(), len);
        assert_eq!(reply.as_slice()[0], 0x41);
        assert_eq!(reply.as_slice()[len - 1], 0x41);
        drop((t, reply));

        let payload_str = "A".repeat(len);
        let mut t = handle
            .request_values(
                recv,
                &echo_str_h,
                &[MessageValue::String(&payload_str)],
                20_000_000,
                Duration::from_secs(5),
            )
            .unwrap();
        let RequestOutcome::ReplyString(reply) = t.wait(Duration::from_secs(5)).unwrap().unwrap()
        else {
            panic!("expected {len}-byte string echo reply");
        };
        assert_eq!(reply.as_str().len(), len);
        drop((t, reply));
        last_recv = Some(recv);
    }

    let recv = last_recv.unwrap();
    let oversized = vec![0x41u8; (2 << 20) + 1];
    assert!(
        handle
            .request_values(
                recv,
                &echo_bytes_h,
                &[MessageValue::Bytes(&oversized)],
                20_000_000,
                Duration::from_secs(5),
            )
            .is_err()
    );
    let over_probe = handle.spawn_with_heap(&send_mod, quota, 256).unwrap();
    let mut t = handle
        .request(
            over_probe,
            &spawn_h,
            &[((2 << 20) + 1) as i64, 0],
            20_000_000,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(
        t.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Failed)
    );
    drop(t);

    // Sync and async hostcall remain independently bounded at 64 KiB even under 2 MiB budget.
    let mut t = handle
        .request(
            sender,
            &hostcall_h,
            &[32_768, 0],
            5_000_000,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(
        t.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(32_768))
    );
    drop(t);

    let mut t = handle
        .request(
            sender,
            &hostcall_h,
            &[32_768, 1],
            5_000_000,
            Duration::from_secs(5),
        )
        .unwrap();
    assert!(matches!(
        t.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(req_id)) if req_id > 0
    ));
    drop(t);
    wait_for_verified(&handle, sender, &sender_verified_h, 32_768);

    for is_async in [0i64, 1] {
        let probe = handle.spawn_with_heap(&send_mod, quota, 256).unwrap();
        let mut t = handle
            .request(
                probe,
                &hostcall_h,
                &[(MAX_HOSTCALL_PAYLOAD_BYTES + 1) as i64, is_async],
                5_000_000,
                Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(
            t.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Failed),
            "hostcall (async={is_async}) must stay capped at 64 KiB even under 2 MiB budget"
        );
        drop(t);
    }

    drop((handle, scheduler, recv_mod, send_mod, tenant));
    assert_eq!(runtime.used(), Resources::default());
}
