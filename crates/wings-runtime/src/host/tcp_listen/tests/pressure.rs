use super::*;

async fn connect(
    sessions: &Arc<InboundSessions>,
    actor: &ResourceAccount,
    listener: u64,
    port: u16,
) -> (u64, TcpStream) {
    let client = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let accepted = execute_op(
        sessions,
        actor,
        &handle_payload(OP_ACCEPT, listener),
        64,
        sessions.network.sockets.clone(),
        None,
    )
    .await
    .unwrap();
    (
        u64::from_be_bytes(accepted.as_slice().try_into().unwrap()),
        client,
    )
}

#[tokio::test]
async fn slow_readers_isolate_backlog_and_reconnect() {
    for slow in [0, 1, 4, 8] {
        tokio::time::timeout(Duration::from_secs(15), run(slow))
            .await
            .unwrap();
    }
}

async fn run(slow: usize) {
    let (runtime, actor) = accounts();
    let baseline = runtime.used();
    let (sessions, sockets) = sessions();
    let bound = execute_op(
        &sessions,
        &actor,
        &bind_payload("127.0.0.1:0"),
        64,
        sockets.clone(),
        None,
    )
    .await
    .unwrap();
    let listener = u64::from_be_bytes(bound.as_slice()[..8].try_into().unwrap());
    let port = u16::from_be_bytes(bound.as_slice()[8..10].try_into().unwrap());
    drop(bound);
    let (normal, mut reader) = connect(&sessions, &actor, listener, port).await;
    let normal_conn = sessions.get_conn(normal).unwrap();
    let payload = vec![17; MAX_READ_CHUNK];
    let mut clients = Vec::new();
    let mut peak = 0;
    for _ in 0..slow {
        let (handle, stream) = connect(&sessions, &actor, listener, port).await;
        let conn = sessions.get_conn(handle).unwrap();
        let mut submitted = 0usize;
        for _ in 0..512 {
            match conn.submit_write(&actor, &payload).unwrap() {
                STATUS_OK => submitted += payload.len(),
                STATUS_WOULD_BLOCK => break,
                status => panic!("unexpected status: {status}"),
            }
        }
        let pending = conn.write_queue.lock().unwrap().pending_len();
        assert!(submitted < 512 * payload.len());
        assert!(pending > WRITE_QUEUE_LIMIT - payload.len() && pending <= WRITE_QUEUE_LIMIT);
        peak = peak.max(pending);
        clients.push((handle, stream, submitted));
    }
    let mut latencies = Vec::with_capacity(128);
    for sequence in 0u8..128 {
        let start = Instant::now();
        assert_eq!(
            normal_conn.submit_write(&actor, &[sequence]).unwrap(),
            STATUS_OK
        );
        assert_eq!(reader.read_u8().await.unwrap(), sequence);
        latencies.push(start.elapsed().as_nanos());
    }
    latencies.sort_unstable();
    let start = Instant::now();
    for (handle, mut stream, mut remaining) in clients {
        let mut bytes = vec![0; MAX_READ_CHUNK];
        while remaining > 0 {
            let received = stream.read(&mut bytes).await.unwrap();
            assert!(received != 0 && received <= remaining);
            assert!(bytes[..received].iter().all(|&value| value == 17));
            remaining -= received;
        }
        let conn = sessions.get_conn(handle).unwrap();
        assert_eq!(conn.wait_writable().await, STATUS_OK);
        assert_eq!(conn.write_queue.lock().unwrap().pending_len(), 0);
        assert!(sessions.close_conn(handle));
    }
    let drain = start.elapsed();
    drop((normal_conn, reader));
    assert!(sessions.close_conn(normal));
    for _ in 0..=slow {
        let (handle, _client) = connect(&sessions, &actor, listener, port).await;
        assert!(sessions.close_conn(handle));
    }
    assert!(sessions.close_listener(listener));
    drop(sessions);
    assert_eq!(sockets.available_permits(), 16);
    assert_eq!(runtime.used(), baseline);
    println!(
        "slow={slow} normal_p99_ns={} peak_per_socket={peak} recovery={drain:?}",
        latencies[126]
    );
}
