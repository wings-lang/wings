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

pub(super) fn try_sync_write(
    sessions: &Arc<InboundSessions>,
    handle_rt: &tokio::runtime::Handle,
    account: &ResourceAccount,
    payload: &[u8],
    limit: usize,
) -> Result<HostcallResponse, HostcallError> {
    let handle = parse_handle_arg(payload)?;
    let status = match sessions.get_conn(handle) {
        Some(conn) => conn.submit_write_on(handle_rt, account, &payload[9..])?,
        None => STATUS_DISCONNECTED,
    };
    status_with_handle(account, limit, status, handle)
}

pub(super) fn try_sync_close_conn(
    sessions: &Arc<InboundSessions>,
    account: &ResourceAccount,
    payload: &[u8],
    limit: usize,
) -> Result<HostcallResponse, HostcallError> {
    let handle = parse_handle_arg(payload)?;
    let status = if sessions.close_conn(handle) {
        STATUS_OK
    } else {
        STATUS_DISCONNECTED
    };
    status_with_handle(account, limit, status, handle)
}

pub(super) fn try_sync_close_listener(
    sessions: &Arc<InboundSessions>,
    account: &ResourceAccount,
    payload: &[u8],
    limit: usize,
) -> Result<HostcallResponse, HostcallError> {
    let handle = parse_handle_arg(payload)?;
    let status = if sessions.close_listener(handle) {
        STATUS_OK
    } else {
        STATUS_DISCONNECTED
    };
    status_with_handle(account, limit, status, handle)
}

