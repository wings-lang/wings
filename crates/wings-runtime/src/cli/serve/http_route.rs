use super::reactor::{PendingResponse, ReactorBuffers, ReactorConn};
use super::rpc::{RpcEnv, RpcMethod, RpcPayload, RpcSubmission, RpcTarget, submit_rpc};
use super::*;
use wings_runtime::HandlerId;

pub struct HttpRoute<'app> {
    pub(super) lookup: HandlerId,
    pub target: &'app ScalarModule,
    actions: Vec<HandlerId>,
    _charge: wings_runtime::Reservation,
}

pub(super) enum RouteStart {
    NotMatched,
    Immediate,
    Pending {
        response: PendingResponse,
        consume_body: bool,
    },
}

pub(super) struct PendingRoute {
    registry: SchedulerPid,
    key: i64,
    handler: usize,
    pub(super) body_len: usize,
    deadline: Instant,
}

/// Parsed HTTP route request slice passed to `HttpRoute::start`.
pub(super) struct HttpRouteRequest<'a> {
    pub(super) path: &'a str,
    pub(super) body: &'a [u8],
    pub(super) http_close: bool,
    pub(super) now: Instant,
}

impl<'app> HttpRoute<'app> {
    pub fn select(
        spec: Option<&str>,
        entry: &ScalarModule,
        modules: &'app [ScalarModule],
        account: &ResourceAccount,
    ) -> Result<Option<Self>, String> {
        let table = entry.http_table();
        if let Some(spec) = spec {
            let route = Self::resolve(spec, entry, modules, account)?;
            if let Some(table) = table
                && (table.lookup != route.lookup.index
                    || !std::ptr::eq(route.target, &modules[table.target])
                    || route
                        .actions
                        .iter()
                        .any(|action| !table.actions.contains(&action.index)))
            {
                return Err("--http-route exceeds the application's http_route".into());
            }
            return Ok(Some(route));
        }
        let Some(table) = table else { return Ok(None) };
        let target = modules.get(table.target).ok_or("missing route target")?;
        let charge = account.reserve(Resources {
            bytes: (table.actions.len() * std::mem::size_of::<HandlerId>()) as u64,
            ..Resources::default()
        })?;
        let mut actions = Vec::new();
        actions
            .try_reserve_exact(table.actions.len())
            .map_err(|err| err.to_string())?;
        for &index in &table.actions {
            actions.push(target.handler_by_index(index)?);
        }
        Ok(Some(Self {
            lookup: entry.handler_by_index(table.lookup)?,
            target,
            actions,
            _charge: charge,
        }))
    }

    pub fn resolve(
        spec: &str,
        entry: &ScalarModule,
        modules: &'app [ScalarModule],
        account: &ResourceAccount,
    ) -> Result<Self, String> {
        let mut fields = spec.split(':');
        let (Some(lookup), Some(actor), Some(actions), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err("--http-route requires lookup:Actor:handler,...".into());
        };
        let lookup = entry.handler(lookup)?;
        let schema = lookup.schema();
        if schema.is_system()
            || !schema.public
            || schema.reply != Some(ValueType::Pid)
            || !matches!(schema.parameters.as_slice(), [(_, ValueType::Int)])
            || schema
                .source_parameters
                .as_ref()
                .is_some_and(|types| types != &[ValueType::Int])
        {
            return Err("--http-route lookup must accept one int and return a pid".into());
        }
        let target = modules
            .iter()
            .find(|module| module.accepts_route(actor, &schema.name))
            .ok_or_else(|| {
                format!(
                    "unknown --http-route actor {actor} or incompatible PID lookup {}",
                    schema.name
                )
            })?;
        let count = actions.split(',').count();
        let charge = account.reserve(Resources {
            bytes: (count * std::mem::size_of::<HandlerId>()) as u64,
            ..Resources::default()
        })?;
        let mut handlers = Vec::new();
        handlers
            .try_reserve_exact(count)
            .map_err(|err| err.to_string())?;
        for action in actions.split(',') {
            let handler = target.handler(action)?;
            let schema = handler.schema();
            if schema.is_system()
                || !schema.public
                || matches!(schema.reply, None | Some(ValueType::Pid))
            {
                return Err(format!(
                    "--http-route requires a public RPC reply from {action}"
                ));
            }
            handlers.push(handler);
        }
        Ok(Self {
            lookup,
            target,
            actions: handlers,
            _charge: charge,
        })
    }

