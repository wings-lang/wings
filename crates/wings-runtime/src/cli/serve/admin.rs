use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wings_runtime::{RUNTIME_INFO_SCHEMA_VERSION, RuntimeInfoSnapshot, SchedulerHandle};

use super::http::{self, HeadError, RequestHead};
use super::poller::{PollerEvent, ReactorPoller, TOKEN_LISTENER, TOKEN_SIGNAL_WAKE};
use super::{ErrorResponse, MAX_HTTP_HEADERS_BYTES};
use crate::cli::args::AdminConfig;

const ADMIN_IO_TIMEOUT: Duration = Duration::from_secs(5);
const ADMIN_HEAD_TIMEOUT: Duration = Duration::from_secs(5);
const ADMIN_READ_POLL_STEP: Duration = Duration::from_millis(50);
const ADMIN_WAIT_TIMEOUT: Duration = Duration::from_secs(3600);
const ADMIN_MAX_REQUESTS_PER_CONN: usize = 64;
const ADMIN_MAX_CONCURRENT_CONNS: usize = 16;

pub(crate) type ReadyCheck = Arc<dyn Fn(&SchedulerHandle) -> bool + Send + Sync>;

struct WakePipe {
    read: OwnedFd,
    write: OwnedFd,
}

impl WakePipe {
    fn new() -> Result<Self, String> {
        let mut fds = [-1 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element `c_int` buffer for `pipe(2)`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(format!(
                "failed to create admin wake pipe: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `fds[0]` is a freshly created, exclusively owned descriptor from `pipe(2)`.
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `fds[1]` is a freshly created, exclusively owned descriptor from `pipe(2)`.
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        for fd in [read.as_raw_fd(), write.as_raw_fd()] {
            // SAFETY: `fd` is a valid descriptor owned by `read`/`write`.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
                let fd_flags = libc::fcntl(fd, libc::F_GETFD);
                if fd_flags >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
                }
            }
        }
        Ok(Self { read, write })
    }
}

fn signal_wake(write_fd: &OwnedFd) {
    let byte: u8 = 1;
    // SAFETY: `write_fd` is a live non-blocking pipe write end and `&byte` is 1 valid byte.
    let _ = unsafe { libc::write(write_fd.as_raw_fd(), std::ptr::from_ref(&byte).cast(), 1) };
}

fn drain_wake(read_fd: &OwnedFd) {
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: `read_fd` is a live non-blocking pipe read end and `buf` is valid for 64 bytes.
        let n = unsafe { libc::read(read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

struct AdminLoopContext {
    listener: TcpListener,
    wake_read: OwnedFd,
    handle: SchedulerHandle,
    token: Option<String>,
    ready_check: Option<ReadyCheck>,
    stop: Arc<AtomicBool>,
    #[cfg(test)]
    wait_wakeups: Arc<AtomicU64>,
}

pub(crate) struct AdminServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    wake_write: OwnedFd,
    thread: Option<JoinHandle<()>>,
    #[cfg(test)]
    wait_wakeups: Arc<AtomicU64>,
}

impl AdminServer {
    pub(crate) fn start(
        config: &AdminConfig,
        handle: SchedulerHandle,
        ready_check: Option<ReadyCheck>,
    ) -> Result<Self, String> {
        validate_admin_config(config)?;
        let listener = TcpListener::bind(config.addr)
            .map_err(|e| format!("failed to bind admin HTTP {}: {e}", config.addr))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("failed to configure admin HTTP listener: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("failed to inspect admin HTTP address: {e}"))?;
        let WakePipe {
            read: wake_read,
            write: wake_write,
        } = WakePipe::new()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_ref = Arc::clone(&stop);
        let token = config.token.clone();
        #[cfg(test)]
        let wait_wakeups = Arc::new(AtomicU64::new(0));
        #[cfg(test)]
        let wakeups_ref = Arc::clone(&wait_wakeups);
        let loop_ctx = AdminLoopContext {
            listener,
            wake_read,
            handle,
            token,
            ready_check,
            stop: stop_ref,
            #[cfg(test)]
            wait_wakeups: wakeups_ref,
        };
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let thread = thread::Builder::new()
            .name("wings-admin".into())
            .spawn(move || {
                let mut poller = match ReactorPoller::new() {
                    Ok(poller) => poller,
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };
                poller.register_fixed(loop_ctx.listener.as_raw_fd(), TOKEN_LISTENER);
                poller.register_fixed(loop_ctx.wake_read.as_raw_fd(), TOKEN_SIGNAL_WAKE);
                let _ = init_tx.send(Ok(()));
                run_admin_loop(loop_ctx, poller);
            })
            .map_err(|e| format!("failed to spawn admin HTTP thread: {e}"))?;
        match init_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                let _ = thread.join();
                return Err(err);
            }
            Err(_) => {
                let _ = thread.join();
                return Err("admin HTTP thread exited during poller initialization".into());
            }
        }
        Ok(Self {
            addr,
            stop,
            wake_write,
            thread: Some(thread),
            #[cfg(test)]
            wait_wakeups,
        })
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    #[cfg(test)]
    pub(crate) fn wait_wakeups(&self) -> u64 {
        self.wait_wakeups.load(Ordering::Acquire)
    }
}

impl Drop for AdminServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        signal_wake(&self.wake_write);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(crate) fn validate_admin_config(config: &AdminConfig) -> Result<(), String> {
    if !config.addr.ip().is_loopback() && config.token.is_none() {
        return Err(
            "--admin-http on a non-loopback address requires --admin-token or WINGS_ADMIN_TOKEN"
                .into(),
        );
    }
    if let Some(token) = config.token.as_deref()
        && token.is_empty()
    {
        return Err("--admin-token must not be empty".into());
    }
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn authorize_bearer(header: Option<&str>, expected: Option<&str>) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    let Some(header) = header else {
        return false;
    };
    let Some((scheme, token)) = header.split_once(' ') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("bearer")
        && constant_time_eq(token.trim().as_bytes(), expected.as_bytes())
}

struct ActiveConnGuard(Arc<AtomicUsize>);

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_conn_slot(active: &Arc<AtomicUsize>) -> Option<ActiveConnGuard> {
    let mut current = active.load(Ordering::Acquire);
    loop {
        if current >= ADMIN_MAX_CONCURRENT_CONNS {
            return None;
        }
        match active.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Some(ActiveConnGuard(Arc::clone(active))),
            Err(actual) => current = actual,
        }
    }
}

fn run_admin_loop(ctx: AdminLoopContext, mut poller: ReactorPoller) {
    let AdminLoopContext {
        listener,
        wake_read,
        handle,
        token,
        ready_check,
        stop,
        #[cfg(test)]
        wait_wakeups,
    } = ctx;
    let active_conns = Arc::new(AtomicUsize::new(0));
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    let mut events: Vec<PollerEvent> = Vec::with_capacity(8);
    'outer: while !stop.load(Ordering::Acquire) {
        workers.retain(|worker| !worker.is_finished());
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    if stop.load(Ordering::Acquire) {
                        break 'outer;
                    }
                    let Some(guard) = try_acquire_conn_slot(&active_conns) else {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
                        write_admin_error(
                            &mut stream,
                            503,
                            "Service Unavailable",
                            "admin connection limit reached",
                            true,
                        );
                        let _ = stream.shutdown(std::net::Shutdown::Write);
                        let _ = stream.set_nonblocking(true);
                        let mut drain = [0u8; 512];
                        let _ = stream.read(&mut drain);
                        continue;
                    };
                    let handle = handle.clone();
                    let token = token.clone();
                    let ready_check = ready_check.clone();
                    let stop_ref = Arc::clone(&stop);
                    match thread::Builder::new()
                        .name("wings-admin-conn".into())
                        .spawn(move || {
                            let _guard = guard;
                            handle_admin_conn(
                                stream,
                                &handle,
                                token.as_deref(),
                                ready_check.as_ref(),
                                &stop_ref,
                            );
                        }) {
                        Ok(worker) => workers.push(worker),
                        Err(_) => {
                            // Slot guard dropped inside closure on failure; reject cleanly.
                        }
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break 'outer,
            }
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        poller.wait(ADMIN_WAIT_TIMEOUT, &mut events);
        #[cfg(test)]
        wait_wakeups.fetch_add(1, Ordering::Release);
        for ev in &events {
            if ev.token == TOKEN_SIGNAL_WAKE {
                drain_wake(&wake_read);
            }
        }
    }
    for worker in workers {
        let _ = worker.join();
    }
}

fn write_admin_error(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    message: &str,
    close: bool,
) {
    let mut body = Vec::with_capacity(128);
    let _ = serde_json::to_writer(&mut body, &ErrorResponse { error: message });
    body.push(b'\n');
    let _ = http::write_http_response(stream, status, reason, &body, close);
}

fn read_with_deadline(
    stream: &mut TcpStream,
    tmp: &mut [u8],
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<usize, ErrorKind> {
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(ErrorKind::Interrupted);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(ErrorKind::TimedOut);
        }
        let step = deadline
            .saturating_duration_since(now)
            .min(ADMIN_READ_POLL_STEP);
        let _ = stream.set_read_timeout(Some(step));
        match stream.read(tmp) {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(err) => return Err(err.kind()),
        }
    }
}

