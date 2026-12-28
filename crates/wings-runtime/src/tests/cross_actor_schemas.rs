use super::*;
use std::time::Instant;
use wings_abi::{
    EFFECT_REQUEST_ACTOR, EFFECT_SEND_ACTOR, EFFECT_TRY_FLAG, EffectRequest, HEAP_EMPTY_INTS,
    HEAP_HEAD_REF, HEAP_MAP_EMPTY, HEAP_MAP_LEN, HEAP_MAP_SET, HEAP_MAP_VAL_AT, HEAP_PREPEND_REF,
    HEAP_RECORD_FIELD, HEAP_RECORD_NEW, HEAP_STRING_LITERAL, HandlerKind, MapSchema, RecordSchema,
    STATUS_FAILED, SUBMIT_REJECT_OTHER, ShadowFrame, TypeSchemas,
};

fn quota() -> Resources {
    Resources {
        bytes: 64 << 20,
        processes: 16,
        messages: 64,
        requests: 32,
    }
}

fn wait_scalar(mut ticket: IngressRequest) -> i64 {
    match ticket.wait(Duration::from_secs(3)).unwrap().unwrap() {
        RequestOutcome::Reply(val) => val,
        other => panic!("expected scalar reply, got {other:?}"),
    }
}

unsafe fn alloc_string(context: *mut ScalarContext, text: &str) -> Result<u64, u32> {
    // SAFETY: Caller passes the runtime's valid `ScalarContext` with an initialized `heap_call`.
    let Some(heap_call) = (unsafe { (*context).heap_call }) else {
        return Err(STATUS_INVALID_CONTROL);
    };
    let args = [text.as_ptr() as usize as i64, text.len() as i64, 0];
    let mut out = 0u64;
    // SAFETY: `context` is valid; `args` holds live UTF-8 pointer/len and `out` is writable.
    let status = unsafe {
        heap_call(
            context,
            HEAP_STRING_LITERAL,
            args.as_ptr() as usize as u64,
            &mut out,
        )
    };
    (status == STATUS_OK).then_some(out).ok_or(status)
}

unsafe fn build_items(
    context: *mut ScalarContext,
    item_schema: u64,
    id: i64,
    tag: &str,
) -> Result<u64, u32> {
    // SAFETY: Caller passes the runtime's valid `ScalarContext` with an initialized `heap_call`.
    let (Some(heap_call), prev_roots) = (unsafe { ((*context).heap_call, (*context).roots) })
    else {
        return Err(STATUS_INVALID_CONTROL);
    };
    // SAFETY: `context` is valid and `tag` lives across the string-literal allocation.
    let tag_ref = unsafe { alloc_string(context, tag) }?;

    let mut roots = [tag_ref, 0, 0];
    let mut frame = ShadowFrame {
        previous: prev_roots,
        slots: roots.as_ptr(),
        count: 1,
    };
    // SAFETY: `frame` and `roots` remain live until `(*context).roots` is restored below.
    unsafe { (*context).roots = &frame };

    let rec_args = [item_schema, id as u64, roots[0]];
    let mut item_ref = 0u64;
    // SAFETY: `context` is valid; `rec_args` matches `Item { id: Int, tag: StringRef }`.
    let status = unsafe {
        heap_call(
            context,
            HEAP_RECORD_NEW,
            rec_args.as_ptr() as usize as u64,
            &mut item_ref,
        )
    };
    if status != STATUS_OK {
        // SAFETY: Restoring `prev_roots` unlinks `frame` before returning.
        unsafe { (*context).roots = prev_roots };
        return Err(status);
    }

    roots[1] = item_ref;
    frame.slots = roots.as_ptr();
    frame.count = 2;
    // SAFETY: Rebinding `(*context).roots` publishes updated `frame.slots` and `frame.count`.
    unsafe { (*context).roots = &frame };

    let mut empty_ref = 0u64;
    // SAFETY: `context` is valid and `empty_ref` is writable.
    let status = unsafe { heap_call(context, HEAP_EMPTY_INTS, 0, &mut empty_ref) };
    if status != STATUS_OK {
        // SAFETY: Restoring `prev_roots` unlinks `frame` before returning.
        unsafe { (*context).roots = prev_roots };
        return Err(status);
    }

    roots[2] = empty_ref;
    frame.slots = roots.as_ptr();
    frame.count = 3;
    // SAFETY: Rebinding `(*context).roots` publishes updated `frame.slots` and `frame.count`.
    unsafe { (*context).roots = &frame };

    let mut list_ref = roots[2];
    // SAFETY: `context` is valid; `roots[1]` is a live record handle and `list_ref` holds the tail.
    let status = unsafe { heap_call(context, HEAP_PREPEND_REF, roots[1], &mut list_ref) };
    // SAFETY: Restoring `prev_roots` unlinks `frame` before `frame` leaves scope.
    unsafe { (*context).roots = prev_roots };
    (status == STATUS_OK).then_some(list_ref).ok_or(status)
}

