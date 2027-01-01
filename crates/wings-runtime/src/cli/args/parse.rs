use std::ffi::OsString;
use std::net::SocketAddr;
use std::os::unix::ffi::OsStrExt;

use wings_abi::DEFAULT_MAX_STEPS;

use super::network::{AdminConfig, ConnectionLimits, ListenEndpoint, Network};
use super::platform::{env_admin_token, parse_bounded, parse_non_empty_utf8, parse_socket_addr};
use super::{
    Application, Command, DEFAULT_ACTORS, DEFAULT_ENTRY_MESSAGES, DEFAULT_INGRESS_REQUESTS,
    MAX_ACTORS, MAX_ENTRY_INSTANCES, MAX_ENTRY_MESSAGES, MAX_INGRESS_REQUESTS,
};
use crate::host::config::{MAX_CONFIG_KEYS, is_denied_env_key, valid_config_key};

#[derive(Default)]
pub(super) struct ParsedOptions {
    pub(super) steps: Option<u64>,
    pub(super) heap_records: Option<usize>,
    spawn_heaps: Vec<(String, usize)>,
    workers: Option<usize>,
    reactors: Option<usize>,
    max_connections: Option<usize>,
    idle_timeout: Option<usize>,
    drain_timeout: Option<usize>,
    http_max_body_bytes: Option<usize>,
    http_max_response_bytes: Option<usize>,
    inbound_max_sockets: Option<usize>,
    io_workers: Option<usize>,
    max_spin: Option<std::time::Duration>,
    actors: Option<usize>,
    messages: Option<usize>,
    requests: Option<usize>,
    message_nodes: Option<usize>,
    message_bytes: Option<usize>,
    entry_instances: Option<usize>,
    rpc: Option<Box<str>>,
    http_route: Option<Box<str>>,
    http_local: Option<bool>,
    keyed: bool,
    route_messages: Option<usize>,
    listen: Option<ListenEndpoint>,
    admin_addr: Option<SocketAddr>,
    admin_token: Option<String>,
    host_io: Vec<String>,
    tcp_allow: Option<wings_runtime::OutboundTcpPolicy>,
    store_dir: Option<OsString>,
    config_env: Option<Vec<String>>,
    secrets_dir: Option<OsString>,
    virtual_time: Option<bool>,
    hash_seed: Option<u64>,
    trace_out: Option<OsString>,
    trace_capacity: Option<usize>,
}

