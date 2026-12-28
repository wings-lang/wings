use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

mod pressure;
mod subscribe;
mod wait_close;

fn accounts_all(bytes: u64) -> (ResourceAccount, ResourceAccount, ResourceAccount) {
    let limits = Resources {
        bytes,
        processes: 4,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let actor = tenant.process_accounted(limits).unwrap();
    (runtime, tenant, actor)
}

fn accounts() -> (ResourceAccount, ResourceAccount) {
    let (runtime, _tenant, actor) = accounts_all(4 << 20);
    (runtime, actor)
}

fn sessions() -> (Arc<InboundSessions>, Arc<Semaphore>) {
    let sockets = Arc::new(Semaphore::new(16));
    let network = Arc::new(InboundNetwork {
        handle: OnceLock::new(),
        closed: AtomicBool::new(false),
        runtime: Mutex::new(None),
        sockets: sockets.clone(),
    });
    (
        Arc::new(InboundSessions {
            state: Mutex::new(SessionState::default()),
            network,
        }),
        sockets,
    )
}

fn bind_payload(addr: &str) -> Vec<u8> {
    let mut out = vec![OP_BIND];
    out.extend_from_slice(&(addr.len() as u64).to_be_bytes());
    out.extend_from_slice(addr.as_bytes());
    out
}

fn handle_payload(op: u8, handle: u64) -> Vec<u8> {
    let mut out = vec![op];
    out.extend_from_slice(&handle.to_be_bytes());
    out
}

#[tokio::test]
async fn bind_accept_read_write_disconnect_and_stale_handle_rejection() {
    let (runtime, actor) = accounts();
    let baseline = runtime.used();
    let (sessions, sockets) = sessions();

    let resp = execute_op(
        &sessions,
        &actor,
        &bind_payload("127.0.0.1:0"),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let bytes = resp.as_slice();
    assert_eq!(bytes.len(), 10);
    let listener_handle = u64::from_be_bytes(bytes[0..8].try_into().unwrap());
    let port = u16::from_be_bytes(bytes[8..10].try_into().unwrap());
    assert!(port > 0);

    let client_task = tokio::spawn(async move {
        let mut stream = TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        stream
            .write_all(b"GET /events HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut reply = [0u8; 5];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"hello");
        drop(stream);
    });

    let accept_resp = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_ACCEPT, listener_handle),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let conn_handle = u64::from_be_bytes(accept_resp.as_slice().try_into().unwrap());

    let mut read_req = handle_payload(OP_READ, conn_handle);
    read_req.extend_from_slice(&1024u32.to_be_bytes());
    let read_resp = execute_op(&sessions, &actor, &read_req, 65536, sockets.clone(), None)
        .await
        .unwrap();
    assert_eq!(read_resp.as_slice()[0], STATUS_OK);
    assert_eq!(
        u64::from_be_bytes(read_resp.as_slice()[1..9].try_into().unwrap()),
        conn_handle
    );
    assert_eq!(&read_resp.as_slice()[9..], b"GET /events HTTP/1.1\r\n\r\n");

    let mut write_req = handle_payload(OP_WRITE, conn_handle);
    write_req.extend_from_slice(b"hello");
    let write_resp = execute_op(&sessions, &actor, &write_req, 65536, sockets.clone(), None)
        .await
        .unwrap();
    assert_eq!(write_resp.as_slice()[0], STATUS_OK);

    client_task.await.unwrap();

    // Peer closed -> READ reports STATUS_DISCONNECTED.
    let eof_resp = execute_op(&sessions, &actor, &read_req, 65536, sockets.clone(), None)
        .await
        .unwrap();
    assert_eq!(eof_resp.as_slice()[0], STATUS_DISCONNECTED);

    // Close conn and verify stale handle cannot be reused even after another accept.
    let close_resp = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_CLOSE_CONN, conn_handle),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(close_resp.as_slice()[0], STATUS_OK);

    let stale_write = execute_op(&sessions, &actor, &write_req, 65536, sockets.clone(), None)
        .await
        .unwrap();
    assert_eq!(stale_write.as_slice()[0], STATUS_DISCONNECTED);

    let close_l = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_CLOSE_LISTENER, listener_handle),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(close_l.as_slice()[0], STATUS_OK);

    drop((
        resp,
        accept_resp,
        read_resp,
        write_resp,
        eof_resp,
        close_resp,
        stale_write,
        close_l,
    ));
    drop(sessions);
    assert_eq!(sockets.available_permits(), 16);
    assert_eq!(runtime.used(), baseline);
}