unsafe fn build_scores(context: *mut ScalarContext, key: &str, value: i64) -> Result<u64, u32> {
    // SAFETY: Caller passes the runtime's valid `ScalarContext` with an initialized `heap_call`.
    let (Some(heap_call), prev_roots) = (unsafe { ((*context).heap_call, (*context).roots) })
    else {
        return Err(STATUS_INVALID_CONTROL);
    };
    // SAFETY: `context` is valid and `key` lives across the string-literal allocation.
    let key_ref = unsafe { alloc_string(context, key) }?;

    let mut roots = [key_ref, 0];
    let mut frame = ShadowFrame {
        previous: prev_roots,
        slots: roots.as_ptr(),
        count: 1,
    };
    // SAFETY: `frame` and `roots` remain live until `(*context).roots` is restored below.
    unsafe { (*context).roots = &frame };

    let mut map_ref = 0u64;
    // SAFETY: `context` is valid; flag `1` selects `MAP_FLAG_KEY_STR` (`map<str, int>`).
    let status = unsafe { heap_call(context, HEAP_MAP_EMPTY, 1, &mut map_ref) };
    if status != STATUS_OK {
        // SAFETY: Restoring `prev_roots` unlinks `frame` before returning.
        unsafe { (*context).roots = prev_roots };
        return Err(status);
    }

    roots[1] = map_ref;
    frame.slots = roots.as_ptr();
    frame.count = 2;
    // SAFETY: Rebinding `(*context).roots` publishes updated `frame.slots` and `frame.count`.
    unsafe { (*context).roots = &frame };

    let set_args = [roots[1] as i64, roots[0] as i64, value];
    let mut next_map = 0u64;
    // SAFETY: `context` is valid; `set_args` holds `[map, key_str, int_val]`.
    let status = unsafe {
        heap_call(
            context,
            HEAP_MAP_SET,
            set_args.as_ptr() as usize as u64,
            &mut next_map,
        )
    };
    // SAFETY: Restoring `prev_roots` unlinks `frame` before `frame` leaves scope.
    unsafe { (*context).roots = prev_roots };
    (status == STATUS_OK).then_some(next_map).ok_or(status)
}

unsafe fn read_first_item_id(
    context: *mut ScalarContext,
    item_schema: u64,
    list_ref: u64,
) -> Result<i64, u32> {
    // SAFETY: Caller passes the runtime's valid `ScalarContext` with an initialized `heap_call`.
    let Some(heap_call) = (unsafe { (*context).heap_call }) else {
        return Err(STATUS_INVALID_CONTROL);
    };
    let mut item_ref = 0u64;
    // SAFETY: `context` is valid and `list_ref` is a live non-empty ref list handle.
    let status = unsafe { heap_call(context, HEAP_HEAD_REF, list_ref, &mut item_ref) };
    if status != STATUS_OK {
        return Err(status);
    }
    let field_args = [item_schema, item_ref, 0];
    let mut id = 0u64;
    // SAFETY: `context` is valid; `field_args` reads field 0 (`id: Int`) of `item_schema`.
    let status = unsafe {
        heap_call(
            context,
            HEAP_RECORD_FIELD,
            field_args.as_ptr() as usize as u64,
            &mut id,
        )
    };
    (status == STATUS_OK).then_some(id as i64).ok_or(status)
}

unsafe fn read_first_map_val(context: *mut ScalarContext, map_ref: u64) -> Result<i64, u32> {
    // SAFETY: Caller passes the runtime's valid `ScalarContext` with an initialized `heap_call`.
    let Some(heap_call) = (unsafe { (*context).heap_call }) else {
        return Err(STATUS_INVALID_CONTROL);
    };
    let mut len = 0u64;
    // SAFETY: `context` is valid and `map_ref` is a live map handle.
    let status = unsafe { heap_call(context, HEAP_MAP_LEN, map_ref, &mut len) };
    if status != STATUS_OK {
        return Err(status);
    }
    if len != 1 {
        return Err(STATUS_INVALID_ROOT);
    }
    let val_args = [map_ref as i64, 0, 0];
    let mut val = 0u64;
    // SAFETY: `context` is valid; `val_args` reads value at index 0 of `map_ref`.
    let status = unsafe {
        heap_call(
            context,
            HEAP_MAP_VAL_AT,
            val_args.as_ptr() as usize as u64,
            &mut val,
        )
    };
    (status == STATUS_OK).then_some(val as i64).ok_or(status)
}

