use std::sync::atomic::AtomicUsize;

use super::*;

#[test]
fn subscribe_future_excludes_read_buffer_and_stays_compact() {
    fn future_size<F: std::future::Future>(
        _: fn(std::sync::Weak<InboundSessions>, Arc<ConnEntry>, u64, usize, EventSink) -> F,
    ) -> usize {
        std::mem::size_of::<F>()
    }
    let size = future_size(ops::run_subscribe_loop);
    assert!(
        size <= 1024,
        "subscribe loop future regressed to {size} bytes (expected <= 1024 B without inline 4 KiB buffer)"
    );
    let conn_size = std::mem::size_of::<ConnEntry>();
    assert!(
        conn_size <= 352,
        "ConnEntry regressed to {conn_size} bytes (expected <= 352 B with on-demand ReadAux)"
    );
}

#[tokio::test]
async fn subscribe_buffered_backpressure_preserves_order_and_refunds() {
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
    drop(bound);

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
    drop(accepted);

    // Pre-buffer bytes into ReadState before OP_SUBSCRIBE so the buffered branch runs first.
    {
        let entry = sessions.get_conn(conn).unwrap();
        let aux = entry.get_or_init_read_aux();
        let mut rs = aux.read_state.lock().unwrap();
        rs.reserve_space(&actor, 12).unwrap();
        rs.buf.extend(b"buffered-01|");
    }

    let delivered = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let delivered_sink = delivered.clone();
    let bp_once = Arc::new(AtomicUsize::new(0));
    let bp_sink = bp_once.clone();
    let done_notify = Arc::new(Notify::new());
    let done_sink = done_notify.clone();
    let sink: EventSink = Arc::new(move |frame: &[u8]| {
        if frame.first() == Some(&STATUS_OK) && bp_sink.fetch_add(1, Ordering::AcqRel) == 0 {
            return Err(crate::RuntimeError::RequestTableFull);
        }
        let is_close = frame.first() == Some(&STATUS_DISCONNECTED);
        delivered_sink.lock().unwrap().push(frame.to_vec());
        if is_close {
            done_sink.notify_one();
        }
        Ok(())
    });

    let sub_resp = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_SUBSCRIBE, conn),
        65536,
        sockets.clone(),
        Some(sink),
    )
    .await
    .unwrap();
    assert_eq!(sub_resp.as_slice()[0], STATUS_OK);
    drop(sub_resp);

    // Send live stream bytes after subscribing, then close client cleanly.
    client.write_all(b"stream-02").await.unwrap();
    drop(client);

    tokio::time::timeout(Duration::from_secs(3), done_notify.notified())
        .await
        .expect("subscribe loop should deliver close frame");

    let frames = delivered.lock().unwrap().clone();
    assert!(
        frames.len() >= 2,
        "expected data + close frames, got {frames:?}"
    );
    let mut payload = Vec::new();
    for frame in &frames[..frames.len() - 1] {
        assert_eq!(frame[0], STATUS_OK);
        assert_eq!(u64::from_be_bytes(frame[1..9].try_into().unwrap()), conn);
        payload.extend_from_slice(&frame[9..]);
    }
    assert_eq!(payload, b"buffered-01|stream-02");
    assert_eq!(frames.last().unwrap()[0], STATUS_DISCONNECTED);
    assert!(
        bp_once.load(Ordering::Acquire) >= 2,
        "expected backpressure retry"
    );

    assert!(sessions.close_listener(listener));
    drop(sessions);
    assert_eq!(sockets.available_permits(), 16);
    assert_eq!(actor.used().bytes, actor_base);
    assert_eq!(tenant.used().bytes, tenant_base);
    assert_eq!(runtime.used().bytes, runtime_base);
}

#[tokio::test]
async fn subscribe_backpressure_exits_promptly_when_connection_closes() {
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
    drop(bound);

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
    let conn = u64::from_be_bytes(accepted.as_slice()[0..8].try_into().unwrap());
    drop(accepted);

    let first_bp = Arc::new(Notify::new());
    let first_bp_sink = first_bp.clone();
    let closed_seen = Arc::new(Notify::new());
    let closed_sink = closed_seen.clone();
    let sink: EventSink = Arc::new(move |frame: &[u8]| {
        if frame.first() == Some(&STATUS_DISCONNECTED) {
            closed_sink.notify_one();
            return Ok(());
        }
        first_bp_sink.notify_one();
        Err(crate::RuntimeError::RequestTableFull)
    });

    let sub_resp = execute_op(
        &sessions,
        &actor,
        &handle_payload(OP_SUBSCRIBE, conn),
        65536,
        sockets.clone(),
        Some(sink),
    )
    .await
    .unwrap();
    assert_eq!(sub_resp.as_slice()[0], STATUS_OK);
    drop(sub_resp);

    client.write_all(b"stuck-frame").await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), first_bp.notified())
        .await
        .expect("subscribe loop should hit backpressure");

    // Closing the connection while backpressure retries are sleeping must break
    // out immediately rather than waiting through the ~920ms retry schedule.
    let closed_at = Instant::now();
    assert!(sessions.close_conn(conn));
    tokio::time::timeout(Duration::from_millis(200), closed_seen.notified())
        .await
        .expect("subscribe loop must abort backpressure retry promptly on close");
    assert!(
        closed_at.elapsed() < Duration::from_millis(150),
        "close abort took too long: {:?}",
        closed_at.elapsed()
    );

    drop(client);
    assert!(sessions.close_listener(listener));
    drop(sessions);
    assert_eq!(sockets.available_permits(), 16);
    assert_eq!(actor.used().bytes, actor_base);
    assert_eq!(tenant.used().bytes, tenant_base);
    assert_eq!(runtime.used().bytes, runtime_base);
}
