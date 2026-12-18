use super::*;

fn parse_handle_arg(payload: &[u8]) -> Result<u64, HostcallError> {
    let raw = payload
        .get(1..9)
        .ok_or_else(|| failed("missing inbound TCP handle"))?;
    Ok(u64::from_be_bytes(raw.try_into().map_err(failed)?))
}

fn status_with_handle(
    account: &ResourceAccount,
    limit: usize,
    status: u8,
    handle: u64,
) -> Result<HostcallResponse, HostcallError> {
    let mut out = [0u8; 9];
    out[0] = status;
    out[1..9].copy_from_slice(&handle.to_be_bytes());
    HostcallResponse::from_bytes(account, limit, &out)
}

pub(super) async fn execute_op(
    sessions: &Arc<InboundSessions>,
    account: &ResourceAccount,
    payload: &[u8],
    limit: usize,
    sockets: Arc<Semaphore>,
    event_sink: Option<EventSink>,
) -> Result<HostcallResponse, HostcallError> {
    match payload[0] {
        OP_BIND => op_bind(sessions, account, payload, limit, sockets).await,
        OP_ACCEPT => op_accept(sessions, account, payload, limit, sockets).await,
        OP_READ => op_read(sessions, account, payload, limit).await,
        OP_WRITE => op_write(sessions, account, payload, limit).await,
        OP_WAIT_WRITABLE => op_wait_writable(sessions, account, payload, limit).await,
        OP_WAIT_CLOSE => op_wait_close(sessions, account, payload, limit).await,
        OP_CLOSE_CONN => {
            let handle = parse_handle_arg(payload)?;
            let status = if sessions.close_conn(handle) {
                STATUS_OK
            } else {
                STATUS_DISCONNECTED
            };
            status_with_handle(account, limit, status, handle)
        }
        OP_CLOSE_LISTENER => {
            let handle = parse_handle_arg(payload)?;
            let status = if sessions.close_listener(handle) {
                STATUS_OK
            } else {
                STATUS_DISCONNECTED
            };
            status_with_handle(account, limit, status, handle)
        }
        OP_SUBSCRIBE => op_subscribe(sessions, account, payload, limit, event_sink).await,
        _ => Err(failed("invalid inbound TCP operation")),
    }
}

async fn op_bind(
    sessions: &Arc<InboundSessions>,
    account: &ResourceAccount,
    payload: &[u8],
    limit: usize,
    sockets: Arc<Semaphore>,
) -> Result<HostcallResponse, HostcallError> {
    let len_raw = payload
        .get(1..9)
        .ok_or_else(|| failed("missing bind address length"))?;
    let addr_len = u64::from_be_bytes(len_raw.try_into().map_err(failed)?) as usize;
    if !(3..=320).contains(&addr_len) {
        return Err(failed("invalid bind address length"));
    }
    let addr_bytes = payload
        .get(9..9 + addr_len)
        .ok_or_else(|| failed("truncated bind address"))?;
    let addr = std::str::from_utf8(addr_bytes).map_err(failed)?;
    let permit = sockets
        .try_acquire_owned()
        .map_err(|_| HostcallError::ResourceExhausted("TCP socket limit reached".into()))?;
    let charge = reserve(account, LISTENER_BASE_CHARGE)?;
    let listener = TcpListener::bind(addr).await.map_err(failed)?;
    let port = listener.local_addr().map_err(failed)?.port();
    let entry = Arc::new(ListenerEntry {
        listener,
        closed: AtomicBool::new(false),
        _permit: permit,
        _charge: charge,
    });
    let handle = sessions.alloc_listener(entry)?;
    let mut out = [0u8; 10];
    out[..8].copy_from_slice(&handle.to_be_bytes());
    out[8..10].copy_from_slice(&port.to_be_bytes());
    HostcallResponse::from_bytes(account, limit, &out)
}

async fn op_accept(
    sessions: &Arc<InboundSessions>,
    account: &ResourceAccount,
    payload: &[u8],
    limit: usize,
    sockets: Arc<Semaphore>,
) -> Result<HostcallResponse, HostcallError> {
    let handle = parse_handle_arg(payload)?;
    let Some(listener) = sessions.get_listener(handle) else {
        return Err(failed("invalid or closed listener handle"));
    };
    if listener.closed.load(Ordering::Acquire) {
        return Err(failed("listener closed"));
    }
    let (stream, _) = listener.listener.accept().await.map_err(failed)?;
    let _ = stream.set_nodelay(true);
    let permit = sockets
        .try_acquire_owned()
        .map_err(|_| HostcallError::ResourceExhausted("TCP connection limit reached".into()))?;
    let charge = reserve(account, CONN_BASE_CHARGE)?;
    let (read_half, write_half) = stream.into_split();
    let entry = Arc::new(ConnEntry {
        read_half: AsyncMutex::new(read_half),
        write_half: AsyncMutex::new(write_half),
        write_queue: Mutex::new(WriteQueue {
            buf: Vec::new(),
            offset: 0,
            _charge: None,
        }),
        writable_notify: Notify::new(),
        subscribed: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        closed_notify: Notify::new(),
        _permit: permit,
        _charge: charge,
    });
    let conn_handle = sessions.alloc_conn(entry)?;
    HostcallResponse::from_bytes(account, limit, &conn_handle.to_be_bytes())
}