unsafe extern "C" fn responder_accept(
    state: i64,
    a0: i64,
    a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `a0` is an imported `[Item]` (schema 0) and `a1` is an imported `map<str, int>`.
    let id = match unsafe { read_first_item_id(context, 0, a0 as u64) } {
        Ok(val) => val,
        Err(status) => return status,
    };
    // SAFETY: `a1` is a rooted map handle for this handler invocation.
    let score = match unsafe { read_first_map_val(context, a1 as u64) } {
        Ok(val) => val,
        Err(status) => return status,
    };
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state: state + id + score,
            reply: 0,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn responder_get_items(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Responder defines `Item` at record schema index 0.
    let list_ref = match unsafe { build_items(context, 0, 42, "ok") } {
        Ok(val) => val,
        Err(status) => return status,
    };
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state,
            reply: list_ref as i64,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn responder_get_scores(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Responder defines `map<str, int>` at map schema index 0.
    let map_ref = match unsafe { build_scores(context, "k", 77) } {
        Ok(val) => val,
        Err(status) => return status,
    };
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state,
            reply: map_ref as i64,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn responder_get_batch(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid `ScalarContext` with an initialized `heap_call`.
    let (Some(heap_call), prev_roots) = (unsafe { ((*context).heap_call, (*context).roots) })
    else {
        return STATUS_INVALID_CONTROL;
    };
    // SAFETY: Responder defines `Item` at record schema index 0.
    let items_ref = match unsafe { build_items(context, 0, 42, "ok") } {
        Ok(val) => val,
        Err(status) => return status,
    };
    let mut roots = [items_ref, 0];
    let mut frame = ShadowFrame {
        previous: prev_roots,
        slots: roots.as_ptr(),
        count: 1,
    };
    // SAFETY: `frame` and `roots` stay live while building `scores` and `Batch`.
    unsafe { (*context).roots = &frame };

    // SAFETY: Responder defines `map<str, int>` at map schema index 0.
    let scores_ref = match unsafe { build_scores(context, "k", 77) } {
        Ok(val) => val,
        Err(status) => {
            // SAFETY: Restoring `prev_roots` unlinks `frame` before returning.
            unsafe { (*context).roots = prev_roots };
            return status;
        }
    };
    roots[1] = scores_ref;
    frame.slots = roots.as_ptr();
    frame.count = 2;
    // SAFETY: Rebinding `(*context).roots` publishes both roots before allocating `Batch`.
    unsafe { (*context).roots = &frame };

    // Responder defines `Batch` at record schema index 1.
    let batch_args = [1u64, roots[0], roots[1]];
    let mut batch_ref = 0u64;
    // SAFETY: `context` is valid; `batch_args` matches `Batch { items, scores }`.
    let status = unsafe {
        heap_call(
            context,
            HEAP_RECORD_NEW,
            batch_args.as_ptr() as usize as u64,
            &mut batch_ref,
        )
    };
    // SAFETY: Restoring `prev_roots` unlinks `frame` before returning.
    unsafe { (*context).roots = prev_roots };
    if status != STATUS_OK {
        return status;
    }
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state,
            reply: batch_ref as i64,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn read_state(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state,
            reply: state,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn caller_send_batch(
    state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid `ScalarContext` with `effect_call` populated.
    let (Some(effect_call), prev_roots) = (unsafe { ((*context).effect_call, (*context).roots) })
    else {
        return STATUS_INVALID_CONTROL;
    };
    // Caller defines `Item` at record schema index 1 (Responder uses index 0).
    // SAFETY: `context` is valid and `Item` is Caller's record schema 1.
    let items_ref = match unsafe { build_items(context, 1, 11, "msg") } {
        Ok(val) => val,
        Err(status) => return status,
    };
    let mut roots = [items_ref, 0];
    let mut frame = ShadowFrame {
        previous: prev_roots,
        slots: roots.as_ptr(),
        count: 1,
    };
    // SAFETY: `frame` and `roots` stay live across `build_scores` and `effect_call`.
    unsafe { (*context).roots = &frame };

    // SAFETY: `context` is valid; builds Caller's `map<str, int>` (map schema 1).
    let scores_ref = match unsafe { build_scores(context, "m", 29) } {
        Ok(val) => val,
        Err(status) => {
            // SAFETY: Restoring `prev_roots` unlinks `frame` before returning.
            unsafe { (*context).roots = prev_roots };
            return status;
        }
    };
    roots[1] = scores_ref;
    frame.slots = roots.as_ptr();
    frame.count = 2;
    // SAFETY: Rebinding `(*context).roots` publishes both arguments across `effect_call`.
    unsafe { (*context).roots = &frame };

    let args = [roots[0] as i64, roots[1] as i64];
    let request = EffectRequest {
        operation: EFFECT_SEND_ACTOR,
        handler: wings_abi::encode_actor_handler(1, 0).unwrap(),
        target: a0,
        arguments: args.as_ptr(),
        count: 2,
        context_count: 0,
        callback: 0,
        timeout_ms: 0,
        list_mask: 0b11,
        bytes_mask: 0,
        string_mask: 0,
    };
    let mut out = 0i64;
    // SAFETY: `context` is valid and unaliased; `args`, `request`, and `out` live for the call.
    let status = unsafe { effect_call(context, &request, &mut out) };
    // SAFETY: Restoring `prev_roots` unlinks `frame` before returning.
    unsafe { (*context).roots = prev_roots };
    if status != STATUS_OK {
        return status;
    }
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput { state, reply: 1 };
    }
    STATUS_OK
}

unsafe fn caller_request_impl(
    state: i64,
    target: i64,
    handler_idx: i64,
    callback_idx: i64,
    is_try: bool,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Caller passes the runtime's valid `ScalarContext` with `effect_call` populated.
    let Some(effect_call) = (unsafe { (*context).effect_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    let request = EffectRequest {
        operation: EFFECT_REQUEST_ACTOR | if is_try { EFFECT_TRY_FLAG } else { 0 },
        handler: wings_abi::encode_actor_handler(1, handler_idx as usize).unwrap(),
        target,
        arguments: std::ptr::null(),
        count: 0,
        context_count: 0,
        callback: callback_idx as u32,
        timeout_ms: 5_000,
        list_mask: 0,
        bytes_mask: 0,
        string_mask: 0,
    };
    let mut out = 0i64;
    // SAFETY: `context` is valid and unaliased; `request` and `out` live for the call.
    let status = unsafe { effect_call(context, &request, &mut out) };
    if status != STATUS_OK {
        return status;
    }
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput { state, reply: out };
    }
    STATUS_OK
}

unsafe extern "C" fn caller_ask(
    state: i64,
    a0: i64,
    a1: i64,
    a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Forwarded `ScalarContext` from runtime invocation.
    unsafe { caller_request_impl(state, a0, a1, a2, false, context) }
}

unsafe extern "C" fn caller_try_ask(
    state: i64,
    a0: i64,
    a1: i64,
    a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Forwarded `ScalarContext` from runtime invocation.
    unsafe { caller_request_impl(state, a0, a1, a2, true, context) }
}

unsafe extern "C" fn caller_on_items(
    state: i64,
    _a0: i64,
    a1: i64,
    a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    if a1 != 0 {
        return STATUS_FAILED;
    }
    // SAFETY: `a2` is an imported `[Item]` list (Caller schema 1) rooted by runtime incoming slots.
    let id = match unsafe { read_first_item_id(context, 1, a2 as u64) } {
        Ok(val) => val,
        Err(status) => return status,
    };
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state: state + (1i64 << 32) + id,
            reply: 0,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn caller_on_scores(
    state: i64,
    _a0: i64,
    a1: i64,
    a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    if a1 != 0 {
        return STATUS_FAILED;
    }
    // SAFETY: `a2` is an imported `map<str, int>` rooted by runtime incoming slots.
    let score = match unsafe { read_first_map_val(context, a2 as u64) } {
        Ok(val) => val,
        Err(status) => return status,
    };
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state: state + (1i64 << 32) + score,
            reply: 0,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn caller_on_batch(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `"OnBatch"` declares 4 parameters `(req, status, items, scores)`.
    let (status_code, items_ref, scores_ref) =
        unsafe { (*args.add(1), *args.add(2), *args.add(3)) };
    if status_code != 0 {
        return STATUS_FAILED;
    }
    // SAFETY: `items_ref` is an imported `[Item]` list (Caller schema 1) rooted by runtime incoming slots.
    let id = match unsafe { read_first_item_id(context, 1, items_ref as u64) } {
        Ok(val) => val,
        Err(status) => return status,
    };
    // SAFETY: `scores_ref` is an imported `map<str, int>` rooted by runtime incoming slots.
    let score = match unsafe { read_first_map_val(context, scores_ref as u64) } {
        Ok(val) => val,
        Err(status) => return status,
    };
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state: state + (1i64 << 32) + id + score,
            reply: 0,
        };
    }
    STATUS_OK
}

fn rec(name: &str, fields: &[(&str, ValueType)]) -> RecordSchema {
    RecordSchema {
        name: name.into(),
        fields: fields.iter().map(|(n, ty)| ((*n).into(), *ty)).collect(),
    }
}

fn mk_handler(
    name: &str,
    kind: HandlerKind,
    params: &[(&str, ValueType)],
    reply: Option<ValueType>,
    completion: Option<ValueType>,
) -> Handler {
    Handler {
        name: name.into(),
        public: !kind.is_system(),
        kind,
        parameters: params.iter().map(|(n, ty)| ((*n).into(), *ty)).collect(),
        reply,
        completion,
        context: Vec::new(),
        source_parameters: None,
        source_line: None,
    }
}

fn build_module(
    process: &str,
    handlers: Vec<Handler>,
    schemas: TypeSchemas,
    entries: Vec<ScalarEntry>,
) -> ScalarModule {
    let manifest = Manifest {
        capabilities: Vec::new(),
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: process.into(),
        state: ValueType::Int,
        init_parameters: Vec::new(),
        init_source_parameters: None,
        handlers,
        functions: Vec::new(),
        schemas,
        uses_heap: true,
        supervisor: None,
    };
    manifest.validate().unwrap();
    ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: initialize,
            entries: entries.into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            type_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}

fn responder_module() -> ScalarModule {
    use HandlerKind::{Message, Request};
    use ValueType::{Int, MapRef, RecordRef, StringRef, TypedListRef};
    build_module(
        "Responder",
        vec![
            mk_handler(
                "Accept",
                Message,
                &[("items", TypedListRef(0)), ("scores", MapRef(0))],
                None,
                None,
            ),
            mk_handler("GetItems", Request, &[], Some(TypedListRef(0)), None),
            mk_handler("GetScores", Request, &[], Some(MapRef(0)), None),
            mk_handler("GetBatch", Request, &[], Some(RecordRef(1)), None),
            mk_handler("Read", Request, &[], Some(Int), None),
        ],
        TypeSchemas {
            records: vec![
                rec("Item", &[("id", Int), ("tag", StringRef)]),
                rec(
                    "Batch",
                    &[("items", TypedListRef(0)), ("scores", MapRef(0))],
                ),
            ],
            lists: vec![RecordRef(0)],
            maps: vec![MapSchema {
                key: StringRef,
                value: Int,
            }],
        },
        vec![
            responder_accept as ScalarEntry,
            responder_get_items as ScalarEntry,
            responder_get_scores as ScalarEntry,
            responder_get_batch as ScalarEntry,
            read_state as ScalarEntry,
        ],
    )
}

fn caller_module() -> ScalarModule {
    use HandlerKind::{Reply, Request};
    use ValueType::{Bool, Int, MapRef, RecordRef, RequestId, StringRef, TypedListRef};
    let ask_params = [("target", Int), ("handler", Int), ("cb", Int)];
    build_module(
        "Caller",
        vec![
            mk_handler("SendBatch", Request, &[("target", Int)], Some(Int), None),
            mk_handler("Ask", Request, &ask_params, Some(Int), None),
            mk_handler("TryAsk", Request, &ask_params, Some(Int), None),
            mk_handler("Read", Request, &[], Some(Int), None),
            mk_handler(
                "OnItems",
                Reply,
                &[
                    ("req", RequestId),
                    ("status", Int),
                    ("items", TypedListRef(1)),
                ],
                None,
                None,
            ),
            mk_handler(
                "OnScores",
                Reply,
                &[("req", RequestId), ("status", Int), ("scores", MapRef(1))],
                None,
                None,
            ),
            mk_handler(
                "OnBatch",
                Reply,
                &[
                    ("req", RequestId),
                    ("status", Int),
                    ("items", TypedListRef(1)),
                    ("scores", MapRef(1)),
                ],
                None,
                Some(RecordRef(3)),
            ),
            mk_handler(
                "OnWrongItems",
                Reply,
                &[
                    ("req", RequestId),
                    ("status", Int),
                    ("items", TypedListRef(0)),
                ],
                None,
                None,
            ),
            mk_handler(
                "OnWrongScores",
                Reply,
                &[("req", RequestId), ("status", Int), ("scores", MapRef(0))],
                None,
                None,
            ),
        ],
        TypeSchemas {
            records: vec![
                rec("Unrelated", &[("flag", Bool)]),
                rec("Item", &[("id", Int), ("tag", StringRef)]),
                rec("Padding", &[("n", Int)]),
                rec(
                    "Batch",
                    &[("items", TypedListRef(1)), ("scores", MapRef(1))],
                ),
            ],
            lists: vec![Bool, RecordRef(1)],
            maps: vec![
                MapSchema {
                    key: Int,
                    value: Bool,
                },
                MapSchema {
                    key: StringRef,
                    value: Int,
                },
            ],
        },
        vec![
            caller_send_batch as ScalarEntry,
            caller_ask as ScalarEntry,
            caller_try_ask as ScalarEntry,
            read_state as ScalarEntry,
            caller_on_items as ScalarEntry,
            caller_on_scores as ScalarEntry,
            caller_on_batch as ScalarEntry,
            caller_on_items as ScalarEntry,
            caller_on_scores as ScalarEntry,
        ],
    )
}

#[test]
fn cross_actor_messages_and_replies_match_equivalent_schemas_at_different_indices() {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 8,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();

    let caller_mod = caller_module();
    let responder_mod = responder_module();
    handle
        .register_modules(&[caller_mod.clone(), responder_mod.clone()])
        .unwrap();

    let caller_pid = handle.spawn(&caller_mod, quota()).unwrap();
    let responder_pid = handle.spawn(&responder_mod, quota()).unwrap();
    let responder_cap = responder_pid.encode_capability();

    // 1. Cross-actor message send: Caller TypedListRef(1) + MapRef(1) -> Responder TypedListRef(0) + MapRef(0).
    let send_batch = caller_mod.handler("SendBatch").unwrap();
    let resp_read = responder_mod.handler("Read").unwrap();
    assert_eq!(
        wait_scalar(
            handle
                .request(
                    caller_pid,
                    &send_batch,
                    &[responder_cap],
                    4096,
                    Duration::from_secs(2),
                )
                .unwrap()
        ),
        1
    );
    assert_eq!(
        wait_scalar(
            handle
                .request(responder_pid, &resp_read, &[], 512, Duration::from_secs(2))
                .unwrap()
        ),
        11 + 29
    );

    // 2. Cross-actor requests: typed list (0 <-> 1), map (0 <-> 1), and nested record (1 <-> 3).
    let ask = caller_mod.handler("Ask").unwrap();
    for (responder_handler, caller_callback) in [(1, 4), (2, 5), (3, 6)] {
        let cap = wait_scalar(
            handle
                .request(
                    caller_pid,
                    &ask,
                    &[responder_cap, responder_handler, caller_callback],
                    4096,
                    Duration::from_secs(2),
                )
                .unwrap(),
        );
        assert!(cap > 0);
    }

    let caller_read = caller_mod.handler("Read").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut state = 0;
    while Instant::now() < deadline {
        state = wait_scalar(
            handle
                .request(caller_pid, &caller_read, &[], 512, Duration::from_secs(2))
                .unwrap(),
        );
        if (state >> 32) == 3 {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        state >> 32,
        3,
        "all three cross-actor replies must complete"
    );
    assert_eq!(state & 0xFFFF_FFFF, 42 + 77 + (42 + 77));

    // 3. Same numeric schema index (0 == 0) with incompatible definitions must be rejected.
    let try_ask = caller_mod.handler("TryAsk").unwrap();
    for (responder_handler, wrong_callback) in [(1, 7), (2, 8)] {
        assert_eq!(
            wait_scalar(
                handle
                    .request(
                        caller_pid,
                        &try_ask,
                        &[responder_cap, responder_handler, wrong_callback],
                        4096,
                        Duration::from_secs(2),
                    )
                    .unwrap()
            ),
            SUBMIT_REJECT_OTHER
        );
    }

    handle.stop(caller_pid).unwrap();
    handle.stop(responder_pid).unwrap();
    drop((handle, scheduler, caller_mod, responder_mod, tenant));
    assert_eq!(runtime.used(), Resources::default());
}