pub(super) fn try_sync_subscribe(
    sessions: &Arc<InboundSessions>,
    handle_rt: &tokio::runtime::Handle,
    account: &ResourceAccount,
    payload: &[u8],
    limit: usize,
    event_sink: Option<EventSink>,
) -> Result<HostcallResponse, HostcallError> {
    start_subscribe(sessions, handle_rt, account, payload, limit, event_sink)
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
        OP_WRITE | OP_WAIT_WRITABLE => {
            let handle = parse_handle_arg(payload)?;
            let status = match sessions.get_conn(handle) {
                Some(conn) if payload[0] == OP_WRITE => {
                    conn.submit_write(account, &payload[9..])?
                }
                Some(conn) => conn.wait_writable().await,
                None => STATUS_DISCONNECTED,
            };
            status_with_handle(account, limit, status, handle)
        }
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
        closed_notify: Notify::new(),
        _permit: permit,
        _charge: charge,
    });
    let handle = sessions.alloc_listener(entry)?;
    let mut out = [0u8; 10];
    out[..8].copy_from_slice(&handle.to_be_bytes());
    out[8..10].copy_from_slice(&port.to_be_bytes());
    HostcallResponse::from_bytes(account, limit, &out).inspect_err(|_| {
        sessions.close_listener(handle);
    })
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
    let closed = listener.closed_notify.notified();
    if listener.closed.load(Ordering::Acquire) {
        return Err(failed("listener closed"));
    }
    let (stream, _) = tokio::select! {
        biased;
        _ = closed => return Err(failed("listener closed")),
        result = listener.listener.accept() => result.map_err(failed)?,
    };
    let _ = stream.set_nodelay(true);
    let permit = sockets
        .try_acquire_owned()
        .map_err(|_| HostcallError::ResourceExhausted("TCP connection limit reached".into()))?;
    let charge = reserve(account, CONN_BASE_CHARGE)?;
    let entry = Arc::new(ConnEntry {
        stream,
        read_lock: AsyncMutex::new(()),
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
    HostcallResponse::from_bytes(account, limit, &conn_handle.to_be_bytes()).inspect_err(|_| {
        sessions.close_conn(conn_handle);
    })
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
    let buf_len = read_cap + 9;
    let _read_guard = conn.read_lock.lock().await;
    if conn.is_closed() {
        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
    }
    let mut buf_charge = reserve(account, buf_len)?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(buf_len)
        .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
    let extra_cap = buf.capacity().saturating_sub(buf_len);
    if extra_cap > 0 {
        buf_charge.merge(reserve(account, extra_cap)?);
    }
    buf.resize(buf_len, 0);
    buf[0] = STATUS_OK;
    buf[1..9].copy_from_slice(&handle.to_be_bytes());
    loop {
        if conn.is_closed() {
            drop(buf);
            drop(buf_charge);
            return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
        }
        tokio::select! {
            biased;
            _ = conn.closed_notify.notified() => {
                drop(buf);
                drop(buf_charge);
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            ready = conn.stream.readable() => {
                if ready.is_err() {
                    conn.mark_closed();
                    drop(buf);
                    drop(buf_charge);
                    return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                }
            }
        }
        match conn.stream.try_read(&mut buf[9..]) {
            Ok(0) => {
                conn.mark_closed();
                drop(buf);
                drop(buf_charge);
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            Ok(n) => {
                buf.truncate(9 + n);
                return HostcallResponse::from_reserved_vec(limit, buf, buf_charge);
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(_) => {
                conn.mark_closed();
                drop(buf);
                drop(buf_charge);
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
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
    let _read_guard = conn.read_lock.lock().await;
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
            ready = conn.stream.readable() => {
                if ready.is_err() {
                    conn.mark_closed();
                    return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                }
                match conn.stream.try_read(&mut peek) {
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

async fn push_event_with_backpressure(sink: &EventSink, frame: &[u8]) -> bool {
    for attempt in 0..200u32 {
        match sink(frame) {
            Ok(()) => return true,
            Err(err) if crate::VmError::is_backpressure(&err) => {
                let wait_ms = if attempt < 20 { 1 } else { 5 };
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            }
            Err(_) => return false,
        }
    }
    false
}

fn try_read_subscribe_frame(
    stream: &tokio::net::TcpStream,
    handle: u64,
    read_cap: usize,
    sink: &EventSink,
    account: &ResourceAccount,
) -> Result<Option<(Vec<u8>, Reservation)>, ()> {
    let chunk_cap = read_cap.min(4096);
    let mut buf = [0u8; 4096 + 9];
    buf[0] = STATUS_OK;
    buf[1..9].copy_from_slice(&handle.to_be_bytes());
    match stream.try_read(&mut buf[9..9 + chunk_cap]) {
        Ok(0) => Err(()),
        Ok(count) => {
            let frame = &buf[..9 + count];
            match sink(frame) {
                Ok(()) => Ok(None),
                Err(err) if crate::VmError::is_backpressure(&err) => {
                    let charge = reserve(account, frame.len()).map_err(|_| ())?;
                    let mut retry = Vec::new();
                    retry.try_reserve_exact(frame.len()).map_err(|_| ())?;
                    retry.extend_from_slice(frame);
                    Ok(Some((retry, charge)))
                }
                Err(_) => Err(()),
            }
        }
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(_) => Err(()),
    }
}

async fn op_subscribe(
    sessions: &Arc<InboundSessions>,
    account: &ResourceAccount,
    payload: &[u8],
    limit: usize,
    event_sink: Option<EventSink>,
) -> Result<HostcallResponse, HostcallError> {
    start_subscribe(
        sessions,
        &tokio::runtime::Handle::current(),
        account,
        payload,
        limit,
        event_sink,
    )
}

fn start_subscribe(
    sessions: &Arc<InboundSessions>,
    rt: &tokio::runtime::Handle,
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
    let response = status_with_handle(account, limit, STATUS_OK, handle)?;
    if conn.subscribed.swap(true, Ordering::AcqRel) {
        return Err(failed("inbound TCP connection already subscribed"));
    }
    let sessions_bg = Arc::downgrade(sessions);
    rt.spawn(async move {
        let _read_guard = conn.read_lock.lock().await;
        let mut close_frame = [0u8; 9];
        close_frame[0] = STATUS_DISCONNECTED;
        close_frame[1..9].copy_from_slice(&handle.to_be_bytes());
        loop {
            let closed = conn.closed_notify.notified();
            if conn.is_closed() {
                break;
            }
            tokio::select! {
                biased;
                _ = closed => break,
                ready = conn.stream.readable() => {
                    if ready.is_err() {
                        break;
                    }
                }
            }
            match try_read_subscribe_frame(
                &conn.stream,
                handle,
                read_cap,
                &sink,
                conn._charge.account(),
            ) {
                Ok(None) => {}
                Ok(Some((frame, _charge))) => {
                    if !push_event_with_backpressure(&sink, &frame).await {
                        break;
                    }
                }
                Err(()) => break,
            }
        }
        drop(_read_guard);
        if let Some(sessions) = sessions_bg.upgrade() {
            sessions.close_conn(handle);
            drop(sessions);
            drop(conn);
            let _ = push_event_with_backpressure(&sink, &close_frame).await;
        }
    });
    Ok(response)
}