#[tokio::test]
async fn wait_close_notifies_on_peer_disconnect_and_drop_refunds_quota() {
    let (runtime, actor) = accounts();
    let baseline = runtime.used();
    let (sessions, sockets) = sessions();

    let resp = execute_op(
        &sessions,
        &actor,
        &bind_payload("127.0.0.1:0"),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let listener_handle = u64::from_be_bytes(resp.as_slice()[0..8].try_into().unwrap());
    let port = u16::from_be_bytes(resp.as_slice()[8..10].try_into().unwrap());

    let client = tokio::spawn(async move {
        let stream = TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(stream);
    });

    let accept_resp = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_ACCEPT, listener_handle),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let conn_handle = u64::from_be_bytes(accept_resp.as_slice().try_into().unwrap());

    let closed = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_WAIT_CLOSE, conn_handle),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(closed.as_slice()[0], STATUS_DISCONNECTED);
    assert_eq!(
        u64::from_be_bytes(closed.as_slice()[1..9].try_into().unwrap()),
        conn_handle
    );
    client.await.unwrap();

    // Dropping sessions without explicit close must still refund all permits & bytes.
    drop((resp, accept_resp, closed));
    drop(sessions);
    assert_eq!(sockets.available_permits(), 16);
    assert_eq!(runtime.used(), baseline);
}

#[tokio::test]
async fn write_queue_backpressure_and_wait_writable_recovery() {
    let (runtime, actor) = accounts();
    let baseline = runtime.used();
    let (sessions, sockets) = sessions();

    let resp = execute_op(
        &sessions,
        &actor,
        &bind_payload("127.0.0.1:0"),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let listener_handle = u64::from_be_bytes(resp.as_slice()[0..8].try_into().unwrap());
    let port = u16::from_be_bytes(resp.as_slice()[8..10].try_into().unwrap());

    // Slow client: connects and holds the socket open without reading until signaled.
    let resume_read = Arc::new(Notify::new());
    let resume_client = resume_read.clone();
    let client = tokio::spawn(async move {
        let mut stream = TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        resume_client.notified().await;
        let mut sink = [0u8; 16384];
        let mut received = 0;
        while let Ok(n) = stream.read(&mut sink).await {
            if n == 0 {
                break;
            }
            received += n;
        }
        received
    });

    let accept_resp = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_ACCEPT, listener_handle),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let conn_handle = u64::from_be_bytes(accept_resp.as_slice().try_into().unwrap());

    // Push 16 KiB chunks until kernel send buffer + 64 KiB user write queue fills.
    let mut write_req = handle_payload(OP_WRITE, conn_handle);
    write_req.extend_from_slice(&[b'x'; 16384]);
    let mut saw_backpressure = false;
    let mut submitted = 0;
    for _ in 0..256 {
        let wr = execute_op(&sessions, &actor, &write_req, 65536, sockets.clone(), None)
            .await
            .unwrap();
        if wr.as_slice()[0] == STATUS_WOULD_BLOCK {
            saw_backpressure = true;
            break;
        }
        assert_eq!(wr.as_slice()[0], STATUS_OK);
        submitted += write_req.len() - 9;
        tokio::task::yield_now().await;
    }
    assert!(
        saw_backpressure,
        "expected STATUS_WOULD_BLOCK on slow reader"
    );

    // Wake slow client so background drainer flushes the remaining queued bytes
    // even WITHOUT another OP_WRITE call, shrinking the write buffer and
    // refunding the queue reservation.
    let wait_req = handle_payload(OP_WAIT_WRITABLE, conn_handle);
    let sessions_bg = sessions.clone();
    let actor_bg = actor.clone();
    let sockets_bg = sockets.clone();
    let waiter = tokio::spawn(async move {
        execute_op(&sessions_bg, &actor_bg, &wait_req, 65536, sockets_bg, None)
            .await
            .unwrap()
    });
    resume_read.notify_one();
    let writable = tokio::time::timeout(Duration::from_secs(3), waiter)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(writable.as_slice()[0], STATUS_OK);

    // Confirm the write queue drains completely to 0 pending bytes and releases
    // oversized buffer capacity without needing a subsequent OP_WRITE.
    let conn_entry = sessions.get_conn(conn_handle).unwrap();
    let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let (pending, cap, has_charge) = {
            let q = conn_entry.write_queue.lock().unwrap();
            (q.pending_len(), q.buf.capacity(), q._charge.is_some())
        };
        if pending == 0 && !has_charge {
            assert!(
                cap <= 4096,
                "expected drained write buffer capacity <= 4096, got {cap}"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < drain_deadline,
            "write queue failed to drain autonomously: pending={pending}, has_charge={has_charge}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drop(conn_entry);

    let _ = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_CLOSE_CONN, conn_handle),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let _ = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_CLOSE_LISTENER, listener_handle),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let received = tokio::time::timeout(Duration::from_secs(3), client)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received, submitted);
    drop((resp, accept_resp, writable));
    drop(sessions);
    assert_eq!(sockets.available_permits(), 16);
    assert_eq!(runtime.used(), baseline);
}

