use super::json_arena::{JNode, JsonView};
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RpcAllowlist(u128);

impl RpcAllowlist {
    pub fn select(spec: Option<&str>, entry: &ScalarModule) -> Result<Self, String> {
        let handlers = &entry.manifest().handlers;
        let base = entry.rpc_allowlist().map(|indices| {
            let mut mask = 0u128;
            for &index in indices {
                if index < 128 {
                    mask |= 1u128 << index;
                }
            }
            mask
        });
        let Some(spec) = spec else {
            return Ok(Self(base.unwrap_or(0)));
        };
        if spec.is_empty() {
            return Ok(Self(0));
        }
        let mut mask = 0u128;
        for name in spec.split(',') {
            let name = name.trim();
            if name.is_empty() {
                return Err("--rpc requires a comma-separated list of handler names".into());
            }
            let index = handlers
                .iter()
                .position(|handler| handler.name == name)
                .ok_or_else(|| format!("unknown --rpc handler '{name}'"))?;
            let schema = &handlers[index];
            if schema.is_system() || !schema.public {
                return Err(format!("--rpc handler '{name}' must be declared 'pub on'"));
            }
            if let Some(base_mask) = base
                && (base_mask & (1u128 << index)) == 0
            {
                return Err(format!(
                    "--rpc handler '{name}' exceeds the application's rpc allowlist"
                ));
            }
            mask |= 1u128 << index;
        }
        Ok(Self(mask))
    }

    #[inline]
    pub fn allows(self, index: usize) -> bool {
        index < 128 && (self.0 & (1u128 << index)) != 0
    }
}

#[derive(Serialize)]
pub(super) struct ErrorResponse<'msg> {
    pub(super) error: &'msg str,
}

#[derive(Debug)]
pub(super) enum RouteError {
    NotFound,
    BadRequest(String),
}

pub(super) enum RpcError {
    UnknownHandler(String),
    TargetNotFound,
    BadRequest(String),
    Backpressure(String),
    RoutePressure(&'static str, String),
    Unavailable,
    TimedOut,
    Cancelled,
    HandlerFailed,
}

impl RpcError {
    pub(super) fn http_status(&self) -> (u16, &'static str) {
        match self {
            Self::UnknownHandler(_) | Self::TargetNotFound => (404, "Not Found"),
            Self::BadRequest(_) => (400, "Bad Request"),
            Self::Backpressure(_) | Self::RoutePressure(..) | Self::Unavailable => {
                (503, "Service Unavailable")
            }
            Self::TimedOut => (504, "Gateway Timeout"),
            Self::Cancelled | Self::HandlerFailed => (500, "Internal Server Error"),
        }
    }

    pub(super) fn message(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::TargetNotFound => std::borrow::Cow::Borrowed("not_found"),
            Self::Unavailable => std::borrow::Cow::Borrowed("actor_unavailable"),
            Self::UnknownHandler(name) => {
                std::borrow::Cow::Owned(format!("unknown handler {name}"))
            }
            Self::BadRequest(msg) | Self::Backpressure(msg) | Self::RoutePressure(_, msg) => {
                std::borrow::Cow::Borrowed(msg)
            }
            Self::TimedOut => std::borrow::Cow::Borrowed("request timed out"),
            Self::Cancelled => std::borrow::Cow::Borrowed("request cancelled"),
            Self::HandlerFailed => std::borrow::Cow::Borrowed("managed actor handler failed"),
        }
    }

    pub(super) fn at_route(self, stage: &'static str) -> Self {
        use wings_runtime::{ResourceLevel, RuntimeError};
        match self {
            Self::Backpressure(msg)
                if msg == RuntimeError::ResourceExhausted(ResourceLevel::Process).as_str() =>
            {
                Self::RoutePressure(stage, msg)
            }
            other => other,
        }
    }

    pub(super) fn from_dispatch_error(err: String) -> Self {
        use wings_runtime::RuntimeError;
        if RuntimeError::is_backpressure(&err) {
            Self::Backpressure(err)
        } else if [
            RuntimeError::StalePid,
            RuntimeError::SchedulerClosed,
            RuntimeError::SchedulerDraining,
        ]
        .iter()
        .any(|error| err == error.as_str())
        {
            Self::Unavailable
        } else {
            Self::BadRequest(err)
        }
    }
}

impl From<RpcError> for String {
    fn from(err: RpcError) -> Self {
        err.message().into_owned()
    }
}

