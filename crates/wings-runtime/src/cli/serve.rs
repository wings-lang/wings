//! `wings-runtime serve` ingress layer: stdio, TCP, and HTTP JSON-RPC /
//! routed endpoints backed by bounded reactor shards and admin inspection.

mod marshal;
use marshal::{expand_json_param, extract_bytes_array};
#[cfg(test)]
use std::io::BufReader;
use std::io::{BufRead, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use wings_abi::{MAX_RECORD_REPLY_NODES, ValueType};
use wings_runtime::{
    MessageValue, RequestOutcome, ResourceAccount, Resources, ScalarModule, SchedulerHandle,
    SchedulerPid, SchedulerSupervisor,
};

use super::io as cli_io;
use crate::cli;

mod admin;
pub(crate) use admin::AdminServer;
mod entries;
use entries::ShardEntry;
pub use entries::{NetworkServeRequest, serve_network};
mod http;
mod http_route;
pub use http_route::HttpRoute;
mod json_arena;
mod poller;
mod pool;
mod reactor;
mod reactor_frames;
mod reactor_pool;
mod rpc;
mod rpc_error;
mod slab;
use cli::args::ConnectionLimits;
use http::write_http_response;
#[cfg(test)]
use pool::SHUTDOWN_DRAINING;
use pool::{
    SHUTDOWN_FORCE_EXIT, SHUTDOWN_REQUESTED, SHUTDOWN_RUNNING, ShutdownSignalGuard, drain_wake_fd,
};
pub use rpc::RpcAllowlist;
use rpc::execute_rpc;
use rpc_error::{ErrorResponse, RouteError, RpcError};

const MAX_LINE_BYTES: usize = 64 << 10;
const MAX_HTTP_HEADERS_BYTES: usize = 8 << 10;
const MAX_HTTP_BODY_BYTES: usize = 64 << 10;
const MAX_RESPONSE_BYTES: usize = 128 << 10;
const CONNECTION_QUOTA_BYTES: u64 = 2 << 20;
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(30);
const ACCEPT_POLL_TIMEOUT_MS: libc::c_int = 200;

pub fn serve_stdio(
    cli_account: &ResourceAccount,
    entry_module: &ScalarModule,
    entry_pid: SchedulerPid,
    allowlist: RpcAllowlist,
    handle: &SchedulerHandle,
    max_steps: u64,
) -> Result<(), String> {
    let mut stdio = cli_io::Stdio::new(cli_account)?;
    let (reader, writer) = stdio.streams();
    serve_stdio_stream(
        cli_account,
        Some((entry_module, entry_pid, allowlist)),
        handle,
        max_steps,
        reader,
        writer,
    )
}

fn serve_stdio_stream(
    cli_account: &ResourceAccount,
    entry: Option<(&ScalarModule, SchedulerPid, RpcAllowlist)>,
    handle: &SchedulerHandle,
    max_steps: u64,
    reader: &mut impl BufRead,
    writer: &mut impl Write,
) -> Result<(), String> {
    let adapter = cli::Adapter::new(cli_account)?;
    let (mut line, _line_charge) = reserve_vec(cli_account, MAX_LINE_BYTES)?;
    let (mut out, _out_charge) = reserve_vec(cli_account, MAX_RESPONSE_BYTES)?;
    let mut json_scratch = json_arena::JsonScratch::default();
    let mut byte_args = Vec::new();
    loop {
        match read_bounded_line(reader, &mut line, MAX_LINE_BYTES) {
            Ok(false) => break,
            Ok(true) => {}
            Err(LineReadError::TooLong) => {
                write_stdio_error(
                    &mut out,
                    &RpcError::BadRequest("input line exceeds 64 KiB".into()),
                );
                writer.write_all(&out).map_err(|e| e.to_string())?;
                writer.flush().map_err(|e| e.to_string())?;
                continue;
            }
            Err(LineReadError::Io(message)) => return Err(message),
        }
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        out.clear();
        let result = json_scratch
            .parse_envelope(trimmed)
            .map_err(RpcError::BadRequest)
            .and_then(|(view, msg_name, args)| match entry {
                None => Err(RpcError::UnknownHandler(msg_name.to_string())),
                Some((entry_module, entry_pid, allowlist)) => {
                    let env = rpc::RpcEnv {
                        account: cli_account,
                        adapter: &adapter,
                        module: entry_module,
                        allowlist,
                        handle,
                        max_steps,
                        max_arg_bytes: MAX_LINE_BYTES,
                    };
                    execute_rpc(
                        &env,
                        entry_pid,
                        msg_name,
                        rpc::RpcPayload {
                            view,
                            raw_args: args,
                        },
                        &mut byte_args,
                        &mut out,
                    )
                }
            });
        if let Err(err) = result {
            write_stdio_error(&mut out, &err);
        }
        writer.write_all(&out).map_err(|e| e.to_string())?;
        writer.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn write_stdio_error(out: &mut Vec<u8>, err: &RpcError) {
    out.clear();
    err.write_json(out);
    out.push(b'\n');
}

/// Read-only per-shard dispatch context shared across reactor frame, flush,
/// pending-reply, and HTTP route helpers.
#[derive(Clone, Copy)]
struct DispatchEnv<'a> {
    protocol: ServeProtocol,
    adapter: &'a cli::Adapter,
    entry: Option<ShardEntry<'a>>,
    handle: &'a SchedulerHandle,
    max_steps: u64,
    http_max_body_bytes: usize,
    http_max_response_bytes: usize,
}

type DispatchFrame = fn(
    &DispatchEnv<'_>,
    &mut reactor::ReactorConn,
    &mut reactor::ReactorBuffers,
    Option<&mut wings_runtime::LocalWorker>,
    Instant,
) -> bool;

#[derive(Clone, Copy)]
struct ServeProtocol {
    http: bool,
    dispatch: DispatchFrame,
}

impl ServeProtocol {
    const TCP: Self = Self {
        http: false,
        dispatch: reactor_frames::dispatch_tcp_frame,
    };
    const HTTP: Self = Self {
        http: true,
        dispatch: reactor_frames::dispatch_http_frame,
    };

    fn scheme(self) -> &'static str {
        if self.http { "http" } else { "tcp" }
    }

    fn label(self) -> &'static str {
        if self.http { "HTTP" } else { "TCP" }
    }

    fn write_rejection(self, stream: &mut TcpStream, body: &[u8]) {
        if self.http {
            let _ = write_http_response(stream, 503, "Service Unavailable", body, true);
        } else {
            let _ = stream.write_all(body);
        }
    }
}