    pub(super) fn start(
        &self,
        env: &DispatchEnv<'_>,
        entry: ShardEntry<'_>,
        conn: &ReactorConn,
        req: HttpRouteRequest<'_>,
        bufs: &mut ReactorBuffers,
        local: Option<&mut wings_runtime::LocalWorker>,
    ) -> Result<RouteStart, RpcError> {
        let HttpRouteRequest {
            path,
            body,
            http_close,
            now,
        } = req;
        let handle = env.handle;
        let max_steps = env.max_steps;
        let Some(rest) = path
            .strip_prefix('/')
            .and_then(|path| path.strip_prefix(self.lookup.schema().name.as_str()))
            .and_then(|path| path.strip_prefix('/'))
        else {
            return Ok(RouteStart::NotMatched);
        };
        let (key, action) = rest.split_once('/').ok_or(RpcError::TargetNotFound)?;
        let handler = self
            .actions
            .iter()
            .position(|handler| handler.schema().name == action)
            .ok_or(RpcError::TargetNotFound)?;
        let key = key
            .parse::<i64>()
            .map_err(|_| RpcError::BadRequest("expected an integer route key".into()))?;
        let registry = entry.pid_for_key(key)?;
        let target = &self.actions[handler];
        if let Some(worker) = local
            && let Some(direct) =
                worker.try_request_direct_scalar(registry, &self.lookup, &[key], max_steps)
        {
            let (_, cap) =
                direct.map_err(|err| RpcError::from_dispatch_error(err).at_route("entry"))?;
            if cap == 0 {
                return Err(RpcError::TargetNotFound);
            }
            let pid = registry.decode_peer(cap).ok_or(RpcError::HandlerFailed)?;
            let name = &target.schema().name;
            let (view, _, args) =
                bufs.json
                    .parse_http_route(name, body)
                    .map_err(|error| match error {
                        RouteError::BadRequest(message) => RpcError::BadRequest(message),
                        RouteError::NotFound => RpcError::TargetNotFound,
                    })?;
            bufs.out.clear();
            let deadline = now + SOCKET_IO_TIMEOUT;
            let rpc_env = RpcEnv {
                account: &conn.account,
                adapter: env.adapter,
                module: self.target,
                allowlist: entry.allowlist,
                handle,
                max_steps,
                max_arg_bytes: env.http_max_body_bytes,
            };
            return match submit_rpc(
                &rpc_env,
                RpcTarget::Fixed(pid),
                RpcMethod::Routed(target, deadline, now),
                RpcPayload {
                    view,
                    raw_args: args,
                },
                &mut bufs.byte_args,
                &mut bufs.out,
                Some(worker),
            )
            .map_err(|err| err.at_route("target"))?
            {
                RpcSubmission::Immediate => Ok(RouteStart::Immediate),
                RpcSubmission::Pending(request) => Ok(RouteStart::Pending {
                    response: PendingResponse {
                        request,
                        http_close,
                        route: None,
                    },
                    consume_body: true,
                }),
            };
        }
        let deadline = now + SOCKET_IO_TIMEOUT;
        let schema = target.schema();
        let request = if schema.parameters.is_empty()
            && schema.source_parameters.as_ref().is_none_or(Vec::is_empty)
            && matches!(body.trim_ascii(), b"" | b"[]" | b"{}")
        {
            handle.request_lookup(registry, &self.lookup, key, target, max_steps, deadline)
        } else {
            handle.request(registry, &self.lookup, &[key], max_steps, SOCKET_IO_TIMEOUT)
        }
        .map_err(|err| RpcError::from_dispatch_error(err).at_route("entry"))?;
        Ok(RouteStart::Pending {
            response: PendingResponse {
                request,
                http_close,
                route: Some(PendingRoute {
                    registry,
                    key,
                    handler,
                    body_len: body.len(),
                    deadline,
                }),
            },
            consume_body: false,
        })
    }
}

impl PendingRoute {
    pub(super) fn forward(
        &self,
        env: &DispatchEnv<'_>,
        outcome: RequestOutcome,
        entry: ShardEntry<'_>,
        conn: &ReactorConn,
        bufs: &mut ReactorBuffers,
        now: Instant,
    ) -> Result<wings_runtime::IngressRequest, RpcError> {
        let pid = match outcome {
            RequestOutcome::Reply(0) => return Err(RpcError::TargetNotFound),
            RequestOutcome::Reply(cap) => {
                if entry.pid_for_key(self.key)? != self.registry {
                    return Err(RpcError::Unavailable);
                }
                self.registry
                    .decode_peer(cap)
                    .ok_or(RpcError::HandlerFailed)?
            }
            RequestOutcome::TimedOut => return Err(RpcError::TimedOut),
            RequestOutcome::Cancelled => return Err(RpcError::Cancelled),
            _ => return Err(RpcError::HandlerFailed),
        };
        let route = entry.route.ok_or(RpcError::HandlerFailed)?;
        let handler = &route.actions[self.handler];
        let name = &handler.schema().name;
        let body = &conn.read_buf[conn.read_offset()..][..self.body_len];
        let (view, _, args) =
            bufs.json
                .parse_http_route(name, body)
                .map_err(|error| match error {
                    RouteError::BadRequest(message) => RpcError::BadRequest(message),
                    RouteError::NotFound => RpcError::TargetNotFound,
                })?;
        let rpc_env = RpcEnv {
            account: &conn.account,
            adapter: env.adapter,
            module: route.target,
            allowlist: entry.allowlist,
            handle: env.handle,
            max_steps: env.max_steps,
            max_arg_bytes: env.http_max_body_bytes,
        };
        match submit_rpc(
            &rpc_env,
            RpcTarget::Fixed(pid),
            RpcMethod::Routed(handler, self.deadline, now),
            RpcPayload {
                view,
                raw_args: args,
            },
            &mut bufs.byte_args,
            &mut bufs.out,
            None,
        )
        .map_err(|err| err.at_route("target"))?
        {
            RpcSubmission::Pending(request) => Ok(request),
            RpcSubmission::Immediate => Err(RpcError::HandlerFailed),
        }
    }
}
