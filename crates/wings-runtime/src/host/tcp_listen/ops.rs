use super::read::{op_read, op_wait_close};
use super::*;

pub(super) fn parse_handle_arg(payload: &[u8]) -> Result<u64, HostcallError> {
    let raw = payload
        .get(1..9)
        .ok_or_else(|| failed("missing inbound TCP handle"))?;
    Ok(u64::from_be_bytes(raw.try_into().map_err(failed)?))
}

pub(super) fn status_with_handle(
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
        read_aux: Mutex::new(None),
        write_queue: Mutex::new(WriteQueue::default()),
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

async fn push_event_with_backpressure(
    sink: &EventSink,
    frame: &[u8],
    cancel_on_close: Option<&ConnEntry>,
) -> bool {
    for attempt in 0..200u32 {
        if cancel_on_close.is_some_and(ConnEntry::is_closed) {
            return false;
        }
        match sink(frame) {
            Ok(()) => return true,
            Err(err) if err.is_backpressure() => {
                let wait = Duration::from_millis(if attempt < 20 { 1 } else { 5 });
                if let Some(conn) = cancel_on_close {
                    let closed = conn.closed_notify.notified();
                    if conn.is_closed() {
                        return false;
                    }
                    tokio::select! {
                        biased;
                        _ = closed => return false,
                        _ = tokio::time::sleep(wait) => {}
                    }
                } else {
                    tokio::time::sleep(wait).await;
                }
            }
            Err(_) => return false,
        }
    }
    false
}

enum BufferedSubscribeAction {
    Empty,
    Eof,
    Delivered,
    Retry(Vec<u8>, Reservation),
    Closed,
}

fn try_take_buffered_subscribe_frame(
    aux: &ReadAux,
    handle: u64,
    read_cap: usize,
    sink: &EventSink,
    account: &ResourceAccount,
) -> BufferedSubscribeAction {
    let chunk_cap = read_cap.min(4096);
    let mut buf = [0u8; 4096 + 9];
    buf[0] = STATUS_OK;
    buf[1..9].copy_from_slice(&handle.to_be_bytes());
    let (taken, eof) = aux.take_buffered(&mut buf[9..9 + chunk_cap]);
    if taken == 0 {
        return if eof {
            BufferedSubscribeAction::Eof
        } else {
            BufferedSubscribeAction::Empty
        };
    }
    let frame = &buf[..9 + taken];
    match sink(frame) {
        Ok(()) => BufferedSubscribeAction::Delivered,
        Err(err) if err.is_backpressure() => {
            let Ok(charge) = reserve(account, frame.len()) else {
                return BufferedSubscribeAction::Closed;
            };
            let mut retry = Vec::new();
            if retry.try_reserve_exact(frame.len()).is_err() {
                return BufferedSubscribeAction::Closed;
            }
            retry.extend_from_slice(frame);
            BufferedSubscribeAction::Retry(retry, charge)
        }
        Err(_) => BufferedSubscribeAction::Closed,
    }
}

enum SubscribeReadAction {
    Delivered,
    WouldBlock,
    Retry(Vec<u8>, Reservation),
    Closed,
}

fn try_read_subscribe_frame(
    stream: &tokio::net::TcpStream,
    handle: u64,
    read_cap: usize,
    sink: &EventSink,
    account: &ResourceAccount,
) -> SubscribeReadAction {
    let chunk_cap = read_cap.min(4096);
    let mut buf = [0u8; 4096 + 9];
    buf[0] = STATUS_OK;
    buf[1..9].copy_from_slice(&handle.to_be_bytes());
    match stream.try_read(&mut buf[9..9 + chunk_cap]) {
        Ok(0) => SubscribeReadAction::Closed,
        Ok(count) => {
            let frame = &buf[..9 + count];
            match sink(frame) {
                Ok(()) => SubscribeReadAction::Delivered,
                Err(err) if err.is_backpressure() => {
                    let Ok(charge) = reserve(account, frame.len()) else {
                        return SubscribeReadAction::Closed;
                    };
                    let mut retry = Vec::new();
                    if retry.try_reserve_exact(frame.len()).is_err() {
                        return SubscribeReadAction::Closed;
                    }
                    retry.extend_from_slice(frame);
                    SubscribeReadAction::Retry(retry, charge)
                }
                Err(_) => SubscribeReadAction::Closed,
            }
        }
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => SubscribeReadAction::WouldBlock,
        Err(_) => SubscribeReadAction::Closed,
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
    rt.spawn(run_subscribe_loop(
        sessions_bg,
        conn,
        handle,
        read_cap,
        sink,
    ));
    Ok(response)
}

pub(super) async fn run_subscribe_loop(
    sessions_bg: std::sync::Weak<InboundSessions>,
    conn: Arc<ConnEntry>,
    handle: u64,
    read_cap: usize,
    sink: EventSink,
) {
    let mut close_frame = [0u8; 9];
    close_frame[0] = STATUS_DISCONNECTED;
    close_frame[1..9].copy_from_slice(&handle.to_be_bytes());
    let mut closed_early = false;
    if let Some(aux) = conn.read_aux_if_present() {
        let _read_guard = aux.read_lock.lock().await;
        loop {
            if conn.is_closed() {
                closed_early = true;
                break;
            }
            match try_take_buffered_subscribe_frame(
                &aux,
                handle,
                read_cap,
                &sink,
                conn._charge.account(),
            ) {
                BufferedSubscribeAction::Delivered => continue,
                BufferedSubscribeAction::Retry(frame, _charge) => {
                    if !push_event_with_backpressure(&sink, &frame, Some(&conn)).await {
                        closed_early = true;
                        break;
                    }
                    continue;
                }
                BufferedSubscribeAction::Eof | BufferedSubscribeAction::Closed => {
                    closed_early = true;
                    break;
                }
                BufferedSubscribeAction::Empty => break,
            }
        }
        drop(_read_guard);
        conn.clear_read_aux();
        drop(aux);
    }
    if !closed_early {
        const MAX_SUBSCRIBE_BATCH: usize = 4;
        'subscribe: loop {
            let closed = conn.closed_notify.notified();
            tokio::pin!(closed);
            closed.as_mut().enable();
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
            // Bounded drain per readiness wakeup: absorb small bursts without
            // re-arming epoll/kqueue for each chunk, while yielding back to the
            // scheduler after `MAX_SUBSCRIBE_BATCH` frames for slow-consumer
            // fairness and timely close checks.
            for _ in 0..MAX_SUBSCRIBE_BATCH {
                if conn.is_closed() {
                    break 'subscribe;
                }
                match try_read_subscribe_frame(
                    &conn.stream,
                    handle,
                    read_cap,
                    &sink,
                    conn._charge.account(),
                ) {
                    SubscribeReadAction::Delivered => continue,
                    SubscribeReadAction::WouldBlock => break,
                    SubscribeReadAction::Retry(frame, _charge) => {
                        if !push_event_with_backpressure(&sink, &frame, Some(&conn)).await {
                            break 'subscribe;
                        }
                        break;
                    }
                    SubscribeReadAction::Closed => break 'subscribe,
                }
            }
        }
    }
    if let Some(sessions) = sessions_bg.upgrade() {
        sessions.close_conn(handle);
        drop(sessions);
        drop(conn);
        let _ = push_event_with_backpressure(&sink, &close_frame, None).await;
    }
}