#[tokio::test]
async fn subscribe_pushes_reads_and_disconnect_and_rejects_duplicate() {
    let (runtime, actor) = accounts();
    let baseline = runtime.used();
    let (sessions, sockets) = sessions();

    let resp = execute_op(
        &sessions,
        &actor,
        &bind_payload("127.0.0.1:0"),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let listener_handle = u64::from_be_bytes(resp.as_slice()[0..8].try_into().unwrap());
    let port = u16::from_be_bytes(resp.as_slice()[8..10].try_into().unwrap());

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let sink: EventSink = Arc::new(move |frame: &[u8]| {
        tx.send(frame.to_vec())
            .map_err(|_| crate::RuntimeError::SchedulerClosed)
    });

    let client = tokio::spawn(async move {
        let mut stream = TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        stream.write_all(b"ping-1").await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(stream);
    });

    let accept_resp = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_ACCEPT, listener_handle),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let conn_handle = u64::from_be_bytes(accept_resp.as_slice().try_into().unwrap());

    let mut sub_req = handle_payload(OP_SUBSCRIBE, conn_handle);
    sub_req.extend_from_slice(b"on_tcp_event");
    let sub_resp = execute_op(
        &sessions,
        &actor,
        &sub_req,
        65536,
        sockets.clone(),
        Some(sink.clone()),
    )
    .await
    .unwrap();
    assert_eq!(sub_resp.as_slice()[0], STATUS_OK);
    assert_eq!(
        u64::from_be_bytes(sub_resp.as_slice()[1..9].try_into().unwrap()),
        conn_handle
    );

    // Duplicate subscription on the same connection must be rejected.
    let dup_err = execute_op(
        &sessions,
        &actor,
        &sub_req,
        65536,
        sockets.clone(),
        Some(sink),
    )
    .await;
    assert!(dup_err.is_err());

    let mut received = Vec::new();
    let mut saw_disconnect = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !saw_disconnect {
        let frame = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            u64::from_be_bytes(frame[1..9].try_into().unwrap()),
            conn_handle
        );
        if frame[0] == STATUS_OK {
            received.extend_from_slice(&frame[9..]);
        } else {
            assert_eq!(frame[0], STATUS_DISCONNECTED);
            saw_disconnect = true;
        }
    }
    assert_eq!(received, b"ping-1");
    client.await.unwrap();

    let _ = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_CLOSE_CONN, conn_handle),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let _ = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_CLOSE_LISTENER, listener_handle),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    drop((resp, accept_resp, sub_resp));
    drop(sessions);
    assert_eq!(sockets.available_permits(), 16);
    assert_eq!(runtime.used(), baseline);
}