fn handle_admin_conn(
    mut stream: TcpStream,
    handle: &SchedulerHandle,
    token: Option<&str>,
    ready_check: Option<&ReadyCheck>,
    stop: &AtomicBool,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_write_timeout(Some(ADMIN_IO_TIMEOUT));
    let _ = stream.set_nodelay(true);
    let local_addr = stream.local_addr().ok();

    let mut read_buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let mut out = Vec::with_capacity(2048);

    for _ in 0..ADMIN_MAX_REQUESTS_PER_CONN {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let req_deadline = Instant::now() + ADMIN_HEAD_TIMEOUT;
        let head = loop {
            let mut cache = None;
            match http::parse_request_head(&read_buf, local_addr, &mut cache) {
                Ok(Some(RequestHead {
                    method,
                    path,
                    header_end,
                    body_len,
                    close_conn,
                    authorization,
                })) => {
                    break Some((
                        method.to_owned(),
                        path.to_owned(),
                        header_end,
                        body_len,
                        close_conn,
                        authorization.map(str::to_owned),
                    ));
                }
                Ok(None) => {
                    if read_buf.len() >= MAX_HTTP_HEADERS_BYTES {
                        write_admin_error(
                            &mut stream,
                            400,
                            "Bad Request",
                            "HTTP headers exceed 8 KiB",
                            true,
                        );
                        return;
                    }
                    match read_with_deadline(&mut stream, &mut tmp, req_deadline, stop) {
                        Ok(0) => return,
                        Ok(n) => read_buf.extend_from_slice(&tmp[..n]),
                        Err(ErrorKind::TimedOut) => {
                            write_admin_error(
                                &mut stream,
                                408,
                                "Request Timeout",
                                "request header deadline exceeded",
                                true,
                            );
                            return;
                        }
                        Err(_) => return,
                    }
                }
                Err(HeadError::BadRequest(msg)) => {
                    write_admin_error(&mut stream, 400, "Bad Request", msg, true);
                    return;
                }
                Err(HeadError::Forbidden(msg)) => {
                    write_admin_error(&mut stream, 403, "Forbidden", msg, true);
                    return;
                }
                Err(HeadError::UnsupportedMediaType(msg)) => {
                    write_admin_error(&mut stream, 415, "Unsupported Media Type", msg, true);
                    return;
                }
            }
        };
        let Some((method, path, header_end, body_len, close_conn, authorization)) = head else {
            return;
        };
        let total_len = header_end + body_len;
        while read_buf.len() < total_len {
            match read_with_deadline(&mut stream, &mut tmp, req_deadline, stop) {
                Ok(0) => return,
                Ok(n) => read_buf.extend_from_slice(&tmp[..n]),
                Err(ErrorKind::TimedOut) => {
                    write_admin_error(
                        &mut stream,
                        408,
                        "Request Timeout",
                        "request body deadline exceeded",
                        true,
                    );
                    return;
                }
                Err(_) => return,
            }
        }
        read_buf.drain(..total_len);

        if !authorize_bearer(authorization.as_deref(), token) {
            let body = b"{\"error\":\"unauthorized\"}\n";
            let conn = if close_conn { "close" } else { "keep-alive" };
            let _ = write!(
                stream,
                "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(body);
            let _ = stream.flush();
            if close_conn {
                return;
            }
            continue;
        }

        if method != "GET" {
            write_admin_error(
                &mut stream,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                close_conn,
            );
            if close_conn {
                return;
            }
            continue;
        }

        out.clear();
        let (status, reason) = match path.as_str() {
            "/healthz" => {
                if handle.is_draining() {
                    out.extend_from_slice(b"{\"ok\":false,\"draining\":true}\n");
                    (503, "Service Unavailable")
                } else {
                    out.extend_from_slice(b"{\"ok\":true}\n");
                    (200, "OK")
                }
            }
            "/readyz" => {
                let ready =
                    !handle.is_draining() && ready_check.as_ref().is_none_or(|check| check(handle));
                if ready {
                    out.extend_from_slice(b"{\"ready\":true}\n");
                    (200, "OK")
                } else {
                    out.extend_from_slice(b"{\"ready\":false}\n");
                    (503, "Service Unavailable")
                }
            }
            "/metrics" => {
                let _ = serde_json::to_writer(&mut out, &handle.metrics());
                out.push(b'\n');
                (200, "OK")
            }
            "/pending-stats" => {
                let _ = serde_json::to_writer(&mut out, &super::reactor::pending_scan_stats());
                out.push(b'\n');
                (200, "OK")
            }
            "/faults" => {
                let _ = serde_json::to_writer(&mut out, &handle.recent_faults());
                out.push(b'\n');
                (200, "OK")
            }
            "/info" => {
                let metrics = handle.metrics();
                let recent_faults = handle.recent_faults();
                let info = RuntimeInfoSnapshot {
                    schema_version: RUNTIME_INFO_SCHEMA_VERSION,
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    draining: metrics.draining,
                    metrics,
                    fault_count: recent_faults.len(),
                    recent_faults,
                };
                let _ = serde_json::to_writer(&mut out, &info);
                out.push(b'\n');
                (200, "OK")
            }
            _ => {
                out.extend_from_slice(b"{\"error\":\"not_found\"}\n");
                (404, "Not Found")
            }
        };

        if http::write_http_response(&mut stream, status, reason, &out, close_conn).is_err()
            || close_conn
        {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wings_runtime::{ResourceAccount, Resources, Scheduler, SchedulerConfig};

    fn exchange(addr: SocketAddr, request: &[u8]) -> String {
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.write_all(request).unwrap();
        let mut resp = String::new();
        client.read_to_string(&mut resp).unwrap();
        resp
    }

    #[test]
    fn non_loopback_admin_requires_token() {
        let public_no_token = AdminConfig {
            addr: "0.0.0.0:9090".parse().unwrap(),
            token: None,
        };
        assert!(validate_admin_config(&public_no_token).is_err());

        let public_with_token = AdminConfig {
            addr: "0.0.0.0:9090".parse().unwrap(),
            token: Some("secret-token".into()),
        };
        assert!(validate_admin_config(&public_with_token).is_ok());

        let empty_token = AdminConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            token: Some(String::new()),
        };
        assert!(validate_admin_config(&empty_token).is_err());
    }

    #[test]
    fn admin_server_enforces_token_and_serves_diagnostics_through_drain() {
        let limits = Resources {
            bytes: 32 << 20,
            processes: 16,
            messages: 64,
            requests: 64,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 8,
                requests: 16,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();

        let admin = AdminServer::start(
            &AdminConfig {
                addr: "127.0.0.1:0".parse().unwrap(),
                token: Some("top-secret".into()),
            },
            handle.clone(),
            None,
        )
        .unwrap();
        let addr = admin.addr();

        let unauth = exchange(
            addr,
            b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(unauth.starts_with("HTTP/1.1 401 Unauthorized"), "{unauth}");
        assert!(unauth.contains("WWW-Authenticate: Bearer"), "{unauth}");

        let wrong = exchange(
            addr,
            b"GET /faults HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer wrong\r\nConnection: close\r\n\r\n",
        );
        assert!(wrong.starts_with("HTTP/1.1 401 Unauthorized"), "{wrong}");

        let metrics = exchange(
            addr,
            b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret\r\nConnection: close\r\n\r\n",
        );
        let (headers, body) = metrics.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 OK"), "{headers}");
        let snap: serde_json::Value = serde_json::from_str(body).unwrap();
        assert!(snap["queued_messages"].is_u64());
        assert!(snap["rejections"]["draining"].is_u64());

        let faults = exchange(
            addr,
            b"GET /faults HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret\r\nConnection: close\r\n\r\n",
        );
        assert!(faults.starts_with("HTTP/1.1 200 OK"), "{faults}");

        let info = exchange(
            addr,
            b"GET /info HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret\r\nConnection: close\r\n\r\n",
        );
        let (_, info_body) = info.split_once("\r\n\r\n").unwrap();
        let info_snap: RuntimeInfoSnapshot = serde_json::from_str(info_body).unwrap();
        info_snap.validate().unwrap();
        assert_eq!(info_snap.schema_version, RUNTIME_INFO_SCHEMA_VERSION);
        assert!(!info_snap.draining);
        assert!(!info_snap.version.is_empty());

        let post_not_allowed = exchange(
            addr,
            b"POST /metrics HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        );
        assert!(
            post_not_allowed.starts_with("HTTP/1.1 405 Method Not Allowed"),
            "{post_not_allowed}"
        );

        handle.begin_drain();
        let draining_health = exchange(
            addr,
            b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret\r\nConnection: close\r\n\r\n",
        );
        assert!(
            draining_health.starts_with("HTTP/1.1 503 Service Unavailable"),
            "{draining_health}"
        );
        assert!(draining_health.contains("\"draining\":true"));

        let draining_metrics = exchange(
            addr,
            b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret\r\nConnection: close\r\n\r\n",
        );
        assert!(
            draining_metrics.starts_with("HTTP/1.1 200 OK"),
            "{draining_metrics}"
        );
        assert!(draining_metrics.contains("\"draining\":true"));

        let draining_ready = exchange(
            addr,
            b"GET /readyz HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret\r\nConnection: close\r\n\r\n",
        );
        assert!(
            draining_ready.starts_with("HTTP/1.1 503 Service Unavailable"),
            "{draining_ready}"
        );

        let draining_info = exchange(
            addr,
            b"GET /info HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret\r\nConnection: close\r\n\r\n",
        );
        assert!(
            draining_info.starts_with("HTTP/1.1 200 OK"),
            "{draining_info}"
        );
        assert!(draining_info.contains("\"draining\":true"));

        let draining_faults = exchange(
            addr,
            b"GET /faults HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret\r\nConnection: close\r\n\r\n",
        );
        assert!(
            draining_faults.starts_with("HTTP/1.1 200 OK"),
            "{draining_faults}"
        );

        let pending_stats = exchange(
            addr,
            b"GET /pending-stats HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret\r\nConnection: close\r\n\r\n",
        );
        assert!(
            pending_stats.starts_with("HTTP/1.1 200 OK"),
            "{pending_stats}"
        );
        assert!(pending_stats.contains("\"ready_queue_polls\""));
        assert!(pending_stats.contains("\"full_scan_deadline\""));

        drop(admin);
        // Once admin server is closed, connections to its port are refused.
        assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err());
        drop((handle, scheduler, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn slow_client_does_not_block_concurrent_probes_and_connection_limit_is_bounded() {
        let limits = Resources {
            bytes: 32 << 20,
            processes: 16,
            messages: 64,
            requests: 64,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 8,
                requests: 16,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let admin = AdminServer::start(
            &AdminConfig {
                addr: "127.0.0.1:0".parse().unwrap(),
                token: None,
            },
            handle.clone(),
            None,
        )
        .unwrap();
        let addr = admin.addr();

        // Open a slow client that sends only partial headers and stalls.
        let mut slow = TcpStream::connect(addr).unwrap();
        slow.write_all(b"GET /healthz HTTP/1.1\r\nHost: local")
            .unwrap();
        slow.flush().unwrap();

        // Concurrent probes must respond promptly while the slow client stalls.
        let started = Instant::now();
        for path in ["/healthz", "/readyz", "/metrics"] {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let resp = exchange(addr, req.as_bytes());
            assert!(resp.starts_with("HTTP/1.1 200 OK"), "{path}: {resp}");
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "probes took too long behind a slow client: {:?}",
            started.elapsed()
        );

        // Saturate the bounded concurrency limit and verify excess connections get 503.
        let mut stalled = vec![slow];
        for _ in 1..ADMIN_MAX_CONCURRENT_CONNS {
            let mut s = TcpStream::connect(addr).unwrap();
            s.write_all(b"GET /healthz HTTP/1.1\r\n").unwrap();
            stalled.push(s);
        }
        // Wait briefly for the accept loop to admit all stalled connections.
        thread::sleep(Duration::from_millis(100));
        let overflow = exchange(
            addr,
            b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(
            overflow.starts_with("HTTP/1.1 503 Service Unavailable"),
            "expected 503 at connection limit, got: {overflow}"
        );

        // Shutdown completes promptly even while stalled clients remain open.
        let close_start = Instant::now();
        drop(admin);
        assert!(
            close_start.elapsed() < Duration::from_secs(2),
            "admin shutdown stalled: {:?}",
            close_start.elapsed()
        );
        drop(stalled);
        drop((handle, scheduler, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn idle_admin_listener_does_not_poll_periodically_and_wakes_on_stop() {
        let limits = Resources {
            bytes: 32 << 20,
            processes: 16,
            messages: 64,
            requests: 64,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 8,
                requests: 16,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let admin = AdminServer::start(
            &AdminConfig {
                addr: "127.0.0.1:0".parse().unwrap(),
                token: None,
            },
            handle.clone(),
            None,
        )
        .unwrap();

        // Wait 150 ms with zero incoming connections: an old 25 ms sleep loop
        // would wake ~6 times, whereas the event poller must remain asleep (0 wakeups).
        thread::sleep(Duration::from_millis(150));
        assert_eq!(
            admin.wait_wakeups(),
            0,
            "idle admin listener must not wake up periodically"
        );

        // One real request wakes the listener and succeeds immediately.
        let addr = admin.addr();
        let resp = exchange(
            addr,
            b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
        let wakeups_after_req = admin.wait_wakeups();
        assert!(wakeups_after_req >= 1);

        // Subsequent idle period produces zero additional wakeups.
        thread::sleep(Duration::from_millis(120));
        assert_eq!(
            admin.wait_wakeups(),
            wakeups_after_req,
            "admin listener must go back to sleep after serving a connection"
        );

        // Dropping AdminServer wakes the poller via the wake pipe and exits promptly.
        let stop_start = Instant::now();
        drop(admin);
        assert!(
            stop_start.elapsed() < Duration::from_millis(500),
            "idle admin shutdown took too long: {:?}",
            stop_start.elapsed()
        );
        drop((handle, scheduler, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}
