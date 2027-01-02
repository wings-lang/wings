use super::*;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

#[test]
fn read_bounded_line_handles_multiline_eof_and_limit() {
    let mut reader = BufReader::new(Cursor::new(b"first\nsecond\nlast-no-newline".as_slice()));
    let mut line = Vec::new();

    assert!(read_bounded_line(&mut reader, &mut line, 64).unwrap());
    assert_eq!(line, b"first\n");
    assert!(read_bounded_line(&mut reader, &mut line, 64).unwrap());
    assert_eq!(line, b"second\n");
    assert!(read_bounded_line(&mut reader, &mut line, 64).unwrap());
    assert_eq!(line, b"last-no-newline");
    assert!(!read_bounded_line(&mut reader, &mut line, 64).unwrap());

    let mut oversized = BufReader::new(Cursor::new(b"0123456789abcdef\nnext\n".as_slice()));
    let err = read_bounded_line(&mut oversized, &mut line, 8).unwrap_err();
    assert_eq!(err, LineReadError::TooLong);
    assert!(read_bounded_line(&mut oversized, &mut line, 64).unwrap());
    assert_eq!(line, b"next\n");
}

#[test]
fn stdio_request_errors_are_isolated_and_processing_continues() {
    use wings_runtime::{Scheduler, SchedulerConfig};

    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 8,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 4,
            requests: 4,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let cli_account = tenant
        .process_accounted(Resources {
            bytes: 8 << 20,
            ..limits
        })
        .unwrap();

    let mut input: &[u8] = b"not-json\n\
{\"message\":\"Missing\",\"args\":[]}\n\
{\"message\":\"AlsoMissing\",\"args\":[]}\n";
    let mut output = Vec::new();
    serve_stdio_stream(&cli_account, None, &handle, 4096, &mut input, &mut output).unwrap();

    let text = String::from_utf8(output).unwrap();
    let responses: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        responses.len(),
        3,
        "expected one error response per input line: {text}"
    );
    assert!(responses[0]["error"].is_string(), "invalid JSON: {text}");
    assert!(
        responses[1]["error"]
            .as_str()
            .unwrap()
            .contains("unknown handler Missing"),
        "{text}"
    );
    assert!(
        responses[2]["error"]
            .as_str()
            .unwrap()
            .contains("unknown handler AlsoMissing"),
        "loop terminated before the next request: {text}"
    );

    drop((handle, scheduler, cli_account, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn serve_protocol_metadata_and_rejections_match_wire_contract() {
    assert_eq!(ServeProtocol::TCP.scheme(), "tcp");
    assert_eq!(ServeProtocol::TCP.label(), "TCP");
    assert_eq!(ServeProtocol::HTTP.scheme(), "http");
    assert_eq!(ServeProtocol::HTTP.label(), "HTTP");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let mut client_tcp = TcpStream::connect(addr).unwrap();
    let (mut server_tcp, _) = listener.accept().unwrap();
    ServeProtocol::TCP.write_rejection(&mut server_tcp, b"{\"error\":\"server_busy\"}\n");
    drop(server_tcp);
    let mut tcp_buf = String::new();
    client_tcp.read_to_string(&mut tcp_buf).unwrap();
    assert_eq!(tcp_buf, "{\"error\":\"server_busy\"}\n");

    let mut client_http = TcpStream::connect(addr).unwrap();
    let (mut server_http, _) = listener.accept().unwrap();
    ServeProtocol::HTTP.write_rejection(&mut server_http, b"{\"error\":\"server_busy\"}\n");
    drop(server_http);
    let mut http_buf = String::new();
    client_http.read_to_string(&mut http_buf).unwrap();
    assert!(http_buf.starts_with("HTTP/1.1 503 Service Unavailable\r\n"));
    assert!(http_buf.contains("Connection: close\r\n"));
    assert!(http_buf.ends_with("\r\n\r\n{\"error\":\"server_busy\"}\n"));
}

#[test]
fn reactors_share_a_keepalive_limit_and_readmit_after_close() {
    use wings_runtime::{Scheduler, SchedulerConfig};

    let limits = Resources {
        bytes: 128 << 20,
        processes: 128,
        messages: 256,
        requests: 256,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 8,
            requests: 128,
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
            desired_shards: 2,
            limits: ConnectionLimits {
                max: 64,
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

    // Open 64 concurrent Keep-Alive connections (2x the legacy 32-thread cap).
    let mut clients = Vec::with_capacity(64);
    for _ in 0..64 {
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        clients.push(stream);
    }

    // Issue two Keep-Alive rounds across all 64 open connections.
    let mut buf = [0u8; 4096];
    for round in 0..2 {
        for client in &mut clients {
            let req = b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n"
                .as_slice();
            client.write_all(req).unwrap();
            let n = client.read(&mut buf).unwrap();
            let resp = std::str::from_utf8(&buf[..n]).unwrap();
            assert!(
                resp.starts_with("HTTP/1.1 200 OK"),
                "unexpected response on round {round}: {resp}"
            );
        }
    }

    let mut rejected = TcpStream::connect(addr).unwrap();
    rejected
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut response = String::new();
    rejected.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 503"));
    assert!(response.contains("server_busy"));

    let mut released = clients.pop().unwrap();
    released.shutdown(std::net::Shutdown::Write).unwrap();
    released.read_to_end(&mut Vec::new()).unwrap();
    let mut replacement = TcpStream::connect(addr).unwrap();
    replacement
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    replacement
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    response.clear();
    replacement.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 OK"));
    drop(clients);
    stop.store(SHUTDOWN_DRAINING, Ordering::Release);
    server.join().unwrap();
    drop((handle, scheduler, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[cfg(unix)]
#[test]
fn native_reactor_reuses_slab_slots_and_handles_half_closed_and_pipelined_http() {
    use wings_runtime::{Scheduler, SchedulerConfig};

    let limits = Resources {
        bytes: 128 << 20,
        processes: 128,
        messages: 256,
        requests: 256,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 8,
            requests: 64,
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
            desired_shards: 2,
            limits: ConnectionLimits::default(),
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

    // 1. Churn connect/disconnect cycles to exercise slab slot generation reuse & fd reuse.
    let mut buf = [0u8; 4096];
    for _ in 0..16 {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "got: {resp}");
    }

    // 2. Send two pipelined Keep-Alive HTTP requests in a single write_all call.
    let mut pipe_client = TcpStream::connect(addr).unwrap();
    pipe_client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    pipe_client
        .write_all(
            b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n\
              GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
    let mut combined = Vec::new();
    loop {
        let n = pipe_client.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        combined.extend_from_slice(&buf[..n]);
    }
    let text = std::str::from_utf8(&combined).unwrap();
    assert_eq!(text.matches("HTTP/1.1 200 OK").count(), 2, "got: {text}");
    drop(pipe_client);

    let mut posts = TcpStream::connect(addr).unwrap();
    posts
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let head = "POST /get HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n";
    write!(posts, "{head}[]{head}xx{head}[]GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
    let mut responses = String::new();
    posts.read_to_string(&mut responses).unwrap();
    let statuses: Vec<_> = responses
        .lines()
        .filter_map(|line| line.strip_prefix("HTTP/1.1 "))
        .collect();
    assert_eq!(
        statuses,
        [
            "404 Not Found",
            "400 Bad Request",
            "404 Not Found",
            "200 OK"
        ]
    );

    stop.store(SHUTDOWN_DRAINING, Ordering::Release);
    server.join().unwrap();
    drop((handle, scheduler, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn zero_alloc_json_scratch_borrows_unescaped_strings_and_reuses_arena_across_requests() {
    let mut scratch = json_arena::JsonScratch::default();
    let raw = br#"{"message":"ProcessBatch","args":[42,true,null,"fast-borrowed","esc\nstr",[1,-2,3],{"a":7,"b":"ok"}]}"#;

    let (view, msg, args) = scratch.parse_envelope(raw).unwrap();
    assert_eq!(msg, "ProcessBatch");
    // Unescaped `message` and `"fast-borrowed"` point directly inside `raw`!
    let raw_range = raw.as_ptr() as usize..raw.as_ptr() as usize + raw.len();
    assert!(raw_range.contains(&(msg.as_ptr() as usize)));
    assert_eq!(args.len(), 7);
    assert_eq!(view.as_i64(args[0]), Some(42));
    assert_eq!(view.as_bool(args[1]), Some(true));
    assert!(view.is_null(args[2]));
    let s_borrowed = view.as_str(args[3]).unwrap();
    assert_eq!(s_borrowed, "fast-borrowed");
    assert!(raw_range.contains(&(s_borrowed.as_ptr() as usize)));
    assert_eq!(view.as_str(args[4]), Some("esc\nstr"));
    let arr = view.as_array(args[5]).unwrap();
    assert_eq!(arr.len(), 3);
    assert_eq!(view.as_i64(arr[1]), Some(-2));
    let obj = view.as_object(args[6]).unwrap();
    assert_eq!(obj.len(), 2);

    // Unknown field, duplicate field, and missing message are rejected cleanly.
    assert!(scratch.parse_envelope(br#"{"args":[1]}"#).is_err());
    assert!(
        scratch
            .parse_envelope(br#"{"message":"A","extra":1}"#)
            .is_err()
    );
    assert!(
        scratch
            .parse_envelope(br#"{"message":"A","message":"B"}"#)
            .is_err()
    );

    // HTTP route modes: empty body -> [], array body -> [...], {"args":[...]} -> [...], struct object -> [obj].
    let (_, h1, a1) = scratch.parse_http_route("/Ping", b"   ").unwrap();
    assert_eq!(h1, "Ping");
    assert!(a1.is_empty());

    let (v2, h2, a2) = scratch
        .parse_http_route("/Send", br#"{"args":[9,"hi"]}"#)
        .unwrap();
    assert_eq!(h2, "Send");
    assert_eq!(a2.len(), 2);
    assert_eq!(v2.as_i64(a2[0]), Some(9));
    assert_eq!(v2.as_str(a2[1]), Some("hi"));

    let (v3, h3, a3) = scratch
        .parse_http_route("/Update", br#"{"x":1,"y":2}"#)
        .unwrap();
    assert_eq!(h3, "Update");
    assert_eq!(a3.len(), 1);
    assert_eq!(v3.as_object(a3[0]).unwrap().len(), 2);
}

#[cfg(unix)]
#[test]
fn multi_reactor_pool_distributes_pipelined_tcp_and_http_connections_across_4_shards() {
    use wings_runtime::{Scheduler, SchedulerConfig};

    let limits = Resources {
        bytes: 128 << 20,
        processes: 128,
        messages: 512,
        requests: 256,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 4,
            capacity: 16,
            requests: 128,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    assert_eq!(handle.worker_count(), 4);

    // Test multi-reactor TCP pipelining across 16 concurrent clients (4 per reactor shard).
    let tcp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp_addr = tcp_listener.local_addr().unwrap();
    tcp_listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicU8::new(SHUTDOWN_RUNNING));
    let stop_tcp = Arc::clone(&stop);
    let tenant_tcp = tenant.clone();
    let handle_tcp = handle.clone();
    let tcp_server = thread::spawn(move || {
        reactor_pool::serve_reactor_on_listener(reactor_pool::ListenerReactorConfig {
            protocol: ServeProtocol::TCP,
            listener: tcp_listener,
            admin_addr: None,
            desired_shards: 4,
            limits: ConnectionLimits::default(),
            stop_flag: &stop_tcp,
            wake_fd: None,
            app_tenant: &tenant_tcp,
            entries: None,
            local: None,
            handle: &handle_tcp,
            max_steps: 1024,
        })
        .unwrap();
    });

    let mut client_threads = Vec::new();
    for _ in 0..16 {
        client_threads.push(thread::spawn(move || {
            let mut s = TcpStream::connect(tcp_addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            // Send 3 pipelined JSON-RPC frames in a single write (exercises read_pos cursor without memmove!).
            s.write_all(
                b"{\"message\":\"NoSuch1\",\"args\":[1,\"hello\"]}\n\
                  {\"message\":\"NoSuch2\",\"args\":[]}\n\
                  {\"message\":\"NoSuch3\",\"args\":[[1,2,3]]}\n",
            )
            .unwrap();
            s.shutdown(std::net::Shutdown::Write).unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).unwrap();
            let lines: Vec<_> = resp.lines().collect();
            assert_eq!(
                lines.len(),
                3,
                "expected 3 pipelined responses, got: {resp}"
            );
            assert!(lines[0].contains("NoSuch1"));
            assert!(lines[1].contains("NoSuch2"));
            assert!(lines[2].contains("NoSuch3"));
        }));
    }
    for t in client_threads {
        t.join().unwrap();
    }

    stop.store(SHUTDOWN_DRAINING, Ordering::Release);
    tcp_server.join().unwrap();
    drop((handle, scheduler, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[cfg(target_os = "macos")]
#[test]
fn kqueue_poller_preserves_changelist_across_failed_kevent_call() {
    use std::os::fd::AsRawFd;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).unwrap();
    let (accepted, _) = listener.accept().unwrap();
    accepted.set_nonblocking(true).unwrap();
    client.write_all(b"x").unwrap();

    let mut poller = super::poller::ReactorPoller::new().unwrap();
    poller.register_conn(accepted.as_raw_fd(), 77);

    let mut events = Vec::new();
    // On macOS, `Duration::MAX` exceeds XNU's `itimerfix` limit (`tv_sec > 100_000_000`),
    // causing `kevent(2)` to return `-1` (`EINVAL`) without consuming `changes`.
    poller.wait(Duration::MAX, &mut events);
    assert!(events.is_empty());

    // Subsequent valid `wait` must still apply the queued `EV_ADD` changelist!
    poller.wait(Duration::from_millis(200), &mut events);
    assert!(
        events.iter().any(|ev| ev.token == 77 && ev.readable),
        "expected preserved EV_ADD to report token 77 readable, got: {events:?}"
    );
}

#[cfg(unix)]
#[test]
fn reactor_conn_write_stall_and_buffer_cap_mechanics() {
    use super::reactor::{MAX_REACTOR_WRITE_BUF_BYTES, ReactorConn};
    use super::reactor_pool::ActiveConnTicket;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (server_stream, _) = listener.accept().unwrap();
    server_stream.set_nonblocking(true).unwrap();
    let runtime = ResourceAccount::runtime(Resources {
        bytes: 16 << 20,
        ..Resources::default()
    });
    let tenant = runtime
        .tenant_accounted(Resources {
            bytes: 16 << 20,
            ..Resources::default()
        })
        .unwrap();
    let account = tenant
        .process_accounted(Resources {
            bytes: CONNECTION_QUOTA_BYTES,
            ..Resources::default()
        })
        .unwrap();
    let counter = Arc::new(AtomicUsize::new(0));
    let ticket = ActiveConnTicket::try_acquire(&counter, 8).unwrap();
    let charge = account
        .reserve(Resources {
            bytes: size_of::<ReactorConn>() as u64,
            ..Resources::default()
        })
        .unwrap();
    let idle = super::reactor::IdleConn {
        stream: server_stream,
        ticket,
        last_activity: Instant::now(),
    };
    let mut conn = ReactorConn::new(idle, account, charge);

    // Nothing pending: never stalls.
    let t0 = Instant::now();
    let idle = Duration::from_secs(300);
    assert!(!conn.check_timeout(t0 + SOCKET_IO_TIMEOUT, idle).is_zero());
    assert!(conn.check_timeout(t0 + idle, idle).is_zero());
    conn.set_frame_started_at(Some(t0));
    assert_eq!(
        conn.check_timeout(t0 + Duration::from_secs(29), idle),
        Duration::from_secs(1)
    );
    assert!(conn.check_timeout(t0 + SOCKET_IO_TIMEOUT, idle).is_zero());
    conn.set_frame_started_at(None);

    // Fresh output has a full timeout budget; expiry hits exactly at the
    // socket I/O timeout measured from first queueing or last progress.
    conn.queue_bytes(&[], b"abc");
    conn.set_write_progress_at(Some(t0));
    assert_eq!(conn.check_timeout(t0, idle), SOCKET_IO_TIMEOUT);
    assert_eq!(
        conn.check_timeout(t0 + SOCKET_IO_TIMEOUT - Duration::from_millis(1), idle),
        Duration::from_millis(1)
    );
    assert!(conn.check_timeout(t0 + SOCKET_IO_TIMEOUT, idle).is_zero());

    // A healthy flush drains the buffer and clears the stall clock.
    conn.set_write_progress_at(Some(t0));
    assert!(conn.flush_write(t0));
    assert!(!conn.has_write_progress());
    assert!(!conn.check_timeout(t0 + SOCKET_IO_TIMEOUT, idle).is_zero());
    let mut buf = [0u8; 8];
    let n = client.read(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"abc");

    assert!(conn.append_input(b"input", 32));
    conn.advance_read(5, t0);
    assert!(
        !conn
            .check_timeout(conn.last_activity + SOCKET_IO_TIMEOUT, idle)
            .is_zero()
    );
    assert_eq!(conn.account.used().bytes, size_of::<ReactorConn>() as u64);
    assert_eq!(conn.read_buf.capacity() + conn.write_buf.capacity(), 0);

    // Output beyond the hard cap closes the connection even when the client
    // drains eagerly: unbounded single replies cannot accumulate.
    let capacity = conn.write_buf.capacity();
    conn.queue_http_json(
        200,
        "OK",
        &vec![0u8; MAX_REACTOR_WRITE_BUF_BYTES],
        false,
        t0,
    );
    assert_eq!(conn.write_buf.capacity(), capacity);
    assert!(conn.write_buf.is_empty());
    assert!(!conn.flush_write(t0));
    drop(conn);
    drop((client, listener, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[cfg(unix)]
#[test]
fn reactor_rejects_http_smuggling_headers_with_400() {
    use wings_runtime::{Scheduler, SchedulerConfig};

    let limits = Resources {
        bytes: 128 << 20,
        processes: 128,
        messages: 256,
        requests: 64,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 8,
            requests: 64,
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
            desired_shards: 2,
            limits: ConnectionLimits::default(),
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

    let exchange = |request: &[u8]| {
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.write_all(request).unwrap();
        let mut resp = String::new();
        client.read_to_string(&mut resp).unwrap();
        resp
    };

    // Duplicate Content-Length must be rejected instead of silently
    // overwriting — identical or not, this server does not coalesce.
    let dup = exchange(
        b"POST /Ping HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(dup.starts_with("HTTP/1.1 400 Bad Request"), "got: {dup}");
    assert!(dup.contains("duplicate Content-Length"), "got: {dup}");

    // A whitespace-padded Transfer-Encoding field name must not slip past
    // the exact-name rejection into body framing.
    let padded = exchange(
        b"POST /Ping HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding : chunked\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(
        padded.starts_with("HTTP/1.1 400 Bad Request"),
        "got: {padded}"
    );
    assert!(
        padded.contains("invalid HTTP header field name"),
        "got: {padded}"
    );

    let chunked = exchange(
        b"POST /Ping HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
    );
    assert!(
        chunked.starts_with("HTTP/1.1 400 Bad Request"),
        "got: {chunked}"
    );

    let mut oversized_headers =
        Vec::from(&b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nX-Pad: "[..]);
    oversized_headers.resize(oversized_headers.len() + 9000, b'a');
    oversized_headers.extend_from_slice(b"\r\n\r\n");
    let oversized = exchange(&oversized_headers);
    assert!(
        oversized.starts_with("HTTP/1.1 400 Bad Request"),
        "got: {oversized}"
    );

    // Well-formed requests still pass through unaffected.
    let health = exchange(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    assert!(health.starts_with("HTTP/1.1 200 OK"), "got: {health}");

    // Business HTTP listener does not expose /metrics or /faults.
    for path in ["/metrics", "/faults"] {
        let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        let resp = exchange(req.as_bytes());
        assert!(
            resp.starts_with("HTTP/1.1 404 Not Found"),
            "{path} must not be exposed on business listener, got: {resp}"
        );
    }
    let unknown = exchange(
        b"GET /metrics/prometheus HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert!(unknown.starts_with("HTTP/1.1 404 Not Found"));

    let changed_host = exchange(
        b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n\
          GET /healthz HTTP/1.1\r\nHost: attacker.example\r\nConnection: close\r\n\r\n",
    );
    assert!(changed_host.starts_with("HTTP/1.1 200 OK"));
    assert!(changed_host.contains("HTTP/1.1 403 Forbidden"));

    let dns_rebinding =
        exchange(b"GET /metrics HTTP/1.1\r\nHost: attacker.example\r\nConnection: close\r\n\r\n");
    assert!(
        dns_rebinding.starts_with("HTTP/1.1 403 Forbidden"),
        "got: {dns_rebinding}"
    );

    let cross_origin = exchange(
        b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nOrigin: http://attacker.example\r\nConnection: close\r\n\r\n",
    );
    assert!(
        cross_origin.starts_with("HTTP/1.1 403 Forbidden"),
        "got: {cross_origin}"
    );

    let plain_text_post = exchange(
        b"POST /Ping HTTP/1.1\r\nHost: localhost\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    );
    assert!(
        plain_text_post.starts_with("HTTP/1.1 415 Unsupported Media Type"),
        "got: {plain_text_post}"
    );

    stop.store(SHUTDOWN_DRAINING, Ordering::Release);
    server.join().unwrap();
    drop((handle, scheduler, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn json_scratch_rejects_oversized_object_fields() {
    let mut body = String::from(r#"{"message":"ping","args":[{"#);
    for idx in 0..300 {
        if idx > 0 {
            body.push(',');
        }
        body.push_str(&format!("\"k{idx}\":1"));
    }
    body.push_str("}]}");
    let mut scratch = super::json_arena::JsonScratch::default();
    let err = scratch
        .parse_envelope(body.as_bytes())
        .err()
        .expect("object with >256 fields must be rejected");
    assert!(err.contains("field limit"), "unexpected error: {err}");
}

#[test]
fn connection_header_parses_comma_separated_tokens() {
    let lines =
        "Host: localhost\r\nConnection: Upgrade, close\r\nContent-Length: 4\r\n".split("\r\n");
    let headers = http::scan_http_request_headers(lines, false).unwrap();
    let content_len = headers.content_length;
    let close_conn = headers.close_conn;
    assert_eq!(content_len, 4);
    assert!(close_conn);
}

#[test]
fn dispatch_backpressure_errors_map_to_503_not_400() {
    for error in [
        wings_runtime::RuntimeError::RequestTableFull,
        wings_runtime::RuntimeError::ResourceExhausted(wings_runtime::ResourceExhaustion::new(
            wings_runtime::ResourceLevel::Process,
            wings_runtime::ResourceDimension::Messages,
            1,
            1,
            Some(1),
        )),
    ] {
        let rpc = RpcError::from_dispatch_error(error);
        assert!(
            matches!(rpc, RpcError::Backpressure(_)),
            "{error} must be classified as backpressure"
        );
        assert_eq!(rpc.http_status().0, 503);
        assert_eq!(rpc.code(), error.code());
        assert_eq!(rpc.message(), error.code());
    }
    let bad = RpcError::from_dispatch_error(wings_runtime::RuntimeError::InvalidHandler);
    assert!(matches!(bad, RpcError::BadRequest(_)));
    assert_eq!(bad.http_status().0, 400);
    for error in [
        wings_runtime::RuntimeError::StalePid,
        wings_runtime::RuntimeError::SchedulerDraining,
        wings_runtime::RuntimeError::SchedulerClosed,
    ] {
        let rpc = RpcError::from_dispatch_error(error);
        assert_eq!(rpc.message(), "actor_unavailable");
        assert_eq!(rpc.http_status().0, 503);
    }
}

#[test]
fn rpc_error_json_preserves_route_stage_and_hides_internal_quota_usage() {
    let detail = wings_runtime::ResourceExhaustion::new(
        wings_runtime::ResourceLevel::Process,
        wings_runtime::ResourceDimension::Bytes,
        4096,
        8192,
        Some(7777),
    );
    let err = wings_runtime::RuntimeError::ResourceExhausted(detail);
    let rpc = RpcError::from_dispatch_error(err).at_route("router");
    assert_eq!(rpc.http_status().0, 503);
    assert_eq!(rpc.code(), "resource_exhausted");
    assert_eq!(rpc.stage(), Some("router"));
    assert!(rpc.hint().is_some_and(|h| !h.contains("--max-bytes")));
    let mut body = Vec::new();
    rpc.write_json(&mut body);
    let rendered = String::from_utf8(body).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
    assert_eq!(parsed["error"], "resource_exhausted");
    assert_eq!(parsed["code"], "resource_exhausted");
    assert_eq!(parsed["stage"], "router");
    assert!(!rendered.contains("7777"));
    assert!(!rendered.contains("8192"));
    assert!(!rendered.contains("4096"));
    assert!(!rendered.contains("Process"));

    // Tenant-level backpressure does not get rewritten to RoutePressure.
    let tenant_err =
        wings_runtime::RuntimeError::ResourceExhausted(wings_runtime::ResourceExhaustion::new(
            wings_runtime::ResourceLevel::Tenant,
            wings_runtime::ResourceDimension::Messages,
            1,
            100,
            Some(100),
        ));
    let tenant_rpc = RpcError::from_dispatch_error(tenant_err).at_route("router");
    assert_eq!(tenant_rpc.stage(), None);
    let mut tenant_body = Vec::new();
    tenant_rpc.write_json(&mut tenant_body);
    let tenant_rendered = String::from_utf8(tenant_body).unwrap();
    assert!(!tenant_rendered.contains("Tenant"));
    assert!(!tenant_rendered.contains("100"));
}

#[test]
fn shard_entry_binding_cycles_instances_round_robin() {
    let entries = ["instance-0", "instance-1"];
    let bound: Vec<_> = (0..8u8)
        .map(|shard| *super::reactor_pool::entry_for_shard(&entries, shard))
        .collect();
    assert_eq!(
        bound,
        [
            "instance-0",
            "instance-1",
            "instance-0",
            "instance-1",
            "instance-0",
            "instance-1",
            "instance-0",
            "instance-1"
        ]
    );
    assert_eq!(*super::reactor_pool::entry_for_shard(&["only"], 15), "only");
}