#[tokio::test]
async fn dropping_owner_releases_a_subscribed_socket_with_an_idle_peer() {
    let (runtime, actor) = accounts();
    let baseline = runtime.used();
    let (sessions, sockets) = sessions();
    let call = |payload: Vec<u8>, sink| {
        let sessions = sessions.clone();
        let sockets = sockets.clone();
        let actor = actor.clone();
        async move {
            execute_op(&sessions, &actor, &payload, 65536, sockets, sink)
                .await
                .unwrap()
        }
    };
    let bound = call(bind_payload("127.0.0.1:0"), None).await;
    let listener = u64::from_be_bytes(bound.as_slice()[..8].try_into().unwrap());
    let port = u16::from_be_bytes(bound.as_slice()[8..].try_into().unwrap());
    let mut peer = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let accepted = call(handle_payload(OP_ACCEPT, listener), None).await;
    let conn = u64::from_be_bytes(accepted.as_slice().try_into().unwrap());
    let sink: EventSink = Arc::new(|_| Ok(()));
    let sub = call(handle_payload(OP_SUBSCRIBE, conn), Some(sink)).await;
    assert_eq!(sub.as_slice()[0], STATUS_OK);
    tokio::task::yield_now().await;
    drop((bound, accepted, sub, sessions));
    let mut buffer = [0; 1];
    let received = tokio::time::timeout(Duration::from_secs(2), peer.read(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received, 0);
    assert_eq!(sockets.available_permits(), 16);
    assert_eq!(runtime.used(), baseline);
}

#[tokio::test]
async fn socket_quota_exhaustion_rejection_refund_and_reconnect() {
    let (runtime, actor) = accounts();
    let baseline = runtime.used();
    // 1 listener + 3 connections = 4 total socket permits.
    let sockets = Arc::new(Semaphore::new(4));
    let network = Arc::new(InboundNetwork {
        handle: OnceLock::new(),
        closed: AtomicBool::new(false),
        runtime: Mutex::new(None),
        sockets: sockets.clone(),
    });
    let sessions = Arc::new(InboundSessions {
        state: Mutex::new(SessionState::default()),
        network,
    });

    let resp = execute_op(
        &sessions,
        &actor,
        &bind_payload("127.0.0.1:0"),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let listener_handle = u64::from_be_bytes(resp.as_slice()[0..8].try_into().unwrap());
    let port = u16::from_be_bytes(resp.as_slice()[8..10].try_into().unwrap());
    assert_eq!(sockets.available_permits(), 3);

    // Fill all 3 connection permits.
    let mut clients = Vec::new();
    let mut handles = Vec::new();
    for _ in 0..3 {
        let client = TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        let accepted = execute_op(
            &sessions,
            &actor,
            &handle_payload(OP_ACCEPT, listener_handle),
            65536,
            sockets.clone(),
            None,
        )
        .await
        .unwrap();
        handles.push(u64::from_be_bytes(accepted.as_slice().try_into().unwrap()));
        clients.push(client);
    }
    assert_eq!(sockets.available_permits(), 0);

    // 4th connection exceeds the socket semaphore and must return ResourceExhausted.
    let _extra = TcpStream::connect(format!("127.0.0.1:{port}"))
        .await
        .unwrap();
    let rejected = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_ACCEPT, listener_handle),
        65536,
        sockets.clone(),
        None,
    )
    .await;
    assert!(matches!(rejected, Err(HostcallError::ResourceExhausted(_))));
    assert_eq!(sockets.available_permits(), 0);

    // Closing one connection must refund its permit, recycle the free slot with
    // incremented generation, and allow a fresh reconnect.
    let closed_handle = handles.remove(0);
    drop(clients.remove(0));
    let close_resp = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_CLOSE_CONN, closed_handle),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(close_resp.as_slice()[0], STATUS_OK);
    assert_eq!(sockets.available_permits(), 1);

    let reconnect_client = TcpStream::connect(format!("127.0.0.1:{port}"))
        .await
        .unwrap();
    let reaccepted = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_ACCEPT, listener_handle),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let new_handle = u64::from_be_bytes(reaccepted.as_slice().try_into().unwrap());
    assert!(!sessions.close_conn(closed_handle));
    assert!(sessions.get_conn(closed_handle).is_none());
    assert!(sessions.get_conn(new_handle).is_some());
    assert_eq!(
        decode_handle(new_handle).0,
        decode_handle(closed_handle).0,
        "O(1) free-list must reuse freed slot index"
    );
    assert_ne!(
        decode_handle(new_handle).1,
        decode_handle(closed_handle).1,
        "reused slot must advance generation"
    );
    handles.push(new_handle);
    clients.push(reconnect_client);

    // Close all connections and listener and verify exact quota & permit refund.
    for h in handles {
        let _ = execute_op(
            &sessions,
            &actor,
            &handle_payload(OP_CLOSE_CONN, h),
            65536,
            sockets.clone(),
            None,
        )
        .await
        .unwrap();
    }
    let _ = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_CLOSE_LISTENER, listener_handle),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    drop((resp, close_resp, reaccepted, clients, sessions));
    assert_eq!(sockets.available_permits(), 4);
    assert_eq!(runtime.used(), baseline);
}