impl ParsedOptions {
    pub(super) fn apply(
        &mut self,
        flag: &[u8],
        value: &[u8],
        is_serve: bool,
    ) -> Result<(), String> {
        match flag {
            b"--max-steps" if self.steps.is_none() => {
                self.steps = Some(
                    std::str::from_utf8(value)
                        .ok()
                        .and_then(|v| v.parse::<u64>().ok())
                        .ok_or("--max-steps must be an unsigned 64-bit integer")?,
                );
            }
            b"--heap-records" if self.heap_records.is_none() => {
                self.heap_records = Some(parse_bounded(
                    value,
                    1..=wings_runtime::MAX_HEAP_RECORDS,
                    "--heap-records",
                )?);
            }
            b"--spawn-heap" if is_serve => {
                let (actor, raw) = std::str::from_utf8(value)
                    .ok()
                    .and_then(|spec| spec.split_once('='))
                    .filter(|(actor, _)| !actor.is_empty())
                    .ok_or("--spawn-heap requires Actor=records")?;
                if self.spawn_heaps.iter().any(|(name, _)| name == actor) {
                    return Err(format!("duplicate --spawn-heap for {actor}"));
                }
                let records = parse_bounded(
                    raw.as_bytes(),
                    1..=wings_runtime::MAX_HEAP_RECORDS,
                    "--spawn-heap",
                )?;
                self.spawn_heaps.push((actor.to_owned(), records));
            }
            b"--workers" if is_serve && self.workers.is_none() => {
                self.workers = Some(parse_bounded(value, 1..=16, "--workers")?);
            }
            b"--reactors" if is_serve && self.reactors.is_none() => {
                self.reactors = Some(parse_bounded(
                    value,
                    1..=wings_runtime::MAX_REACTOR_SHARDS,
                    "--reactors",
                )?);
            }
            b"--max-connections" if is_serve && self.max_connections.is_none() => {
                self.max_connections = Some(parse_bounded(
                    value,
                    1..=ConnectionLimits::MAX,
                    "--max-connections",
                )?);
            }
            b"--idle-timeout-secs" if is_serve && self.idle_timeout.is_none() => {
                self.idle_timeout = Some(parse_bounded(value, 1..=86400, "--idle-timeout-secs")?);
            }
            b"--drain-timeout-secs" if is_serve && self.drain_timeout.is_none() => {
                self.drain_timeout = Some(parse_bounded(
                    value,
                    1..=ConnectionLimits::MAX_DRAIN_TIMEOUT_SECS,
                    "--drain-timeout-secs",
                )?);
            }
            b"--http-max-body-bytes" if is_serve && self.http_max_body_bytes.is_none() => {
                self.http_max_body_bytes = Some(parse_bounded(
                    value,
                    ConnectionLimits::DEFAULT_HTTP_MAX_BODY_BYTES
                        ..=ConnectionLimits::MAX_HTTP_BODY_BYTES_LIMIT,
                    "--http-max-body-bytes",
                )?);
            }
            b"--http-max-response-bytes" if is_serve && self.http_max_response_bytes.is_none() => {
                self.http_max_response_bytes = Some(parse_bounded(
                    value,
                    ConnectionLimits::DEFAULT_HTTP_MAX_RESPONSE_BYTES
                        ..=ConnectionLimits::MAX_HTTP_RESPONSE_BYTES_LIMIT,
                    "--http-max-response-bytes",
                )?);
            }
            b"--io-workers" if is_serve && self.io_workers.is_none() => {
                self.io_workers = Some(parse_bounded(value, 1..=8, "--io-workers")?);
            }
            b"--inbound-max-sockets" if is_serve && self.inbound_max_sockets.is_none() => {
                self.inbound_max_sockets = Some(parse_bounded(
                    value,
                    1..=wings_runtime::MAX_INBOUND_SOCKETS,
                    "--inbound-max-sockets",
                )?);
            }
            b"--spin-us" if is_serve && self.max_spin.is_none() => {
                let micros = parse_bounded(value, 0..=1500, "--spin-us")?;
                self.max_spin = Some(std::time::Duration::from_micros(micros as u64));
            }
            b"--actors" if is_serve && self.actors.is_none() => {
                self.actors = Some(parse_bounded(value, 1..=MAX_ACTORS, "--actors")?);
            }
            b"--messages" if is_serve && self.messages.is_none() => {
                self.messages = Some(parse_bounded(value, 1..=MAX_ENTRY_MESSAGES, "--messages")?);
            }
            b"--requests" if is_serve && self.requests.is_none() => {
                self.requests = Some(parse_bounded(
                    value,
                    1..=MAX_INGRESS_REQUESTS,
                    "--requests",
                )?);
            }
            b"--message-nodes" if is_serve && self.message_nodes.is_none() => {
                self.message_nodes = Some(parse_bounded(
                    value,
                    1..=wings_runtime::MAX_MESSAGE_NODES_LIMIT,
                    "--message-nodes",
                )?);
            }
            b"--message-bytes" if is_serve && self.message_bytes.is_none() => {
                self.message_bytes = Some(parse_bounded(
                    value,
                    1..=wings_runtime::MAX_MESSAGE_BYTES_LIMIT,
                    "--message-bytes",
                )?);
            }
            b"--entry-instances" if is_serve && self.entry_instances.is_none() => {
                self.entry_instances = Some(parse_bounded(
                    value,
                    1..=MAX_ENTRY_INSTANCES,
                    "--entry-instances",
                )?);
            }
            b"--http-mode" if is_serve && self.http_local.is_none() => {
                self.http_local = Some(match value {
                    b"local" => true,
                    b"split" => false,
                    _ => return Err("--http-mode must be split or local".into()),
                });
            }
            b"--http-partition" if is_serve && !self.keyed => {
                if value != b"first-int" {
                    return Err("--http-partition must be first-int".into());
                }
                self.keyed = true;
            }
            b"--rpc" if is_serve && self.rpc.is_none() => {
                let spec = std::str::from_utf8(value)
                    .map_err(|_| "--rpc requires a UTF-8 handler list")?;
                self.rpc = Some(Box::from(spec));
            }
            b"--http-route" if is_serve && self.http_route.is_none() => {
                let spec = std::str::from_utf8(value)
                    .map_err(|_| "--http-route requires a UTF-8 route")?;
                self.http_route = Some(Box::from(spec));
            }
            b"--route-messages" if is_serve && self.route_messages.is_none() => {
                self.route_messages = Some(parse_bounded(
                    value,
                    1..=MAX_ENTRY_MESSAGES,
                    "--route-messages",
                )?);
            }
            b"--tcp" if is_serve && self.listen.is_none() => {
                self.listen = Some(ListenEndpoint::Tcp(parse_socket_addr(
                    value,
                    "--tcp must be an <ip:port> socket address",
                )?));
            }
            b"--http" if is_serve && self.listen.is_none() => {
                self.listen = Some(ListenEndpoint::Http(parse_socket_addr(
                    value,
                    "--http must be an <ip:port> socket address",
                )?));
            }
            b"--admin-http" if is_serve && self.admin_addr.is_none() => {
                self.admin_addr = Some(parse_socket_addr(
                    value,
                    "--admin-http must be an <ip:port> socket address",
                )?);
            }
            b"--admin-token" if is_serve && self.admin_token.is_none() => {
                self.admin_token = Some(parse_non_empty_utf8(value, "--admin-token")?);
            }
            b"--tcp-allow" if is_serve && self.tcp_allow.is_none() => {
                let spec =
                    std::str::from_utf8(value).map_err(|_| "--tcp-allow requires valid UTF-8")?;
                self.tcp_allow = Some(wings_runtime::OutboundTcpPolicy::parse_spec(spec)?);
            }
            b"--store-dir" if is_serve && self.store_dir.is_none() && !value.is_empty() => {
                self.store_dir = Some(std::ffi::OsStr::from_bytes(value).to_owned());
            }
            b"--config-env" if is_serve && self.config_env.is_none() => {
                self.config_env = Some(parse_config_env(value)?);
            }
            b"--secrets-dir" if is_serve && self.secrets_dir.is_none() && !value.is_empty() => {
                self.secrets_dir = Some(std::ffi::OsStr::from_bytes(value).to_owned());
            }
            b"--virtual-time" if is_serve && self.virtual_time.is_none() => {
                self.virtual_time = Some(match value {
                    b"1" | b"true" => true,
                    b"0" | b"false" => false,
                    _ => return Err("--virtual-time must be 0 or 1".into()),
                });
            }
            b"--hash-seed" if is_serve && self.hash_seed.is_none() => {
                self.hash_seed = Some(
                    std::str::from_utf8(value)
                        .ok()
                        .and_then(|v| v.parse::<u64>().ok())
                        .ok_or("--hash-seed must be an unsigned 64-bit integer")?,
                );
            }
            b"--trace-out" if is_serve && self.trace_out.is_none() && !value.is_empty() => {
                self.trace_out = Some(std::ffi::OsStr::from_bytes(value).to_owned());
            }
            b"--trace-capacity" if is_serve && self.trace_capacity.is_none() => {
                self.trace_capacity = Some(parse_bounded(
                    value,
                    1..=wings_runtime::MAX_TRACE_EVENTS,
                    "--trace-capacity",
                )?);
            }
            b"--native" | b"--port" if is_serve && self.host_io.len() < 16 => {
                let spec =
                    std::str::from_utf8(value).map_err(|_| "expected UTF-8 port configuration")?;
                let prefix = if flag == b"--native" {
                    "native"
                } else {
                    "port"
                };
                self.host_io.push(format!("{prefix}.{spec}"));
            }
            b"--host-io" if is_serve => self.add_host_io(value)?,
            _ => return Err("unknown or duplicate execution option".into()),
        }
        Ok(())
    }

