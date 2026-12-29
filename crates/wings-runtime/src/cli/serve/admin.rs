use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wings_runtime::{RUNTIME_INFO_SCHEMA_VERSION, RuntimeInfoSnapshot, SchedulerHandle};

use super::http::{self, HeadError, RequestHead};
use super::{ErrorResponse, MAX_HTTP_HEADERS_BYTES};
use crate::cli::args::AdminConfig;

const ADMIN_IO_TIMEOUT: Duration = Duration::from_secs(5);
const ADMIN_HEAD_TIMEOUT: Duration = Duration::from_secs(5);
const ADMIN_READ_POLL_STEP: Duration = Duration::from_millis(50);
const ADMIN_POLL_INTERVAL: Duration = Duration::from_millis(25);
const ADMIN_MAX_REQUESTS_PER_CONN: usize = 64;
const ADMIN_MAX_CONCURRENT_CONNS: usize = 16;

pub(crate) type ReadyCheck = Arc<dyn Fn(&SchedulerHandle) -> bool + Send + Sync>;

pub(crate) struct AdminServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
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
        let stop = Arc::new(AtomicBool::new(false));
        let stop_ref = Arc::clone(&stop);
        let token = config.token.clone();
        let thread = thread::Builder::new()
            .name("wings-admin".into())
            .spawn(move || {
                run_admin_loop(listener, handle, token, ready_check, stop_ref);
            })
            .map_err(|e| format!("failed to spawn admin HTTP thread: {e}"))?;
        Ok(Self {
            addr,
            stop,
            thread: Some(thread),
        })
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for AdminServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(50));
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

fn run_admin_loop(
    listener: TcpListener,
    handle: SchedulerHandle,
    token: Option<String>,
    ready_check: Option<ReadyCheck>,
    stop: Arc<AtomicBool>,
) {
    let active_conns = Arc::new(AtomicUsize::new(0));
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    while !stop.load(Ordering::Acquire) {
        workers.retain(|worker| !worker.is_finished());
        match listener.accept() {
            Ok((mut stream, _)) => {
                if stop.load(Ordering::Acquire) {
                    break;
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
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(ADMIN_POLL_INTERVAL);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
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
}
