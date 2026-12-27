use super::ops::{parse_handle_arg, status_with_handle};
use super::*;

#[derive(Default)]
pub(super) struct ReadState {
    pub(super) buf: std::collections::VecDeque<u8>,
    pub(super) _charge: Option<Reservation>,
    pub(super) peer_eof: bool,
}

impl ReadState {
    pub(super) fn remaining_space(&self) -> usize {
        READ_BUFFER_LIMIT.saturating_sub(self.buf.len())
    }

    pub(super) fn reserve_space(
        &mut self,
        account: &ResourceAccount,
        additional: usize,
    ) -> Result<(), HostcallError> {
        let needed = self.buf.len().saturating_add(additional);
        if needed > self.buf.capacity() {
            let before_cap = self.buf.capacity();
            let mut extra = reserve(account, needed - before_cap)?;
            self.buf
                .try_reserve_exact(additional)
                .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
            let after_cap = self.buf.capacity();
            let overrun = after_cap.saturating_sub(before_cap + (needed - before_cap));
            if overrun > 0 {
                extra.merge(reserve(account, overrun)?);
            }
            match &mut self._charge {
                Some(charge) => charge.merge(extra),
                None => self._charge = Some(extra),
            }
        }
        Ok(())
    }

    pub(super) fn pop_into(&mut self, dst: &mut [u8]) -> usize {
        let take = dst.len().min(self.buf.len());
        if take == 0 {
            return 0;
        }
        let (front, back) = self.buf.as_slices();
        let first = take.min(front.len());
        dst[..first].copy_from_slice(&front[..first]);
        if first < take {
            dst[first..take].copy_from_slice(&back[..take - first]);
        }
        self.buf.drain(..take);
        if self.buf.is_empty() {
            self.release_buffer();
        }
        take
    }

    pub(super) fn release_buffer(&mut self) {
        self.buf = std::collections::VecDeque::new();
        self._charge = None;
    }
}

impl ConnEntry {
    pub(super) fn mark_peer_eof(&self) {
        let mut state = self
            .read_state
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if !state.peer_eof {
            state.peer_eof = true;
            if state.buf.is_empty() {
                state.release_buffer();
            }
            drop(state);
            self.peer_eof_notify.notify_waiters();
        }
    }

    pub(super) fn take_buffered(&self, dst: &mut [u8]) -> (usize, bool) {
        let mut state = self
            .read_state
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let taken = state.pop_into(dst);
        let eof = taken == 0 && state.peer_eof;
        drop(state);
        if taken > 0 {
            self.read_space_notify.notify_waiters();
        }
        (taken, eof)
    }
}