fn announce_listening(
    scheme: &str,
    addr: SocketAddr,
    admin: Option<SocketAddr>,
) -> Result<(), String> {
    let mut stdout = std::io::stdout().lock();
    match admin {
        Some(admin_addr) => writeln!(
            stdout,
            "{{\"listening\":\"{scheme}://{addr}\",\"admin\":\"http://{admin_addr}\"}}"
        ),
        None => writeln!(stdout, "{{\"listening\":\"{scheme}://{addr}\"}}"),
    }
    .and_then(|_| stdout.flush())
    .map_err(|e| e.to_string())
}

#[derive(Debug, PartialEq, Eq)]
enum LineReadError {
    TooLong,
    Io(String),
}

fn read_bounded_line(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    limit: usize,
) -> Result<bool, LineReadError> {
    line.clear();
    let mut too_long = false;
    loop {
        let buffer = reader
            .fill_buf()
            .map_err(|e| LineReadError::Io(e.to_string()))?;
        if buffer.is_empty() {
            if too_long {
                return Err(LineReadError::TooLong);
            }
            return Ok(!line.is_empty());
        }
        let length = buffer
            .iter()
            .position(|b| *b == b'\n')
            .map_or(buffer.len(), |idx| idx + 1);
        let finished = buffer[length - 1] == b'\n';
        if too_long || length > limit - line.len() {
            too_long = true;
            line.clear();
            reader.consume(length);
            if finished {
                return Err(LineReadError::TooLong);
            }
            continue;
        }
        line.extend_from_slice(&buffer[..length]);
        reader.consume(length);
        if finished {
            return Ok(true);
        }
    }
}

fn reserve_vec(
    account: &ResourceAccount,
    capacity: usize,
) -> Result<(Vec<u8>, wings_runtime::Reservation), String> {
    let charge = account.reserve(Resources {
        bytes: capacity as u64,
        ..Resources::default()
    })?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(capacity).map_err(|e| e.to_string())?;
    Ok((buf, charge))
}

#[cfg(test)]
mod drain_tests;
#[cfg(test)]
mod tests;