pub(super) enum RpcSubmission {
    Immediate,
    Pending(wings_runtime::IngressRequest),
}

pub(super) enum RpcMethod<'method> {
    Named(&'method str),
    Routed(&'method wings_runtime::HandlerId, Instant),
}

pub(super) enum RpcTarget<'app> {
    Fixed(SchedulerPid),
    Entry(ShardEntry<'app>),
}

pub(super) fn finish_rpc_outcome(
    adapter: &cli::Adapter,
    reply_type: Option<ValueType>,
    outcome: RequestOutcome,
    out: &mut Vec<u8>,
) -> Result<(), RpcError> {
    match outcome.into_reply_value(reply_type) {
        Ok(reply) => adapter
            .write_reply_value(out, Some(&reply))
            .map_err(RpcError::BadRequest),
        Err(RequestOutcome::TimedOut) => Err(RpcError::TimedOut),
        Err(RequestOutcome::Cancelled) => Err(RpcError::Cancelled),
        Err(_) => Err(RpcError::HandlerFailed),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_rpc(
    account: &ResourceAccount,
    adapter: &cli::Adapter,
    entry_module: &ScalarModule,
    entry_pid: SchedulerPid,
    allowlist: RpcAllowlist,
    handle: &SchedulerHandle,
    max_steps: u64,
    view: JsonView<'_>,
    message_name: &str,
    raw_args: &[JNode],
    byte_storage: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> Result<(), RpcError> {
    match submit_rpc(
        account,
        adapter,
        entry_module,
        RpcTarget::Fixed(entry_pid),
        allowlist,
        handle,
        max_steps,
        RpcMethod::Named(message_name),
        view,
        raw_args,
        byte_storage,
        out,
    )? {
        RpcSubmission::Immediate => Ok(()),
        RpcSubmission::Pending(mut request) => match wait_rpc_outcome(handle, &mut request)? {
            Some(outcome) => finish_rpc_outcome(adapter, Some(request.reply_type()), outcome, out),
            None => Err(RpcError::TimedOut),
        },
    }
}

fn wait_rpc_outcome(
    handle: &SchedulerHandle,
    request: &mut wings_runtime::IngressRequest,
) -> Result<Option<RequestOutcome>, RpcError> {
    if handle.virtual_now_ms().is_none() {
        return request
            .wait(Duration::from_secs(30))
            .map_err(RpcError::from_dispatch_error);
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(outcome) = request.try_take().map_err(RpcError::from_dispatch_error)? {
            return Ok(Some(outcome));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        if handle.wait_quiescent(Duration::from_secs(2)) {
            if let Some(outcome) = request.try_take().map_err(RpcError::from_dispatch_error)? {
                return Ok(Some(outcome));
            }
            if handle
                .advance_to_next_deadline()
                .map_err(RpcError::from_dispatch_error)?
                .is_none()
            {
                return Ok(None);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn submit_rpc(
    account: &ResourceAccount,
    adapter: &cli::Adapter,
    entry_module: &ScalarModule,
    target: RpcTarget<'_>,
    allowlist: RpcAllowlist,
    handle: &SchedulerHandle,
    max_steps: u64,
    method: RpcMethod<'_>,
    view: JsonView<'_>,
    raw_args: &[JNode],
    byte_storage: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> Result<RpcSubmission, RpcError> {
    let resolved;
    let (handler, deadline) = match method {
        RpcMethod::Named(name) => {
            if !wings_artifact::valid_name(name) {
                return Err(RpcError::BadRequest("invalid handler name".into()));
            }
            resolved = entry_module
                .handler(name)
                .map_err(|_| RpcError::UnknownHandler(name.to_string()))?;
            if !allowlist.allows(resolved.index) {
                return Err(RpcError::UnknownHandler(name.to_string()));
            }
            (&resolved, None)
        }
        RpcMethod::Routed(handler, deadline) => (handler, Some(deadline)),
    };
    let schema = handler.schema();
    let arg_count = schema
        .source_parameters
        .as_ref()
        .map_or(schema.parameters.len(), Vec::len);
    if raw_args.len() != arg_count {
        return Err(RpcError::BadRequest(
            "handler argument count mismatch".into(),
        ));
    }
    let parameter = |index: usize| {
        schema
            .source_parameters
            .as_ref()
            .map_or_else(|| schema.parameters[index].1, |types| types[index])
    };
    let entry_pid = match target {
        RpcTarget::Fixed(pid) => pid,
        RpcTarget::Entry(entry) if entry.keyed => {
            let key = raw_args
                .first()
                .filter(|_| parameter(0) == ValueType::Int)
                .and_then(|node| view.as_i64(*node))
                .ok_or_else(|| {
                    RpcError::BadRequest(
                        "expected an int partition key as the first argument".into(),
                    )
                })?;
            entry.pid_for_key(key)?
        }
        RpcTarget::Entry(entry) => entry.pid()?,
    };
    let mut dispatch = |values: &[MessageValue<'_>]| {
        if schema.reply.is_none() {
            handle
                .send_values(entry_pid, handler, values, max_steps)
                .map_err(RpcError::from_dispatch_error)?;
            adapter
                .write_reply_value(out, None)
                .map_err(RpcError::BadRequest)?;
            return Ok(RpcSubmission::Immediate);
        }
        let timeout = match deadline {
            Some(end) => end
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
                .ok_or(RpcError::TimedOut)?,
            None => SOCKET_IO_TIMEOUT,
        };
        match values {
            [] => handle.request(entry_pid, handler, &[], max_steps, timeout),
            [MessageValue::Int(value)] => {
                handle.request(entry_pid, handler, &[*value], max_steps, timeout)
            }
            _ => handle.request_values(entry_pid, handler, values, max_steps, timeout),
        }
        .map(RpcSubmission::Pending)
        .map_err(RpcError::from_dispatch_error)
    };
    if raw_args.is_empty() {
        return dispatch(&[]);
    }
    if raw_args.len() <= 4
        && (0..arg_count).all(|index| {
            matches!(
                parameter(index),
                ValueType::Int | ValueType::Float | ValueType::Bool | ValueType::Unit
            )
        })
    {
        let mut values = [MessageValue::Unit; 4];
        for (index, &node) in raw_args.iter().enumerate() {
            values[index] = scalar_arg(view, parameter(index), node)?;
        }
        return dispatch(&values[..arg_count]);
    }
    let records = &entry_module.manifest().records;
    let mut leaves: [(ValueType, JNode); 64] = [(ValueType::Unit, JNode::Null); 64];
    let mut leaf_count = 0usize;
    let mut node_budget = MAX_RECORD_REPLY_NODES;
    for (index, &val) in raw_args.iter().enumerate() {
        expand_json_param(
            view,
            records,
            parameter(index),
            val,
            &mut leaves,
            &mut leaf_count,
            &mut node_budget,
        )
        .map_err(RpcError::BadRequest)?;
    }

    let mut list_storage = [0i64; 64];
    let mut list_used = 0usize;
    let mut byte_count = 0usize;
    let mut bytes_only_count = 0usize;
    for &(ty, val) in &leaves[..leaf_count] {
        match ty {
            ValueType::StringRef => {
                let s = view
                    .as_str(val)
                    .ok_or_else(|| RpcError::BadRequest("expected a String argument".into()))?;
                if s.len() > 65536 - byte_count {
                    return Err(RpcError::BadRequest(
                        "message strings and bytes exceed 65536 total bytes".into(),
                    ));
                }
                byte_count += s.len();
            }
            ValueType::BytesRef => {
                let arr = extract_bytes_array(view, val).map_err(RpcError::BadRequest)?;
                if arr.len() > 65536 - byte_count {
                    return Err(RpcError::BadRequest(
                        "message strings and bytes exceed 65536 total bytes".into(),
                    ));
                }
                byte_count += arr.len();
                bytes_only_count += arr.len();
            }
            _ => {}
        }
    }
    let _byte_charge = if bytes_only_count > 0 {
        Some(
            account
                .reserve(Resources {
                    bytes: bytes_only_count as u64,
                    ..Resources::default()
                })
                .map_err(RpcError::from_dispatch_error)?,
        )
    } else {
        None
    };
    byte_storage.clear();
    if bytes_only_count > byte_storage.capacity() {
        byte_storage
            .try_reserve(bytes_only_count)
            .map_err(|e| RpcError::Backpressure(e.to_string()))?;
    }
    let mut segments = [(0usize, 0usize); 64];
    for (idx, &(ty, val)) in leaves[..leaf_count].iter().enumerate() {
        match ty {
            ValueType::ListRef => {
                let arr = view.as_array(val).ok_or_else(|| {
                    RpcError::BadRequest("expected an IntList array argument".into())
                })?;
                if arr.len() > 64 - list_used {
                    return Err(RpcError::BadRequest(
                        "message lists exceed 64 total integers".into(),
                    ));
                }
                let start = list_used;
                for &item in arr {
                    let n = view.as_i64(item).ok_or_else(|| {
                        RpcError::BadRequest("expected i64 elements in IntList".into())
                    })?;
                    list_storage[list_used] = n;
                    list_used += 1;
                }
                segments[idx] = (start, arr.len());
            }
            ValueType::BytesRef => {
                let arr = extract_bytes_array(view, val).map_err(RpcError::BadRequest)?;
                let start = byte_storage.len();
                for &item in arr {
                    let b = view
                        .as_u64(item)
                        .and_then(|n| u8::try_from(n).ok())
                        .ok_or_else(|| {
                            RpcError::BadRequest("expected 0..=255 byte elements".into())
                        })?;
                    byte_storage.push(b);
                }
                segments[idx] = (start, arr.len());
            }
            _ => {}
        }
    }

    let mut message_values = [MessageValue::Unit; 64];
    for (idx, &(ty, val)) in leaves[..leaf_count].iter().enumerate() {
        message_values[idx] = match ty {
            ValueType::Int | ValueType::Float | ValueType::Bool | ValueType::Unit => {
                scalar_arg(view, ty, val)?
            }
            ValueType::StringRef => MessageValue::String(
                view.as_str(val)
                    .ok_or_else(|| RpcError::BadRequest("expected a String argument".into()))?,
            ),
            ValueType::ListRef => {
                let (start, len) = segments[idx];
                MessageValue::IntList(&list_storage[start..start + len])
            }
            ValueType::BytesRef => {
                let (start, len) = segments[idx];
                MessageValue::Bytes(&byte_storage[start..start + len])
            }
            ValueType::RecordRef(_) => unreachable!("records expanded to leaves"),
            ValueType::JsonRef => {
                return Err(RpcError::BadRequest(
                    "json arguments are not supported at the CLI boundary; pass str and parse inside the actor".into(),
                ));
            }
            ValueType::TypedListRef(_) => {
                return Err(RpcError::BadRequest(
                    "generic typed lists are not supported as CLI JSON arguments".into(),
                ));
            }
            ValueType::Pid | ValueType::RequestId | ValueType::MapRef(_) => {
                return Err(RpcError::BadRequest(
                    "process capabilities and maps are not JSON arguments".into(),
                ));
            }
        };
    }

    dispatch(&message_values[..leaf_count])
}

fn scalar_arg(
    view: JsonView<'_>,
    ty: ValueType,
    node: JNode,
) -> Result<MessageValue<'static>, RpcError> {
    match ty {
        ValueType::Int => view
            .as_i64(node)
            .map(MessageValue::Int)
            .ok_or("expected an i64 argument"),
        ValueType::Float => view
            .as_f64(node)
            .map(MessageValue::Float)
            .ok_or("expected an f64 argument"),
        ValueType::Bool => view
            .as_bool(node)
            .map(MessageValue::Bool)
            .ok_or("expected a Bool argument"),
        ValueType::Unit => view
            .is_null(node)
            .then_some(MessageValue::Unit)
            .ok_or("expected null for Unit"),
        _ => unreachable!("non-scalar parameter"),
    }
    .map_err(|message| RpcError::BadRequest(message.into()))
}

#[test]
fn scalar_json_arguments_preserve_types_and_integer_bounds() {
    let mut scratch = super::json_arena::JsonScratch::default();
    let Ok((view, _, args)) = scratch.parse_http_route(
        "/check",
        b"[9223372036854775807,1.5,true,null,9223372036854775808]",
    ) else {
        panic!("invalid fixture")
    };
    for (index, (ty, expected)) in [
        (ValueType::Int, MessageValue::Int(i64::MAX)),
        (ValueType::Float, MessageValue::Float(1.5)),
        (ValueType::Bool, MessageValue::Bool(true)),
        (ValueType::Unit, MessageValue::Unit),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(scalar_arg(view, ty, args[index]).ok(), Some(expected));
        assert!(matches!(
            scalar_arg(view, ty, args[index + 1]),
            Err(RpcError::BadRequest(_))
        ));
    }
    assert!(scalar_arg(view, ValueType::Int, args[4]).is_err());
}