#[test]
fn sync_write_and_close_fast_path_completes_and_refunds_without_tokio_spawn() {
    let (runtime, actor) = accounts();
    let baseline = runtime.used();
    let driver = AsyncDriver::configured(
        crate::host::async_driver::AsyncDriverConfig::default(),
        None,
        Some(inbound_network),
    );
    let mut grant = crate::CapabilityGrant::new([TCP_LISTEN_CAPABILITY]);
    assert!(
        driver
            .bind(TCP_LISTEN_CAPABILITY, &mut grant, None)
            .unwrap()
    );
    let sessions = grant.tcp_listen.clone().unwrap();

    let run_req = |payload: &[u8], deadline: Instant| {
        let req = sessions.clone().prepare(&actor, payload).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        req.submit(
            &driver,
            &actor,
            deadline,
            65536,
            payload,
            Box::new(move |_id, status, resp| {
                let bytes = resp.map(|r| r.as_slice().to_vec()).unwrap_or_default();
                let _ = tx.send((status, bytes));
            }),
        )
        .unwrap();
        rx.recv_timeout(Duration::from_secs(3)).unwrap()
    };

    let (status, bound) = run_req(
        &bind_payload("127.0.0.1:0"),
        Instant::now() + Duration::from_secs(3),
    );
    assert_eq!(status, wings_abi::STATUS_OK);
    let listener = u64::from_be_bytes(bound[..8].try_into().unwrap());
    let port = u16::from_be_bytes(bound[8..10].try_into().unwrap());

    let mut peer = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let (status, accepted) = run_req(
        &handle_payload(OP_ACCEPT, listener),
        Instant::now() + Duration::from_secs(3),
    );
    assert_eq!(status, wings_abi::STATUS_OK);
    let conn = u64::from_be_bytes(accepted.try_into().unwrap());

    // Expired deadline on sync fast path must still return Timeout.
    let mut write_req = handle_payload(OP_WRITE, conn);
    write_req.extend_from_slice(b"sync-fast");
    let (expired_status, _) = run_req(&write_req, Instant::now() - Duration::from_millis(1));
    assert_eq!(expired_status, wings_abi::STATUS_TIMEOUT);

    // Valid deadline writes directly via try_sync_write.
    let (write_status, write_body) = run_req(&write_req, Instant::now() + Duration::from_secs(3));
    assert_eq!(write_status, wings_abi::STATUS_OK);
    assert_eq!(write_body[0], STATUS_OK);
    let mut received = [0u8; 9];
    std::io::Read::read_exact(&mut peer, &mut received).unwrap();
    assert_eq!(&received, b"sync-fast");

    // Sync close conn & listener.
    let (close_status, close_body) = run_req(
        &handle_payload(OP_CLOSE_CONN, conn),
        Instant::now() + Duration::from_secs(3),
    );
    assert_eq!(close_status, wings_abi::STATUS_OK);
    assert_eq!(close_body[0], STATUS_OK);
    let (close_l_status, close_l_body) = run_req(
        &handle_payload(OP_CLOSE_LISTENER, listener),
        Instant::now() + Duration::from_secs(3),
    );
    assert_eq!(close_l_status, wings_abi::STATUS_OK);
    assert_eq!(close_l_body[0], STATUS_OK);

    drop((peer, sessions, grant));
    driver.shutdown();
    assert_eq!(runtime.used(), baseline);
}

