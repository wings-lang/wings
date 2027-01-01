use super::*;

const FLAG_CLOSE_AFTER_WRITE: u8 = 1 << 0;
const FLAG_EOF_SEEN: u8 = 1 << 1;
const FLAG_IN_PENDING_LIST: u8 = 1 << 2;
const FLAG_MUTE_READ_WHILE_PENDING: u8 = 1 << 3;
const FLAG_REG_READ: u8 = 1 << 4;
const FLAG_REG_WRITE: u8 = 1 << 5;
const FLAG_EVICTED: u8 = 1 << 6;
const FLAG_IN_FLUSH_LIST: u8 = 1 << 7;

#[inline]
fn clock_epoch() -> Instant {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

#[inline]
fn encode_ms(instant: Instant) -> u32 {
    let ms = instant.saturating_duration_since(clock_epoch()).as_millis() as u32;
    let encoded = ms.wrapping_add(1);
    if encoded == 0 { 1 } else { encoded }
}

#[inline]
fn remaining_since_ms(stamp: u32, now_ms: u32, limit: Duration) -> Duration {
    let elapsed_ms = now_ms.wrapping_sub(stamp);
    limit.saturating_sub(Duration::from_millis(u64::from(elapsed_ms)))
}

pub(in crate::cli::serve) struct PendingResponse {
    pub(in crate::cli::serve) request: wings_runtime::IngressRequest,
    pub(in crate::cli::serve) http_close: bool,
    pub(in crate::cli::serve) route: Option<http_route::PendingRoute>,
}

pub(in crate::cli::serve) struct IdleConn {
    pub(in crate::cli::serve) ticket: ActiveConnTicket,
    pub(in crate::cli::serve) stream: TcpStream,
    pub(in crate::cli::serve) last_activity: Instant,
}

pub(in crate::cli::serve) struct ReactorConn {
    ticket: ActiveConnTicket,
    pub(in crate::cli::serve) stream: TcpStream,
    pub(in crate::cli::serve) local_addr: std::cell::OnceCell<Option<SocketAddr>>,
    pub(in crate::cli::serve) account: ResourceAccount,
    _charge: wings_runtime::Reservation,
    pub(in crate::cli::serve) read_buf: Vec<u8>,
    pub(super) read_charge: Option<wings_runtime::Reservation>,
    pub(in crate::cli::serve) write_buf: Vec<u8>,
    pub(super) write_charge: Option<wings_runtime::Reservation>,
    pub(in crate::cli::serve) pending: Option<PendingResponse>,
    pub(in crate::cli::serve) read_pos: u32,
    write_pos: u32,
    max_write_buf: u32,
    /// Monotonic millisecond timestamp (`0` = `None`) of last write progress
    /// (or first queueing). The idle sweep cannot use `last_activity` for
    /// stalled writers — it is only refreshed by successful writes, so a
    /// zero-window reader cannot pin the connection slot forever.
    write_progress_ms: u32,
    /// Monotonic millisecond timestamp (`0` = `None`) when the current
    /// incomplete frame started arriving.
    frame_started_ms: u32,
    flags: u8,
    pub(in crate::cli::serve) last_activity: Instant,
}

const _: () = assert!(std::mem::size_of::<ReactorConn>() <= 416);

impl ReactorConn {
    pub(in crate::cli::serve) fn new(
        idle: IdleConn,
        account: ResourceAccount,
        charge: wings_runtime::Reservation,
    ) -> Self {
        let _ = clock_epoch();
        Self {
            stream: idle.stream,
            local_addr: std::cell::OnceCell::new(),
            account,
            ticket: idle.ticket,
            _charge: charge,
            read_charge: None,
            write_charge: None,
            read_buf: Vec::new(),
            read_pos: 0,
            write_buf: Vec::new(),
            write_pos: 0,
            max_write_buf: MAX_REACTOR_WRITE_BUF_BYTES as u32,
            pending: None,
            write_progress_ms: 0,
            frame_started_ms: 0,
            flags: FLAG_REG_READ,
            last_activity: idle.last_activity,
        }
    }

    #[inline]
    fn flag(&self, bit: u8) -> bool {
        (self.flags & bit) != 0
    }

    #[inline]
    fn set_flag(&mut self, bit: u8, value: bool) {
        if value {
            self.flags |= bit;
        } else {
            self.flags &= !bit;
        }
    }

    #[inline]
    pub(in crate::cli::serve) fn close_after_write(&self) -> bool {
        self.flag(FLAG_CLOSE_AFTER_WRITE)
    }

    #[inline]
    pub(in crate::cli::serve) fn set_close_after_write(&mut self, value: bool) {
        self.set_flag(FLAG_CLOSE_AFTER_WRITE, value);
    }

    #[inline]
    pub(in crate::cli::serve) fn eof_seen(&self) -> bool {
        self.flag(FLAG_EOF_SEEN)
    }

    #[inline]
    pub(in crate::cli::serve) fn set_eof_seen(&mut self, value: bool) {
        self.set_flag(FLAG_EOF_SEEN, value);
    }

    #[inline]
    pub(in crate::cli::serve) fn in_pending_list(&self) -> bool {
        self.flag(FLAG_IN_PENDING_LIST)
    }

    #[inline]
    pub(in crate::cli::serve) fn set_in_pending_list(&mut self, value: bool) {
        self.set_flag(FLAG_IN_PENDING_LIST, value);
    }

    #[inline]
    pub(in crate::cli::serve) fn mute_read_while_pending(&self) -> bool {
        self.flag(FLAG_MUTE_READ_WHILE_PENDING)
    }

    #[inline]
    pub(in crate::cli::serve) fn set_mute_read_while_pending(&mut self, value: bool) {
        self.set_flag(FLAG_MUTE_READ_WHILE_PENDING, value);
    }

    #[inline]
    pub(in crate::cli::serve) fn evicted(&self) -> bool {
        self.flag(FLAG_EVICTED)
    }

    #[inline]
    pub(in crate::cli::serve) fn set_evicted(&mut self, value: bool) {
        self.set_flag(FLAG_EVICTED, value);
    }

    #[inline]
    pub(in crate::cli::serve) fn in_flush_list(&self) -> bool {
        self.flag(FLAG_IN_FLUSH_LIST)
    }

    #[inline]
    pub(in crate::cli::serve) fn set_in_flush_list(&mut self, value: bool) {
        self.set_flag(FLAG_IN_FLUSH_LIST, value);
    }

    #[cfg(test)]
    #[inline]
    pub(in crate::cli::serve) fn has_write_progress(&self) -> bool {
        self.write_progress_ms != 0
    }

    #[inline]
    pub(in crate::cli::serve) fn set_write_progress_at(&mut self, at: Option<Instant>) {
        self.write_progress_ms = at.map_or(0, encode_ms);
    }

    #[inline]
    pub(in crate::cli::serve) fn has_frame_started(&self) -> bool {
        self.frame_started_ms != 0
    }

    #[inline]
    pub(in crate::cli::serve) fn set_frame_started_at(&mut self, at: Option<Instant>) {
        self.frame_started_ms = at.map_or(0, encode_ms);
    }

    pub(in crate::cli::serve) fn can_park(&self) -> bool {
        self.pending.is_none()
            && !self.in_pending_list()
            && !self.in_flush_list()
            && !self.has_unconsumed_read()
            && !self.has_frame_started()
            && !self.has_write_pending()
            && !self.close_after_write()
            && !self.eof_seen()
            && self.flag(FLAG_REG_READ)
            && !self.flag(FLAG_REG_WRITE)
    }

    pub(in crate::cli::serve) fn exchange_idle(&mut self, idle: &mut IdleConn) {
        debug_assert!(self.can_park());
        std::mem::swap(&mut self.stream, &mut idle.stream);
        std::mem::swap(&mut self.ticket, &mut idle.ticket);
        std::mem::swap(&mut self.last_activity, &mut idle.last_activity);
        self.local_addr.take();
        self.read_buf.clear();
        self.read_pos = 0;
        self.write_buf.clear();
        self.write_pos = 0;
        self.write_progress_ms = 0;
        self.frame_started_ms = 0;
        self.set_mute_read_while_pending(false);
        self.set_evicted(false);
    }

    pub(in crate::cli::serve) fn into_idle(self) -> IdleConn {
        IdleConn {
            stream: self.stream,
            ticket: self.ticket,
            last_activity: self.last_activity,
        }
    }

    #[inline]
    pub(in crate::cli::serve) fn set_max_write_buf(&mut self, bytes: usize) {
        self.max_write_buf = bytes.max(MAX_REACTOR_WRITE_BUF_BYTES) as u32;
    }

    #[inline]
    pub(in crate::cli::serve) fn max_write_buf(&self) -> usize {
        self.max_write_buf as usize
    }

    #[inline]
    pub(in crate::cli::serve) fn raw_fd(&self) -> std::os::fd::RawFd {
        self.stream.as_raw_fd()
    }

    #[inline]
    pub(in crate::cli::serve) fn read_offset(&self) -> usize {
        self.read_pos as usize
    }

    #[inline]
    pub(in crate::cli::serve) fn unconsumed_len(&self) -> usize {
        self.read_buf.len().saturating_sub(self.read_pos as usize)
    }

    #[inline]
    pub(in crate::cli::serve) fn has_unconsumed_read(&self) -> bool {
        (self.read_pos as usize) < self.read_buf.len()
    }

    #[inline]
    pub(in crate::cli::serve) fn advance_read(&mut self, n: usize, now: Instant) {
        let next = (self.read_pos as usize)
            .saturating_add(n)
            .min(self.read_buf.len());
        self.read_pos = next as u32;
        if next == self.read_buf.len() {
            self.read_buf.clear();
            self.read_pos = 0;
            self.frame_started_ms = 0;
        } else {
            self.frame_started_ms = encode_ms(now);
        }
    }

    #[inline]
    pub(in crate::cli::serve) fn compact_read_buf(&mut self) {
        let pos = self.read_pos as usize;
        if pos == self.read_buf.len() {
            self.read_buf.clear();
            self.read_pos = 0;
            if self.read_buf.capacity() > REACTOR_BUFFER_SHRINK_THRESHOLD {
                self.read_buf.shrink_to(REACTOR_BUFFER_SHRINK_THRESHOLD);
                if let Some(charge) = &mut self.read_charge {
                    let _ = charge.resize_bytes(self.read_buf.capacity() as u64);
                }
            }
        } else if pos >= REACTOR_READ_CHUNK {
            let rem = self.read_buf.len() - pos;
            self.read_buf.copy_within(pos.., 0);
            self.read_buf.truncate(rem);
            self.read_pos = 0;
        }
    }

    #[inline]
    pub(in crate::cli::serve) fn has_write_pending(&self) -> bool {
        (self.write_pos as usize) < self.write_buf.len()
    }

    #[inline]
    pub(in crate::cli::serve) fn pending_write_len(&self) -> usize {
        self.write_buf.len().saturating_sub(self.write_pos as usize)
    }

    #[inline]
    fn desired_interest(&self) -> (bool, bool) {
        let want_write = self.has_write_pending();
        let want_read = !self.close_after_write()
            && !want_write
            && !self.eof_seen()
            && (self.pending.is_none() || !self.mute_read_while_pending());
        (want_read, want_write)
    }

    #[inline]
    pub(in crate::cli::serve) fn needs_poller_sync(&self) -> bool {
        let (want_read, want_write) = self.desired_interest();
        self.flag(FLAG_REG_READ) != want_read || self.flag(FLAG_REG_WRITE) != want_write
    }

    pub(in crate::cli::serve) fn sync_poller(&mut self, token: usize, poller: &mut ReactorPoller) {
        let (want_read, want_write) = self.desired_interest();
        let cur_read = self.flag(FLAG_REG_READ);
        let cur_write = self.flag(FLAG_REG_WRITE);
        if cur_read != want_read || cur_write != want_write {
            poller.update_conn(
                self.stream.as_raw_fd(),
                token,
                cur_read,
                cur_write,
                want_read,
                want_write,
            );
            self.set_flag(FLAG_REG_READ, want_read);
            self.set_flag(FLAG_REG_WRITE, want_write);
        }
    }

    /// Writes as much of the queued output as the kernel accepts. Returns
    /// false when the connection must close: hard I/O error, zero-progress
    /// EOF, or a write buffer that already exceeds the hard cap.
    pub(in crate::cli::serve) fn flush_write(&mut self, now: Instant) -> bool {
        if self.write_buf.len() - (self.write_pos as usize) > self.max_write_buf() {
            return false;
        }
        let mut now_ms = 0u32;
        if self.write_pos == 0
            && (self.write_pos as usize) < self.write_buf.len()
            && self.write_progress_ms == 0
        {
            now_ms = encode_ms(now);
            self.write_progress_ms = now_ms;
        }
        while (self.write_pos as usize) < self.write_buf.len() {
            match self
                .stream
                .write(&self.write_buf[self.write_pos as usize..])
            {
                Ok(0) => return false,
                Ok(n) => {
                    self.write_pos += n as u32;
                    self.last_activity = now;
                    if now_ms == 0 {
                        now_ms = encode_ms(now);
                    }
                    self.write_progress_ms = now_ms;
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => return true,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        self.write_buf.clear();
        self.write_pos = 0;
        self.write_progress_ms = 0;
        if self.write_buf.capacity() > REACTOR_BUFFER_SHRINK_THRESHOLD {
            self.write_buf.shrink_to(REACTOR_BUFFER_SHRINK_THRESHOLD);
            if let Some(charge) = &mut self.write_charge {
                let _ = charge.resize_bytes(self.write_buf.capacity() as u64);
            }
        }
        !self.close_after_write()
    }

    pub(in crate::cli::serve) fn check_timeout(
        &mut self,
        now: Instant,
        idle_timeout: Duration,
    ) -> Duration {
        let mut remaining = SOCKET_IO_TIMEOUT.min(idle_timeout);
        let now_ms = if self.write_progress_ms != 0 || self.frame_started_ms != 0 {
            encode_ms(now)
        } else {
            0
        };
        if self.write_progress_ms != 0 {
            remaining = remaining.min(remaining_since_ms(
                self.write_progress_ms,
                now_ms,
                SOCKET_IO_TIMEOUT,
            ));
        }
        if self.pending.is_none() {
            if self.frame_started_ms != 0 {
                remaining = remaining.min(remaining_since_ms(
                    self.frame_started_ms,
                    now_ms,
                    SOCKET_IO_TIMEOUT,
                ));
            } else if !self.has_write_pending() {
                let idle = now.saturating_duration_since(self.last_activity);
                remaining = remaining.min(idle_timeout.saturating_sub(idle));
                if idle >= SOCKET_IO_TIMEOUT && !self.has_unconsumed_read() {
                    self.read_buf = Vec::new();
                    self.read_pos = 0;
                    self.read_charge = None;
                    self.write_buf = Vec::new();
                    self.write_pos = 0;
                    self.write_charge = None;
                }
            }
        }
        remaining
    }

    pub(in crate::cli::serve) fn queue_rpc_error(
        &mut self,
        protocol: ServeProtocol,
        err: &RpcError,
        close: bool,
        scratch: &mut Vec<u8>,
        now: Instant,
    ) {
        scratch.clear();
        err.write_json(scratch);
        scratch.push(b'\n');
        match protocol.http {
            false => {
                self.queue_bytes(&[], scratch);
                if close {
                    self.set_close_after_write(true);
                }
            }
            true => {
                let (code, text) = err.http_status();
                self.queue_http_json(code, text, scratch, close, now);
            }
        }
    }
}