async fn op_read(
    sessions: &Arc<InboundSessions>,
    account: &ResourceAccount,
    payload: &[u8],
    limit: usize,
) -> Result<HostcallResponse, HostcallError> {
    let handle = parse_handle_arg(payload)?;
    let max_bytes = payload
        .get(9..13)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
        .unwrap_or(MAX_READ_CHUNK);
    let Some(conn) = sessions.get_conn(handle) else {
        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
    };
    if conn.is_closed() {
        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
    }
    let read_cap = max_bytes.min(MAX_READ_CHUNK).min(limit.saturating_sub(9));
    if read_cap == 0 {
        return Err(HostcallError::PayloadTooLarge);
    }
    let reader = conn.read_half.lock().await;
    let mut buf = vec![0u8; read_cap + 9];
    buf[0] = STATUS_OK;
    buf[1..9].copy_from_slice(&handle.to_be_bytes());
    loop {
        if conn.is_closed() {
            return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
        }
        tokio::select! {
            biased;
            _ = conn.closed_notify.notified() => {
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            ready = reader.readable() => {
                if ready.is_err() {
                    conn.mark_closed();
                    return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                }
            }
        }
        match reader.try_read(&mut buf[9..]) {
            Ok(0) => {
                conn.mark_closed();
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            Ok(n) => {
                buf.truncate(9 + n);
                return HostcallResponse::from_vec(account, limit, buf);
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(_) => {
                conn.mark_closed();
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
        }
    }
}

fn flush_write_queue(conn: &ConnEntry, writer: &tokio::net::tcp::OwnedWriteHalf) -> Result<(), ()> {
    let mut q = conn.write_queue.lock().unwrap_or_else(|e| e.into_inner());
    while q.offset < q.buf.len() {
        match writer.try_write(&q.buf[q.offset..]) {
            Ok(0) => return Err(()),
            Ok(n) => q.offset += n,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => return Err(()),
        }
    }
    if q.offset == q.buf.len() {
        q.buf.clear();
        q.offset = 0;
        q._charge = None;
    } else if q.offset >= 4096 {
        let start = q.offset;
        let rem = q.buf.len() - start;
        q.buf.copy_within(start.., 0);
        q.buf.truncate(rem);
        q.offset = 0;
    }
    Ok(())
}

async fn op_write(
    sessions: &Arc<InboundSessions>,
    account: &ResourceAccount,
    payload: &[u8],
    limit: usize,
) -> Result<HostcallResponse, HostcallError> {
    let handle = parse_handle_arg(payload)?;
    let data = payload.get(9..).unwrap_or(&[]);
    let Some(conn) = sessions.get_conn(handle) else {
        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
    };
    if conn.is_closed() {
        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
    }
    let writer = conn.write_half.lock().await;
    if flush_write_queue(&conn, &writer).is_err() {
        conn.mark_closed();
        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
    }
    if data.is_empty() {
        return status_with_handle(account, limit, STATUS_OK, handle);
    }
    let mut written = 0usize;
    {
        let q = conn.write_queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.pending_len() == 0 {
            drop(q);
            while written < data.len() {
                match writer.try_write(&data[written..]) {
                    Ok(0) => {
                        conn.mark_closed();
                        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                    }
                    Ok(n) => written += n,
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        conn.mark_closed();
                        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                    }
                }
            }
        }
    }
    let remaining = &data[written..];
    if !remaining.is_empty() {
        let mut q = conn.write_queue.lock().unwrap_or_else(|e| e.into_inner());
        let new_pending = q.pending_len().saturating_add(remaining.len());
        if new_pending > WRITE_QUEUE_LIMIT {
            return status_with_handle(account, limit, STATUS_WOULD_BLOCK, handle);
        }
        let new_charge = reserve(account, new_pending)?;
        q.buf
            .try_reserve(remaining.len())
            .map_err(|e| HostcallError::ResourceExhausted(e.to_string()))?;
        q.buf.extend_from_slice(remaining);
        q._charge = Some(new_charge);
    }
    status_with_handle(account, limit, STATUS_OK, handle)
}

async fn op_wait_writable(
    sessions: &Arc<InboundSessions>,
    account: &ResourceAccount,
    payload: &[u8],
    limit: usize,
) -> Result<HostcallResponse, HostcallError> {
    let handle = parse_handle_arg(payload)?;
    let Some(conn) = sessions.get_conn(handle) else {
        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
    };
    let mut writer = conn.write_half.lock().await;
    loop {
        if conn.is_closed() {
            return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
        }
        if flush_write_queue(&conn, &writer).is_err() {
            conn.mark_closed();
            return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
        }
        let pending = conn
            .write_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_len();
        if pending <= WRITE_QUEUE_LIMIT / 2 {
            let _ = writer.flush().await;
            conn.writable_notify.notify_waiters();
            return status_with_handle(account, limit, STATUS_OK, handle);
        }
        tokio::select! {
            biased;
            _ = conn.closed_notify.notified() => {
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            ready = writer.writable() => {
                if ready.is_err() {
                    conn.mark_closed();
                    return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                }
            }
        }
    }
}

async fn op_wait_close(
    sessions: &Arc<InboundSessions>,
    account: &ResourceAccount,
    payload: &[u8],
    limit: usize,
) -> Result<HostcallResponse, HostcallError> {
    let handle = parse_handle_arg(payload)?;
    let Some(conn) = sessions.get_conn(handle) else {
        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
    };
    if conn.is_closed() {
        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
    }
    let reader = conn.read_half.lock().await;
    let mut peek = [0u8; 1];
    loop {
        if conn.is_closed() {
            return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
        }
        tokio::select! {
            biased;
            _ = conn.closed_notify.notified() => {
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            ready = reader.readable() => {
                if ready.is_err() {
                    conn.mark_closed();
                    return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                }
                match reader.try_read(&mut peek) {
                    Ok(0) => {
                        conn.mark_closed();
                        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                    }
                    Ok(_) => continue,
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(_) => {
                        conn.mark_closed();
                        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                    }
                }
            }
        }
    }
}

enum SubscribeRead {
    Continue,
    Disconnected,
    SinkClosed,
}

fn read_subscribe_chunk(
    reader: &tokio::net::tcp::OwnedReadHalf,
    handle: u64,
    read_cap: usize,
    sink: &EventSink,
) -> SubscribeRead {
    let chunk_cap = read_cap.min(4096);
    let mut buf = [0u8; 4096 + 9];
    buf[0] = STATUS_OK;
    buf[1..9].copy_from_slice(&handle.to_be_bytes());
    match reader.try_read(&mut buf[9..9 + chunk_cap]) {
        Ok(0) => SubscribeRead::Disconnected,
        Ok(n) => {
            if sink(&buf[..9 + n]).is_ok() {
                SubscribeRead::Continue
            } else {
                SubscribeRead::SinkClosed
            }
        }
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => SubscribeRead::Continue,
        Err(_) => SubscribeRead::Disconnected,
    }
}

async fn op_subscribe(
    sessions: &Arc<InboundSessions>,
    account: &ResourceAccount,
    payload: &[u8],
    limit: usize,
    event_sink: Option<EventSink>,
) -> Result<HostcallResponse, HostcallError> {
    let handle = parse_handle_arg(payload)?;
    let Some(sink) = event_sink else {
        return Err(failed("missing inbound TCP subscribe event sink"));
    };
    let Some(conn) = sessions.get_conn(handle) else {
        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
    };
    if conn.is_closed() {
        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
    }
    let read_cap = MAX_READ_CHUNK.min(limit.saturating_sub(9));
    if read_cap == 0 {
        return Err(HostcallError::PayloadTooLarge);
    }
    if conn.subscribed.swap(true, Ordering::AcqRel) {
        return Err(failed("inbound TCP connection already subscribed"));
    }
    tokio::spawn(async move {
        let reader = conn.read_half.lock().await;
        let mut close_frame = [0u8; 9];
        close_frame[0] = STATUS_DISCONNECTED;
        close_frame[1..9].copy_from_slice(&handle.to_be_bytes());
        loop {
            if conn.is_closed() {
                let _ = sink(&close_frame);
                break;
            }
            tokio::select! {
                biased;
                _ = conn.closed_notify.notified() => {
                    let _ = sink(&close_frame);
                    break;
                }
                ready = reader.readable() => {
                    if ready.is_err() {
                        conn.mark_closed();
                        let _ = sink(&close_frame);
                        break;
                    }
                }
            }
            match read_subscribe_chunk(&reader, handle, read_cap, &sink) {
                SubscribeRead::Continue => {}
                SubscribeRead::Disconnected => {
                    conn.mark_closed();
                    let _ = sink(&close_frame);
                    break;
                }
                SubscribeRead::SinkClosed => {
                    conn.mark_closed();
                    break;
                }
            }
        }
    });
    status_with_handle(account, limit, STATUS_OK, handle)
}
