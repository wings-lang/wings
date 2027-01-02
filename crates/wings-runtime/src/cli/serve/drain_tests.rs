use super::*;
use std::sync::Arc;
use wings_runtime::{Scheduler, SchedulerConfig};

#[test]
fn force_exit_signal_aborts_drain_immediately() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 32,
        messages: 64,
        requests: 64,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 8,
            requests: 32,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    let mut fds = [-1; 2];
    // SAFETY: `fds` is a valid 2-element `c_int` buffer for `pipe(2)`.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    for fd in fds {
        // SAFETY: `fd` is freshly created by `pipe(2)`.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            assert!(flags >= 0);
            assert_eq!(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK), 0);
        }
    }

    let stop = Arc::new(AtomicU8::new(SHUTDOWN_RUNNING));
    let stop_reactor = Arc::clone(&stop);
    let tenant_reactor = tenant.clone();
    let handle_reactor = handle.clone();
    let read_fd = fds[0];
    let write_fd = fds[1];

    let server = thread::spawn(move || {
        reactor_pool::serve_reactor_on_listener(reactor_pool::ListenerReactorConfig {
            protocol: ServeProtocol::HTTP,
            listener,
            admin_addr: None,
            desired_shards: 2,
            limits: ConnectionLimits {
                drain_timeout_secs: 30,
                ..ConnectionLimits::default()
            },
            stop_flag: &stop_reactor,
            wake_fd: Some(read_fd),
            app_tenant: &tenant_reactor,
            entries: None,
            local: None,
            handle: &handle_reactor,
            max_steps: 1024,
        })
        .unwrap();
    });

    // Establish a keep-alive client so shard 0 is live.
    let mut client = TcpStream::connect(addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n")
        .unwrap();
    let mut buf = [0u8; 512];
    let n = client.read(&mut buf).unwrap();
    assert!(
        std::str::from_utf8(&buf[..n])
            .unwrap()
            .starts_with("HTTP/1.1 200 OK")
    );

    // Simulate two signals arriving (draining -> force_exit) with wake pipe notification.
    let started = Instant::now();
    stop.store(SHUTDOWN_FORCE_EXIT, Ordering::SeqCst);
    let byte: u8 = 1;
    // SAFETY: `write_fd` is our open nonblocking pipe write end.
    let _ = unsafe { libc::write(write_fd, std::ptr::from_ref(&byte).cast(), 1) };

    server.join().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "force exit should abort 30s drain immediately, elapsed={:?}",
        started.elapsed()
    );
    assert!(handle.is_draining());

    drop(client);
    // SAFETY: server thread has exited, so both pipe fds are exclusively owned here.
    unsafe {
        libc::close(read_fd);
        libc::close(write_fd);
    }
    drop((handle, scheduler, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn http_max_body_bytes_allows_enlarged_bodies_and_shrinks_after_request() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 32,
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
            requests: 32,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    let stop = Arc::new(AtomicU8::new(SHUTDOWN_RUNNING));
    let stop_reactor = Arc::clone(&stop);
    let tenant_reactor = tenant.clone();
    let handle_reactor = handle.clone();

    let server = thread::spawn(move || {
        reactor_pool::serve_reactor_on_listener(reactor_pool::ListenerReactorConfig {
            protocol: ServeProtocol::HTTP,
            listener,
            admin_addr: None,
            desired_shards: 1,
            limits: ConnectionLimits {
                http_max_body_bytes: 256 << 10,
                http_max_response_bytes: 256 << 10,
                ..ConnectionLimits::default()
            },
            stop_flag: &stop_reactor,
            wake_fd: None,
            app_tenant: &tenant_reactor,
            entries: None,
            local: None,
            handle: &handle_reactor,
            max_steps: 1024,
        })
        .unwrap();
    });

    // 1. Send a 128 KiB JSON POST body (> default 64 KiB, <= configured 256 KiB).
    let mut client = TcpStream::connect(addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let payload = format!("[\"{}\"]", "a".repeat(128 << 10));
    let req = format!(
        "POST /Echo HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
        payload.len(),
        payload
    );
    client.write_all(req.as_bytes()).unwrap();
    let mut buf = [0u8; 4096];
    let n = client.read(&mut buf).unwrap();
    let resp = std::str::from_utf8(&buf[..n]).unwrap();
    // No entry module is mounted, so valid 128 KiB body parses and reaches handler lookup (404/unknown handler, NOT 400 oversized).
    assert!(
        resp.contains("unknown handler Echo"),
        "expected enlarged 128 KiB body to pass framing check, got: {resp}"
    );

    // 2. A body > configured 256 KiB is rejected as 400 Bad Request immediately on headers.
    let too_big = format!(
        "POST /Echo HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        (256 << 10) + 1
    );
    client.write_all(too_big.as_bytes()).unwrap();
    let mut reject = String::new();
    client.read_to_string(&mut reject).unwrap();
    assert!(
        reject.starts_with("HTTP/1.1 400 Bad Request")
            && reject.contains("oversized Content-Length"),
        "expected 400 oversized Content-Length, got: {reject}"
    );

    drop(client);
    stop.store(SHUTDOWN_DRAINING, Ordering::Release);
    server.join().unwrap();
    drop((handle, scheduler, tenant));
    assert_eq!(runtime.used(), Resources::default());
}
