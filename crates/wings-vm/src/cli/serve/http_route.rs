use super::reactor::{PendingResponse, ReactorBuffers, ReactorConn};
use super::rpc::{RpcSubmission, submit_rpc};
use super::*;

#[derive(Clone, Copy)]
pub struct HttpRoute<'app> {
    pub(super) lookup: &'app str,
    pub target: &'app ScalarModule,
    actions: &'app str,
}

pub(super) struct PendingRoute {
    registry: SchedulerPid,
    handler: usize,
    pub(super) body_len: usize,
    deadline: Instant,
}

impl<'app> HttpRoute<'app> {
    pub fn resolve(
        spec: &'app str,
        entry: &ScalarModule,
        modules: &'app [ScalarModule],
    ) -> Result<Self, String> {
        let mut fields = spec.split(':');
        let (Some(lookup), Some(actor), Some(actions), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err("--http-route requires lookup:Actor:handler,...".into());
        };
        let handler = entry.handler(lookup)?;
        let schema = handler.schema();
        if schema.is_system()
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
            .find(|module| module.manifest().process == actor)
            .ok_or_else(|| format!("unknown --http-route actor {actor}"))?;
        for action in actions.split(',') {
            let handler = target.handler(action)?;
            let schema = handler.schema();
            if schema.is_system() || matches!(schema.reply, None | Some(ValueType::Pid)) {
                return Err(format!(
                    "--http-route requires a public RPC reply from {action}"
                ));
            }
        }
        Ok(Self {
            lookup,
            target,
            actions,
        })
    }

    pub(super) fn start(
        self,
        entry: ShardEntry<'_>,
        path: &str,
        body_len: usize,
        handle: &SchedulerHandle,
        max_steps: u64,
        http_close: bool,
    ) -> Result<Option<PendingResponse>, RpcError> {
        let Some(rest) = path
            .strip_prefix('/')
            .and_then(|path| path.strip_prefix(self.lookup))
            .and_then(|path| path.strip_prefix('/'))
        else {
            return Ok(None);
        };
        let (key, action) = rest.split_once('/').ok_or(RpcError::TargetNotFound)?;
        if !self.actions.split(',').any(|name| name == action) {
            return Err(RpcError::TargetNotFound);
        }
        let handler = self
            .target
            .manifest()
            .handlers
            .iter()
            .position(|handler| handler.name == action)
            .ok_or(RpcError::TargetNotFound)?;
        let key = key
            .parse::<i64>()
            .map_err(|_| RpcError::BadRequest("expected an integer route key".into()))?;
        let lookup = entry
            .module
            .handler(self.lookup)
            .map_err(|_| RpcError::HandlerFailed)?;
        let deadline = Instant::now() + SOCKET_IO_TIMEOUT;
        let registry = entry.pid()?;
        let request = handle
            .request_values(
                registry,
                &lookup,
                &[MessageValue::Int(key)],
                max_steps,
                SOCKET_IO_TIMEOUT,
            )
            .map_err(RpcError::from_dispatch_error)?;
        Ok(Some(PendingResponse {
            request,
            http_close,
            route: Some(PendingRoute {
                registry,
                handler,
                body_len,
                deadline,
            }),
        }))
    }
}

impl PendingRoute {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn forward(
        &self,
        outcome: RequestOutcome,
        entry: ShardEntry<'_>,
        conn: &ReactorConn,
        adapter: &cli::Adapter,
        handle: &SchedulerHandle,
        max_steps: u64,
        bufs: &mut ReactorBuffers,
    ) -> Result<wings_vm::IngressRequest, RpcError> {
        let pid = match outcome {
            RequestOutcome::Reply(0) => return Err(RpcError::TargetNotFound),
            RequestOutcome::Reply(cap) => {
                if entry.pid()? != self.registry {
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
        let target = entry.route.ok_or(RpcError::HandlerFailed)?.target;
        let name = &target.manifest().handlers[self.handler].name;
        let body = &conn.read_buf[conn.read_pos..][..self.body_len];
        let (view, _, args) =
            bufs.json
                .parse_http_route(name, body)
                .map_err(|error| match error {
                    RouteError::BadRequest(message) => RpcError::BadRequest(message),
                    RouteError::NotFound => RpcError::TargetNotFound,
                })?;
        match submit_rpc(
            &conn.account,
            adapter,
            target,
            pid,
            handle,
            max_steps,
            Some(self.deadline),
            view,
            name,
            args,
            &mut bufs.byte_args,
            &mut bufs.out,
        )? {
            RpcSubmission::Pending(request) => Ok(request),
            RpcSubmission::Immediate => Err(RpcError::HandlerFailed),
        }
    }
}
