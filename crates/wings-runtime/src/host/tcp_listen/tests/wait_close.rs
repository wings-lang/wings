use super::*;

#[tokio::test]
async fn wait_close_preserves_unread_payload_after_peer_half_close() {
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

    let payload = b"final-request-payload-before-half-close";
    let client = tokio::spawn(async move {
        let mut stream = TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        stream.write_all(payload).await.unwrap();
        stream.shutdown().await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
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

    let mut read_req = handle_payload(OP_READ, conn_handle);
    read_req.extend_from_slice(&1024u32.to_be_bytes());
    let read_resp = execute_op(&sessions, &actor, &read_req, 65536, sockets.clone(), None)
        .await
        .unwrap();
    assert_eq!(read_resp.as_slice()[0], STATUS_OK);
    assert_eq!(&read_resp.as_slice()[9..], payload);

    let eof_resp = execute_op(&sessions, &actor, &read_req, 65536, sockets.clone(), None)
        .await
        .unwrap();
    assert_eq!(eof_resp.as_slice()[0], STATUS_DISCONNECTED);

    client.await.unwrap();
    drop((resp, accept_resp, closed, read_resp, eof_resp));
    drop(sessions);
    assert_eq!(sockets.available_permits(), 16);
    assert_eq!(runtime.used(), baseline);
}

#[tokio::test]
async fn concurrent_read_and_wait_close_preserve_order_and_detect_eof() {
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
        let mut stream = TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        stream.write_all(b"chunk-one-").await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        stream.write_all(b"chunk-two").await.unwrap();
        stream.shutdown().await.unwrap();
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

    let sessions_wait = sessions.clone();
    let actor_wait = actor.clone();
    let sockets_wait = sockets.clone();
    let wait_task = tokio::spawn(async move {
        execute_op(
            &sessions_wait,
            &actor_wait,
            &handle_payload(OP_WAIT_CLOSE, conn_handle),
            65536,
            sockets_wait,
            None,
        )
        .await
        .unwrap()
    });

    // Let wait_close acquire read_lock first, then read concurrently.
    tokio::time::sleep(Duration::from_millis(5)).await;
    let mut received = Vec::new();
    let mut read_req = handle_payload(OP_READ, conn_handle);
    read_req.extend_from_slice(&64u32.to_be_bytes());
    loop {
        let read_resp = execute_op(&sessions, &actor, &read_req, 65536, sockets.clone(), None)
            .await
            .unwrap();
        if read_resp.as_slice()[0] == STATUS_DISCONNECTED {
            break;
        }
        assert_eq!(read_resp.as_slice()[0], STATUS_OK);
        received.extend_from_slice(&read_resp.as_slice()[9..]);
    }
    assert_eq!(received, b"chunk-one-chunk-two");

    let closed = wait_task.await.unwrap();
    assert_eq!(closed.as_slice()[0], STATUS_DISCONNECTED);

    client.await.unwrap();
    drop((resp, accept_resp, closed));
    drop(sessions);
    assert_eq!(sockets.available_permits(), 16);
    assert_eq!(runtime.used(), baseline);
}

#[tokio::test]
async fn wait_close_bounds_buffer_without_spinning_when_peer_keeps_writing() {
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

    let payload_len = READ_BUFFER_LIMIT + 8192;
    let expected: Vec<u8> = (0..payload_len).map(|i| (i % 251) as u8).collect();
    let to_send = expected.clone();
    let client = tokio::spawn(async move {
        let mut stream = TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        stream.write_all(&to_send).await.unwrap();
        stream.shutdown().await.unwrap();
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

    let sessions_wait = sessions.clone();
    let actor_wait = actor.clone();
    let sockets_wait = sockets.clone();
    let wait_task = tokio::spawn(async move {
        execute_op(
            &sessions_wait,
            &actor_wait,
            &handle_payload(OP_WAIT_CLOSE, conn_handle),
            65536,
            sockets_wait,
            None,
        )
        .await
        .unwrap()
    });

    // wait_close fills up to READ_BUFFER_LIMIT and parks waiting for read_space_notify.
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!wait_task.is_finished());

    let mut received = Vec::with_capacity(payload_len);
    let mut read_req = handle_payload(OP_READ, conn_handle);
    read_req.extend_from_slice(&(MAX_READ_CHUNK as u32).to_be_bytes());
    loop {
        let read_resp = execute_op(&sessions, &actor, &read_req, 65536, sockets.clone(), None)
            .await
            .unwrap();
        if read_resp.as_slice()[0] == STATUS_DISCONNECTED {
            break;
        }
        assert_eq!(read_resp.as_slice()[0], STATUS_OK);
        received.extend_from_slice(&read_resp.as_slice()[9..]);
    }
    assert_eq!(received, expected);

    let closed = tokio::time::timeout(Duration::from_secs(2), wait_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(closed.as_slice()[0], STATUS_DISCONNECTED);

    client.await.unwrap();
    drop((resp, accept_resp, closed));
    drop(sessions);
    assert_eq!(sockets.available_permits(), 16);
    assert_eq!(runtime.used(), baseline);
}