#[tokio::test]
async fn op_read_reserves_before_waiting_hands_off_without_double_charge_and_refunds() {
    let (runtime, tenant, actor) = accounts_all(4 << 20);
    let runtime_base = runtime.used().bytes;
    let tenant_base = tenant.used().bytes;
    let actor_base = actor.used().bytes;
    let (sessions, sockets) = sessions();

    let bound = execute_op(
        &sessions,
        &actor,
        &bind_payload("127.0.0.1:0"),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let listener = u64::from_be_bytes(bound.as_slice()[0..8].try_into().unwrap());
    let port = u16::from_be_bytes(bound.as_slice()[8..10].try_into().unwrap());

    let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let accepted = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_ACCEPT, listener),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let conn = u64::from_be_bytes(accepted.as_slice().try_into().unwrap());
    drop((bound, accepted));

    let steady_runtime = runtime.used().bytes;
    let steady_tenant = tenant.used().bytes;
    let steady_actor = actor.used().bytes;
    assert_eq!(
        steady_actor - actor_base,
        (LISTENER_BASE_CHARGE + CONN_BASE_CHARGE) as u64
    );

    let read_cap = 2048u32;
    let expected_buf = u64::from(read_cap) + 9;
    let mut read_req = handle_payload(OP_READ, conn);
    read_req.extend_from_slice(&read_cap.to_be_bytes());

    // 1. Waiting read reserves the full buffer across Process -> Tenant -> Runtime
    //    before any socket data arrives, then hands the same reservation to the
    //    response without double charging.
    let sessions_bg = sessions.clone();
    let actor_bg = actor.clone();
    let sockets_bg = sockets.clone();
    let req_bg = read_req.clone();
    let read_task = tokio::spawn(async move {
        execute_op(&sessions_bg, &actor_bg, &req_bg, 65536, sockets_bg, None).await
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if actor.used().bytes >= steady_actor + expected_buf {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "waiting op_read did not reserve buffer: actor={} steady={}",
            actor.used().bytes,
            steady_actor
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let waiting_delta = actor.used().bytes - steady_actor;
    assert!(waiting_delta >= expected_buf);
    assert_eq!(tenant.used().bytes - steady_tenant, waiting_delta);
    assert_eq!(runtime.used().bytes - steady_runtime, waiting_delta);

    client.write_all(b"hello-ledger").await.unwrap();
    let read_resp = read_task.await.unwrap().unwrap();
    assert_eq!(read_resp.as_slice()[0], STATUS_OK);
    assert_eq!(&read_resp.as_slice()[9..], b"hello-ledger");
    // Handoff preserves the exact reservation without double charging.
    assert_eq!(read_resp.charged_bytes(), waiting_delta);
    assert_eq!(actor.used().bytes - steady_actor, waiting_delta);
    assert_eq!(tenant.used().bytes - steady_tenant, waiting_delta);
    assert_eq!(runtime.used().bytes - steady_runtime, waiting_delta);

    drop(read_resp);
    assert_eq!(actor.used().bytes, steady_actor);
    assert_eq!(tenant.used().bytes, steady_tenant);
    assert_eq!(runtime.used().bytes, steady_runtime);

    // 2. Cancelled / aborted waiting read refunds completely.
    let sessions_bg = sessions.clone();
    let actor_bg = actor.clone();
    let sockets_bg = sockets.clone();
    let req_bg = read_req.clone();
    let cancel_task = tokio::spawn(async move {
        execute_op(&sessions_bg, &actor_bg, &req_bg, 65536, sockets_bg, None).await
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while actor.used().bytes < steady_actor + expected_buf {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    cancel_task.abort();
    let _ = cancel_task.await;
    assert_eq!(actor.used().bytes, steady_actor);
    assert_eq!(tenant.used().bytes, steady_tenant);
    assert_eq!(runtime.used().bytes, steady_runtime);

    // 3. EOF during waiting read releases the read buffer before constructing
    //    the 9-byte disconnect reply, then refunds completely when dropped.
    let sessions_bg = sessions.clone();
    let actor_bg = actor.clone();
    let sockets_bg = sockets.clone();
    let req_bg = read_req.clone();
    let eof_task = tokio::spawn(async move {
        execute_op(&sessions_bg, &actor_bg, &req_bg, 65536, sockets_bg, None).await
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while actor.used().bytes < steady_actor + expected_buf {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    drop(client);
    let eof_resp = eof_task.await.unwrap().unwrap();
    assert_eq!(eof_resp.as_slice()[0], STATUS_DISCONNECTED);
    assert_eq!(actor.used().bytes - steady_actor, 9);
    assert_eq!(tenant.used().bytes - steady_tenant, 9);
    assert_eq!(runtime.used().bytes - steady_runtime, 9);
    drop(eof_resp);

    assert!(sessions.close_conn(conn));
    assert!(sessions.close_listener(listener));
    drop(sessions);
    assert_eq!(sockets.available_permits(), 16);
    assert_eq!(actor.used().bytes, actor_base);
    assert_eq!(tenant.used().bytes, tenant_base);
    assert_eq!(runtime.used().bytes, runtime_base);
}

#[tokio::test]
async fn op_read_tight_quota_rejects_without_consuming_socket_data() {
    // Allow account baselines + listener (2048) + connection (4096) + small
    // replies (<= 256 bytes headroom), while denying a 4096-byte read buffer.
    let (runtime_probe, tenant_probe, _actor_probe) = accounts_all(1 << 20);
    let overhead = runtime_probe.used().bytes.max(tenant_probe.used().bytes);
    drop((runtime_probe, tenant_probe, _actor_probe));
    let ceiling = overhead + (LISTENER_BASE_CHARGE + CONN_BASE_CHARGE + 256) as u64;
    let (runtime, tenant, actor) = accounts_all(ceiling);
    let runtime_base = runtime.used().bytes;
    let tenant_base = tenant.used().bytes;
    let actor_base = actor.used().bytes;
    let (sessions, sockets) = sessions();

    let bound = execute_op(
        &sessions,
        &actor,
        &bind_payload("127.0.0.1:0"),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let listener = u64::from_be_bytes(bound.as_slice()[0..8].try_into().unwrap());
    let port = u16::from_be_bytes(bound.as_slice()[8..10].try_into().unwrap());
    drop(bound);

    let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    client.write_all(b"preserved-payload").await.unwrap();

    let accepted = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_ACCEPT, listener),
        65536,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let conn = u64::from_be_bytes(accepted.as_slice().try_into().unwrap());
    drop(accepted);

    let steady_actor = actor.used().bytes;
    let steady_tenant = tenant.used().bytes;
    let steady_runtime = runtime.used().bytes;
    let mut oversized_read = handle_payload(OP_READ, conn);
    oversized_read.extend_from_slice(&4096u32.to_be_bytes());
    let rejected = execute_op(
        &sessions,
        &actor,
        &oversized_read,
        65536,
        sockets.clone(),
        None,
    )
    .await;
    assert!(matches!(rejected, Err(HostcallError::ResourceExhausted(_))));
    assert_eq!(actor.used().bytes, steady_actor);
    assert_eq!(tenant.used().bytes, steady_tenant);
    assert_eq!(runtime.used().bytes, steady_runtime);

    // A smaller read that fits the remaining 256-byte headroom must still see
    // the exact unconsumed bytes on the socket.
    let mut small_read = handle_payload(OP_READ, conn);
    small_read.extend_from_slice(&64u32.to_be_bytes());
    let ok_resp = execute_op(&sessions, &actor, &small_read, 65536, sockets.clone(), None)
        .await
        .unwrap();
    assert_eq!(ok_resp.as_slice()[0], STATUS_OK);
    assert_eq!(&ok_resp.as_slice()[9..], b"preserved-payload");
    drop(ok_resp);

    drop(client);
    assert!(sessions.close_conn(conn));
    assert!(sessions.close_listener(listener));
    drop(sessions);
    assert_eq!(sockets.available_permits(), 16);
    assert_eq!(actor.used().bytes, actor_base);
    assert_eq!(tenant.used().bytes, tenant_base);
    assert_eq!(runtime.used().bytes, runtime_base);
}