    fn add_host_io(&mut self, value: &[u8]) -> Result<(), String> {
        let spec =
            std::str::from_utf8(value).map_err(|_| "--host-io requires a UTF-8 capability list")?;
        for name in spec.split(',').map(str::trim) {
            if !matches!(
                name,
                wings_runtime::TCP_IO_CAPABILITY
                    | wings_runtime::TCP_LISTEN_CAPABILITY
                    | "clock.now_ms"
                    | "clock.monotonic_ms"
                    | wings_runtime::RANDOM_CAPABILITY
                    | wings_runtime::LOG_CAPABILITY
            ) {
                return Err(format!(
                    "unknown host I/O capability '{name}' (available: io.tcp, io.tcp.listen, clock.now_ms, clock.monotonic_ms, rand.bytes, log.json)"
                ));
            }
            if !self.host_io.iter().any(|seen| seen == name) {
                self.host_io.push(name.to_owned());
            }
        }
        Ok(())
    }

    pub(super) fn into_serve(self, application: Application) -> Result<Command, String> {
        if self.listen.is_none()
            && (self.max_connections.is_some()
                || self.idle_timeout.is_some()
                || self.drain_timeout.is_some())
        {
            return Err("connection limits require --tcp or --http".into());
        }
        if self.virtual_time == Some(true) && self.listen.is_some() {
            return Err("--virtual-time requires stdio serving without --tcp or --http".into());
        }
        if (self.trace_out.is_some() || self.trace_capacity.is_some() || self.hash_seed.is_some())
            && self.virtual_time != Some(true)
        {
            return Err(
                "--trace-out, --trace-capacity, and --hash-seed require --virtual-time 1".into(),
            );
        }
        let is_http = matches!(self.listen, Some(ListenEndpoint::Http(_)));
        if (self.http_max_body_bytes.is_some() || self.http_max_response_bytes.is_some())
            && !is_http
        {
            return Err(
                "--http-max-body-bytes and --http-max-response-bytes require --http".into(),
            );
        }
        if self.http_local.is_some() && !is_http {
            return Err("--http-mode requires --http".into());
        }
        let local = self.http_local.unwrap_or(false);
        let workers = self.workers.unwrap_or(if local { 1 } else { 2 });
        if local && (self.reactors.is_some_and(|count| count != workers) || self.max_spin.is_some())
        {
            return Err(
                "--http-mode local requires one reactor per worker and no --spin-us".into(),
            );
        }
        let actors = self.actors.unwrap_or(DEFAULT_ACTORS);
        let entry_instances = self.entry_instances.unwrap_or(1);
        if self.route_messages.is_some() && !is_http {
            return Err("--route-messages requires --http".into());
        }
        if self.keyed && (!is_http || entry_instances < 2) {
            return Err("--http-partition requires --http and multiple entry instances".into());
        }
        if self.http_route.is_some() && !is_http {
            return Err("--http-route requires --http".into());
        }
        if self.http_route.is_some() && entry_instances > 1 && !self.keyed {
            return Err("multiple --http-route entries require --http-partition first-int".into());
        }
        if entry_instances > workers {
            return Err("--entry-instances must not exceed --workers".into());
        }
        if entry_instances > actors {
            return Err("--entry-instances must not exceed --actors".into());
        }
        if let Some(count) = self.reactors
            && (self.listen.is_none() || !(entry_instances..=workers).contains(&count))
        {
            return Err("--reactors requires --tcp or --http and a count between --entry-instances and --workers".into());
        }
        if self.admin_token.is_some() && self.admin_addr.is_none() {
            return Err("--admin-token requires --admin-http".into());
        }
        let admin = self
            .admin_addr
            .map(|addr| {
                let token = self.admin_token.or_else(env_admin_token);
                if !addr.ip().is_loopback() && token.is_none() {
                    return Err(
                        "--admin-http on a non-loopback address requires --admin-token or WINGS_ADMIN_TOKEN"
                            .into(),
                    );
                }
                Ok::<_, String>(AdminConfig { addr, token })
            })
            .transpose()?;
        let has_tcp_io = self
            .host_io
            .iter()
            .any(|name| name == wings_runtime::TCP_IO_CAPABILITY);
        if self.tcp_allow.is_some() && !has_tcp_io {
            return Err("--tcp-allow requires --host-io io.tcp".into());
        }
        if has_tcp_io && self.tcp_allow.is_none() {
            return Err(
                "--host-io io.tcp requires --tcp-allow <rule,...> (use --tcp-allow '*' for unrestricted)"
                    .into(),
            );
        }
        Ok(Command::Serve {
            application,
            workers: workers as u8,
            max_spin: self.max_spin.unwrap_or_else(|| match self.listen {
                Some(ListenEndpoint::Http(_)) if local => std::time::Duration::ZERO,
                Some(ListenEndpoint::Http(_)) => std::time::Duration::from_micros(8),
                _ => wings_runtime::SchedulerConfig::default().max_spin,
            }),
            max_steps: self.steps.unwrap_or(DEFAULT_MAX_STEPS),
            heap_records: self.heap_records,
            spawn_heaps: self.spawn_heaps,
            actors,
            messages: self.messages.unwrap_or(DEFAULT_ENTRY_MESSAGES),
            requests: self.requests.unwrap_or(DEFAULT_INGRESS_REQUESTS),
            transfer_budget: wings_runtime::MessageTransferBudget {
                max_nodes: self
                    .message_nodes
                    .unwrap_or(wings_runtime::DEFAULT_MESSAGE_NODES),
                max_bytes: self
                    .message_bytes
                    .unwrap_or(wings_runtime::DEFAULT_MESSAGE_BYTES),
            },
            entry_instances,
            rpc: self.rpc,
            http_route: self.http_route,
            route_messages: self.route_messages,
            listen: self.listen.map(|endpoint| Network {
                endpoint,
                reactors: self.reactors.unwrap_or(workers) as u8,
                connections: ConnectionLimits::new(
                    self.max_connections,
                    self.idle_timeout,
                    self.drain_timeout,
                    self.http_max_body_bytes,
                    self.http_max_response_bytes,
                ),
                local,
                keyed: self.keyed,
            }),
            admin,
            inbound_max_sockets: self
                .inbound_max_sockets
                .unwrap_or(wings_runtime::DEFAULT_INBOUND_MAX_SOCKETS),
            io_workers: self.io_workers.unwrap_or(1) as u8,
            host_io: self.host_io,
            tcp_allow: self.tcp_allow,
            store_dir: self.store_dir,
            config_env: self.config_env,
            secrets_dir: self.secrets_dir,
            virtual_time: self.virtual_time.unwrap_or(false),
            hash_seed: self.hash_seed,
            trace_out: self.trace_out,
            trace_capacity: self.trace_capacity.unwrap_or(0),
        })
    }
}

fn parse_config_env(value: &[u8]) -> Result<Vec<String>, String> {
    let spec = std::str::from_utf8(value)
        .map_err(|_| "--config-env requires a UTF-8 comma-separated key list")?;
    let mut keys = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for raw in spec.split(',') {
        let key = raw.trim();
        if !valid_config_key(key) {
            return Err(format!("invalid --config-env key '{key}'"));
        }
        if is_denied_env_key(key) {
            return Err(format!(
                "--config-env refuses reserved runtime secret '{key}'"
            ));
        }
        if !seen.insert(key) {
            return Err(format!("duplicate --config-env key '{key}'"));
        }
        keys.push(key.to_owned());
        if keys.len() > MAX_CONFIG_KEYS {
            return Err(format!(
                "--config-env exceeds maximum of {MAX_CONFIG_KEYS} keys"
            ));
        }
    }
    if keys.is_empty() {
        return Err("--config-env requires at least one key".into());
    }
    Ok(keys)
}
