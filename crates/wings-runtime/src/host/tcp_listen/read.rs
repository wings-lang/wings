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

impl ReadAux {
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

    pub(super) fn take_buffered_into_vec(&self, dst: &mut Vec<u8>, max: usize) -> (usize, bool) {
        let mut state = self
            .read_state
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let take = max.min(state.buf.len());
        if take > 0 {
            let (front, back) = state.buf.as_slices();
            let first = take.min(front.len());
            dst.extend_from_slice(&front[..first]);
            if first < take {
                dst.extend_from_slice(&back[..take - first]);
            }
            state.buf.drain(..take);
            if state.buf.is_empty() {
                state.release_buffer();
            }
        }
        let eof = take == 0 && state.peer_eof;
        drop(state);
        if take > 0 {
            self.read_space_notify.notify_waiters();
        }
        (take, eof)
    }
}

/// Reads directly from a non-blocking TCP socket into `buf`'s uninitialized
/// capacity without zero-initializing the unread tail.
fn read_socket_uninit(
    stream: &tokio::net::TcpStream,
    buf: &mut tokio::io::ReadBuf<'_>,
) -> io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let spare = buf.initialize_unfilled_to(0);
        let _ = spare;
        // SAFETY: We only write initialized bytes from `recv` into `unfilled` and never de-initialize it.
        let unfilled = unsafe { buf.unfilled_mut() };
        // SAFETY: `stream` is a live non-blocking socket and `unfilled` is writable for `unfilled.len()` bytes.
        let rc = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                unfilled.as_mut_ptr().cast(),
                unfilled.len(),
                0,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = rc as usize;
        // SAFETY: `recv` initialized the first `n <= unfilled.len()` bytes of `unfilled`.
        unsafe {
            buf.assume_init(n);
        }
        buf.advance(n);
        Ok(n)
    }
    #[cfg(not(unix))]
    {
        let slice = buf.initialize_unfilled();
        let n = stream.try_read(slice)?;
        buf.advance(n);
        Ok(n)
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
    // Initialize only the 9-byte header up front; leave the remaining
    // `read_cap` spare bytes unzeroed and fill directly via `ReadBuf` /
    // `take_buffered_into_vec` so short reads do not zero up to 16 KiB.
    buf.push(STATUS_OK);
    buf.extend_from_slice(&handle.to_be_bytes());
    let aux = conn.get_or_init_read_aux();
    loop {
        let closed = conn.closed_notify.notified();
        let read_data = aux.read_data_notify.notified();
        let peer_eof = aux.peer_eof_notify.notified();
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
        let (taken, eof) = aux.take_buffered_into_vec(&mut buf, read_cap);
        if taken > 0 {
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
            guard = aux.read_lock.lock() => guard,
        };
        loop {
            if conn.is_closed() {
                drop(buf);
                drop(buf_charge);
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            let (taken, eof) = aux.take_buffered_into_vec(&mut buf, read_cap);
            if taken > 0 {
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
                        aux.mark_peer_eof();
                        conn.mark_closed();
                        drop(buf);
                        drop(buf_charge);
                        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                    }
                }
            }
            // Read directly into `buf`'s reserved spare capacity without
            // zeroing the unread tail, exposing only bytes written by the OS.
            let read_res = conn.stream.try_io(tokio::io::Interest::READABLE, || {
                let spare = &mut buf.spare_capacity_mut()[..read_cap];
                let mut read_buf = tokio::io::ReadBuf::uninit(spare);
                let n = read_socket_uninit(&conn.stream, &mut read_buf)?;
                // Safety: `read_socket_uninit` initialized `n` bytes at
                // `buf.len()..buf.len() + n` (<= `read_cap <= spare.len()`).
                unsafe {
                    buf.set_len(9 + n);
                }
                Ok(n)
            });
            match read_res {
                Ok(0) => {
                    aux.mark_peer_eof();
                    conn.mark_closed();
                    drop(buf);
                    drop(buf_charge);
                    return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                }
                Ok(_) => {
                    return HostcallResponse::from_reserved_vec(limit, buf, buf_charge);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                Err(_) => {
                    aux.mark_peer_eof();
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
    let aux = conn.get_or_init_read_aux();
    let mut scratch = [0u8; 4096];
    loop {
        let closed = conn.closed_notify.notified();
        let peer_eof = aux.peer_eof_notify.notified();
        let read_space = aux.read_space_notify.notified();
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
            let state = aux.read_state.lock().unwrap_or_else(|err| err.into_inner());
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
            guard = aux.read_lock.lock() => guard,
        };
        loop {
            let closed = conn.closed_notify.notified();
            tokio::pin!(closed);
            closed.as_mut().enable();
            if conn.is_closed() {
                return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
            }
            let space = {
                let state = aux.read_state.lock().unwrap_or_else(|err| err.into_inner());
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
                        aux.mark_peer_eof();
                        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                    }
                }
            }
            loop {
                let chunk_cap = {
                    let mut state = aux.read_state.lock().unwrap_or_else(|err| err.into_inner());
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
                        aux.mark_peer_eof();
                        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                    }
                    Ok(n) => {
                        let mut state =
                            aux.read_state.lock().unwrap_or_else(|err| err.into_inner());
                        state.buf.extend(&scratch[..n]);
                        drop(state);
                        aux.read_data_notify.notify_waiters();
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        let mut state =
                            aux.read_state.lock().unwrap_or_else(|err| err.into_inner());
                        if state.buf.is_empty() {
                            state.release_buffer();
                        }
                        break;
                    }
                    Err(_) => {
                        aux.mark_peer_eof();
                        return status_with_handle(account, limit, STATUS_DISCONNECTED, handle);
                    }
                }
            }
        }
    }
}
