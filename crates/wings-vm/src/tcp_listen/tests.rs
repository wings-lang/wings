use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn accounts() -> (ResourceAccount, ResourceAccount) {
    let limits = Resources {
        bytes: 4 << 20,
        processes: 4,
        ..Resources::default()
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let actor = tenant.process_accounted(limits).unwrap();
    (vm, actor)
}

fn sessions() -> (Arc<InboundSessions>, Arc<Semaphore>) {
    let sockets = Arc::new(Semaphore::new(16));
    let network = Arc::new(InboundNetwork {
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
    let (vm, actor) = accounts();
    let baseline = vm.used();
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
    assert_eq!(vm.used(), baseline);
}

#[tokio::test]
async fn wait_close_notifies_on_peer_disconnect_and_drop_refunds_quota() {
    let (vm, actor) = accounts();
    let baseline = vm.used();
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
    assert_eq!(vm.used(), baseline);
}

#[tokio::test]
async fn write_queue_backpressure_and_wait_writable_recovery() {
    let (vm, actor) = accounts();
    let baseline = vm.used();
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
        while let Ok(n) = stream.read(&mut sink).await {
            if n == 0 {
                break;
            }
        }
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
    for _ in 0..256 {
        let wr = execute_op(&sessions, &actor, &write_req, 65536, sockets.clone(), None)
            .await
            .unwrap();
        if wr.as_slice()[0] == STATUS_WOULD_BLOCK {
            saw_backpressure = true;
            break;
        }
        assert_eq!(wr.as_slice()[0], STATUS_OK);
    }
    assert!(
        saw_backpressure,
        "expected STATUS_WOULD_BLOCK on slow reader"
    );

    // Wake slow client so OP_WAIT_WRITABLE drains the queue and returns STATUS_OK.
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
    tokio::time::timeout(Duration::from_secs(3), client)
        .await
        .unwrap()
        .unwrap();
    drop((resp, accept_resp, writable));
    drop(sessions);
    assert_eq!(sockets.available_permits(), 16);
    assert_eq!(vm.used(), baseline);
}

#[tokio::test]
async fn subscribe_pushes_reads_and_disconnect_and_rejects_duplicate() {
    let (vm, actor) = accounts();
    let baseline = vm.used();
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
    let sink: EventSink =
        Arc::new(move |frame: &[u8]| tx.send(frame.to_vec()).map_err(|_| "closed".to_string()));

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
    assert_eq!(vm.used(), baseline);
}