pub(super) async fn op_read(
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
        let closed = conn.closed_notify.notified();
        let read_data = conn.read_data_notify.notified();
        let peer_eof = conn.peer_eof_notify.notified();
        tokio::pin!(closed);
        tokio::pin!(read_data);
        tokio::pin!(peer_eof);
        closed.as_mut().enable();
        read_data.as_mut().enable();
        peer_eof.as_mut().enable();
        if conn.is_closed() {
            drop(buf);
            drop(buf_charge);
            return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
        }
        let (taken, eof) = conn.take_buffered(&mut buf[9..]);
        if taken > 0 {
            buf.truncate(9 + taken);
            return HostcallResponse::from_reserved_vec(limit, buf, buf_charge);
        }
        if eof {
            conn.mark_closed();
            drop(buf);
            drop(buf_charge);
            return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
        }
        let _read_guard = tokio::select! {
            biased;
            _ = closed.as_mut() => {
                drop(buf);
                drop(buf_charge);
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            _ = read_data.as_mut() => continue,
            _ = peer_eof.as_mut() => continue,
            guard = conn.read_lock.lock() => guard,
        };
        loop {
            if conn.is_closed() {
                drop(buf);
                drop(buf_charge);
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            let (taken, eof) = conn.take_buffered(&mut buf[9..]);
            if taken > 0 {
                buf.truncate(9 + taken);
                return HostcallResponse::from_reserved_vec(limit, buf, buf_charge);
            }
            if eof {
                conn.mark_closed();
                drop(buf);
                drop(buf_charge);
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            let closed = conn.closed_notify.notified();
            tokio::pin!(closed);
            closed.as_mut().enable();
            if conn.is_closed() {
                drop(buf);
                drop(buf_charge);
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            tokio::select! {
                biased;
                _ = closed => {
                    drop(buf);
                    drop(buf_charge);
                    return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                }
                ready = conn.stream.readable() => {
                    if ready.is_err() {
                        conn.mark_peer_eof();
                        conn.mark_closed();
                        drop(buf);
                        drop(buf_charge);
                        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                    }
                }
            }
            match conn.stream.try_read(&mut buf[9..]) {
                Ok(0) => {
                    conn.mark_peer_eof();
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
                    conn.mark_peer_eof();
                    conn.mark_closed();
                    drop(buf);
                    drop(buf_charge);
                    return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                }
            }
        }
    }
}

pub(super) async fn op_wait_close(
    sessions: &Arc<InboundSessions>,
    account: &ResourceAccount,
    payload: &[u8],
    limit: usize,
) -> Result<HostcallResponse, HostcallError> {
    let handle = parse_handle_arg(payload)?;
    let Some(conn) = sessions.get_conn(handle) else {
        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
    };
    let mut scratch = [0u8; 4096];
    loop {
        let closed = conn.closed_notify.notified();
        let peer_eof = conn.peer_eof_notify.notified();
        let read_space = conn.read_space_notify.notified();
        tokio::pin!(closed);
        tokio::pin!(peer_eof);
        tokio::pin!(read_space);
        closed.as_mut().enable();
        peer_eof.as_mut().enable();
        read_space.as_mut().enable();
        if conn.is_closed() {
            return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
        }
        let space = {
            let state = conn
                .read_state
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if state.peer_eof {
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            state.remaining_space()
        };
        if space == 0 {
            tokio::select! {
                biased;
                _ = closed => return status_with_handle(account, limit, STATUS_DISCONNECTED, handle),
                _ = peer_eof => return status_with_handle(account, limit, STATUS_DISCONNECTED, handle),
                _ = read_space => continue,
            }
        }
        let _read_guard = tokio::select! {
            biased;
            _ = closed.as_mut() => {
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            _ = peer_eof.as_mut() => {
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            guard = conn.read_lock.lock() => guard,
        };
        loop {
            let closed = conn.closed_notify.notified();
            tokio::pin!(closed);
            closed.as_mut().enable();
            if conn.is_closed() {
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            let space = {
                let state = conn
                    .read_state
                    .lock()
                    .unwrap_or_else(|err| err.into_inner());
                if state.peer_eof {
                    return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                }
                state.remaining_space()
            };
            if space == 0 {
                break;
            }
            tokio::select! {
                biased;
                _ = closed => {
                    return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                }
                ready = conn.stream.readable() => {
                    if ready.is_err() {
                        conn.mark_peer_eof();
                        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                    }
                }
            }
            loop {
                let chunk_cap = {
                    let mut state = conn
                        .read_state
                        .lock()
                        .unwrap_or_else(|err| err.into_inner());
                    if state.peer_eof {
                        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                    }
                    let cap = state.remaining_space().min(scratch.len());
                    if cap == 0 {
                        0
                    } else {
                        state.reserve_space(account, cap)?;
                        cap
                    }
                };
                if chunk_cap == 0 {
                    break;
                }
                match conn.stream.try_read(&mut scratch[..chunk_cap]) {
                    Ok(0) => {
                        conn.mark_peer_eof();
                        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                    }
                    Ok(n) => {
                        let mut state = conn
                            .read_state
                            .lock()
                            .unwrap_or_else(|err| err.into_inner());
                        state.buf.extend(&scratch[..n]);
                        drop(state);
                        conn.read_data_notify.notify_waiters();
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        let mut state = conn
                            .read_state
                            .lock()
                            .unwrap_or_else(|err| err.into_inner());
                        if state.buf.is_empty() {
                            state.release_buffer();
                        }
                        break;
                    }
                    Err(_) => {
                        conn.mark_peer_eof();
                        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                    }
                }
            }
        }
    }
}
