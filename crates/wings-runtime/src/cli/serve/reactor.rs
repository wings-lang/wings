use std::sync::Arc;

use super::json_arena::JsonScratch;
use super::poller::{
    PollerEvent, ReactorPoller, TOKEN_LISTENER, TOKEN_REPLY_WAKE, TOKEN_SIGNAL_WAKE,
};
use super::reactor_frames::{drain_buffered_frames, handle_readable};
use super::reactor_pool::reply_wait_timeout;
use super::reactor_pool::{
    ActiveConnTicket, Connections, HandoffQueue, ReplyWakePipe, accept_connections,
};
use super::slab::{ChargedVec, ConnSlab};
use super::*;
mod buffer;
mod pending;
use pending::{PendingTracker, poll_pending_requests};

pub(super) const REACTOR_READ_CHUNK: usize = 4096;
pub(super) const REACTOR_BUFFER_SHRINK_THRESHOLD: usize = 8192;
/// Hard cap on one connection's queued-but-unwritten bytes: replies have no
/// inherent size limit, so without it a single huge reply (or a stalled
/// reader absorbing many) grows `write_buf` unboundedly inside the 2 MiB
/// connection quota's blind spot.
pub(super) const MAX_REACTOR_WRITE_BUF_BYTES: usize = 1 << 20;

#[derive(Default)]
pub(super) struct ReactorBuffers {
    pub(super) post_head: Option<http::PostHead>,
    pub(super) json: JsonScratch,
    pub(super) byte_args: Vec<u8>,
    pub(super) out: Vec<u8>,
}

impl ReactorBuffers {
    #[inline]
    fn shrink_if_oversized(&mut self) {
        if self.byte_args.capacity() > REACTOR_BUFFER_SHRINK_THRESHOLD {
            self.byte_args.clear();
            self.byte_args.shrink_to(REACTOR_BUFFER_SHRINK_THRESHOLD);
        }
        if self.out.capacity() > REACTOR_BUFFER_SHRINK_THRESHOLD {
            self.out.clear();
            self.out.shrink_to(REACTOR_BUFFER_SHRINK_THRESHOLD);
        }
    }
}

pub(super) struct PendingResponse {
    pub(super) request: wings_runtime::IngressRequest,
    pub(super) http_close: bool,
    pub(super) route: Option<http_route::PendingRoute>,
}

pub(super) struct IdleConn {
    pub(super) ticket: ActiveConnTicket,
    pub(super) stream: TcpStream,
    pub(super) last_activity: Instant,
}

pub(super) struct ReactorConn {
    ticket: ActiveConnTicket,
    pub(super) stream: TcpStream,
    pub(super) local_addr: std::cell::OnceCell<Option<SocketAddr>>,
    pub(super) account: ResourceAccount,
    _charge: wings_runtime::Reservation,
    pub(super) read_buf: Vec<u8>,
    read_charge: Option<wings_runtime::Reservation>,
    pub(super) read_pos: usize,
    pub(super) write_buf: Vec<u8>,
    write_charge: Option<wings_runtime::Reservation>,
    write_pos: usize,
    pub(super) pending: Option<PendingResponse>,
    pub(super) close_after_write: bool,
    pub(super) eof_seen: bool,
    /// Last time queued output made write progress (or was first queued);
    /// `None` while nothing is pending. The idle sweep cannot use
    /// `last_activity` for stalled writers — it is only refreshed by
    /// successful writes, so a zero-window reader would pin the connection
    /// slot forever. Any progress resets this deadline, so slow readers
    /// survive and only permanently stuck connections are reclaimed.
    pub(super) write_progress_at: Option<Instant>,
    pub(super) frame_started_at: Option<Instant>,
    in_pending_list: bool,
    mute_read_while_pending: bool,
    reg_read: bool,
    reg_write: bool,
    pub(super) evicted: bool,
    pub(super) last_activity: Instant,
}

impl ReactorConn {
    pub(super) fn new(
        idle: IdleConn,
        account: ResourceAccount,
        charge: wings_runtime::Reservation,
    ) -> Self {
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
            pending: None,
            close_after_write: false,
            eof_seen: false,
            write_progress_at: None,
            frame_started_at: None,
            in_pending_list: false,
            mute_read_while_pending: false,
            reg_read: true,
            reg_write: false,
            evicted: false,
            last_activity: idle.last_activity,
        }
    }

    pub(super) fn can_park(&self) -> bool {
        self.pending.is_none()
            && !self.in_pending_list
            && !self.has_unconsumed_read()
            && self.frame_started_at.is_none()
            && !self.has_write_pending()
            && !self.close_after_write
            && !self.eof_seen
            && self.reg_read
            && !self.reg_write
    }

    pub(super) fn exchange_idle(&mut self, idle: &mut IdleConn) {
        debug_assert!(self.can_park());
        std::mem::swap(&mut self.stream, &mut idle.stream);
        std::mem::swap(&mut self.ticket, &mut idle.ticket);
        std::mem::swap(&mut self.last_activity, &mut idle.last_activity);
        self.local_addr.take();
        self.read_buf.clear();
        self.read_pos = 0;
        self.write_buf.clear();
        self.write_pos = 0;
        self.write_progress_at = None;
        self.mute_read_while_pending = false;
        self.evicted = false;
    }

    pub(super) fn into_idle(self) -> IdleConn {
        IdleConn {
            stream: self.stream,
            ticket: self.ticket,
            last_activity: self.last_activity,
        }
    }

    #[inline]
    pub(super) fn raw_fd(&self) -> std::os::fd::RawFd {
        self.stream.as_raw_fd()
    }

    #[inline]
    pub(super) fn unconsumed_len(&self) -> usize {
        self.read_buf.len().saturating_sub(self.read_pos)
    }

    #[inline]
    pub(super) fn has_unconsumed_read(&self) -> bool {
        self.read_pos < self.read_buf.len()
    }

    #[inline]
    pub(super) fn advance_read(&mut self, n: usize) {
        self.read_pos = (self.read_pos + n).min(self.read_buf.len());
        if self.read_pos == self.read_buf.len() {
            self.read_buf.clear();
            self.read_pos = 0;
            self.frame_started_at = None;
        } else {
            self.frame_started_at = Some(Instant::now());
        }
    }

    #[inline]
    pub(super) fn compact_read_buf(&mut self) {
        if self.read_pos == self.read_buf.len() {
            self.read_buf.clear();
            self.read_pos = 0;
            if self.read_buf.capacity() > REACTOR_BUFFER_SHRINK_THRESHOLD {
                self.read_buf.shrink_to(REACTOR_BUFFER_SHRINK_THRESHOLD);
                if let Some(charge) = &mut self.read_charge {
                    let _ = charge.resize_bytes(self.read_buf.capacity() as u64);
                }
            }
        } else if self.read_pos >= REACTOR_READ_CHUNK {
            let rem = self.read_buf.len() - self.read_pos;
            self.read_buf.copy_within(self.read_pos.., 0);
            self.read_buf.truncate(rem);
            self.read_pos = 0;
        }
    }

    #[inline]
    pub(super) fn has_write_pending(&self) -> bool {
        self.write_pos < self.write_buf.len()
    }

    #[inline]
    fn desired_interest(&self) -> (bool, bool) {
        let want_write = self.has_write_pending();
        let want_read = !self.close_after_write
            && !want_write
            && !self.eof_seen
            && (self.pending.is_none() || !self.mute_read_while_pending);
        (want_read, want_write)
    }

    fn sync_poller(&mut self, token: usize, poller: &mut ReactorPoller) {
        let (want_read, want_write) = self.desired_interest();
        if self.reg_read != want_read || self.reg_write != want_write {
            poller.update_conn(
                self.stream.as_raw_fd(),
                token,
                self.reg_read,
                self.reg_write,
                want_read,
                want_write,
            );
            self.reg_read = want_read;
            self.reg_write = want_write;
        }
    }

    /// Writes as much of the queued output as the kernel accepts. Returns
    /// false when the connection must close: hard I/O error, zero-progress
    /// EOF, or a write buffer that already exceeds the hard cap.
    pub(super) fn flush_write(&mut self) -> bool {
        if self.write_buf.len() - self.write_pos > MAX_REACTOR_WRITE_BUF_BYTES {
            return false;
        }
        if self.write_pos == 0 && self.write_pos < self.write_buf.len() {
            self.write_progress_at.get_or_insert_with(Instant::now);
        }
        while self.write_pos < self.write_buf.len() {
            match self.stream.write(&self.write_buf[self.write_pos..]) {
                Ok(0) => return false,
                Ok(n) => {
                    self.write_pos += n;
                    self.last_activity = Instant::now();
                    self.write_progress_at = Some(self.last_activity);
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => return true,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        self.write_buf.clear();
        self.write_pos = 0;
        self.write_progress_at = None;
        if self.write_buf.capacity() > REACTOR_BUFFER_SHRINK_THRESHOLD {
            self.write_buf.shrink_to(REACTOR_BUFFER_SHRINK_THRESHOLD);
            if let Some(charge) = &mut self.write_charge {
                let _ = charge.resize_bytes(self.write_buf.capacity() as u64);
            }
        }
        !self.close_after_write
    }

    pub(super) fn check_timeout(&mut self, now: Instant, idle_timeout: Duration) -> Duration {
        let mut remaining = SOCKET_IO_TIMEOUT.min(idle_timeout);
        if let Some(since) = self.write_progress_at {
            remaining = remaining.min((since + SOCKET_IO_TIMEOUT).saturating_duration_since(now));
        }
        if self.pending.is_none() {
            if let Some(start) = self.frame_started_at {
                remaining =
                    remaining.min((start + SOCKET_IO_TIMEOUT).saturating_duration_since(now));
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

    pub(super) fn queue_http_json(&mut self, status: u16, text: &str, body: &[u8], close: bool) {
        const HEADER_BYTES: usize = 192;
        let mut header = [0u8; HEADER_BYTES];
        let mut remaining = &mut header[..];
        if http::write_http_head(&mut remaining, status, text, body.len(), close).is_err() {
            self.close_after_write = true;
            return;
        }
        let used = HEADER_BYTES - remaining.len();
        self.queue_bytes(&header[..used], body);
        self.close_after_write |= close;
    }

    pub(super) fn queue_rpc_error(
        &mut self,
        protocol: ServeProtocol,
        err: &RpcError,
        close: bool,
        scratch: &mut Vec<u8>,
    ) {
        scratch.clear();
        let message = err.message();
        if let RpcError::RoutePressure(stage, _) = err {
            #[derive(serde::Serialize)]
            struct RouteError<'msg> {
                error: &'msg str,
                stage: &'static str,
            }
            let response = RouteError {
                error: &message,
                stage,
            };
            let _ = serde_json::to_writer(&mut *scratch, &response);
        } else {
            let _ = serde_json::to_writer(&mut *scratch, &ErrorResponse { error: &message });
        }
        scratch.push(b'\n');
        match protocol.http {
            false => {
                self.queue_bytes(&[], scratch);
                self.close_after_write |= close;
            }
            true => {
                let (code, text) = err.http_status();
                self.queue_http_json(code, text, scratch, close);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_reactor_shard(
    shard: u8,
    protocol: ServeProtocol,
    listener: Option<&TcpListener>,
    admin_addr: Option<SocketAddr>,
    handoff_rx: Option<&HandoffQueue>,
    handoff_tx: &[Arc<HandoffQueue>],
    connections: &Connections,
    stop_flag: &AtomicBool,
    shard_stop: &AtomicBool,
    wake_fd: Option<libc::c_int>,
    app_tenant: &ResourceAccount,
    entry: Option<ShardEntry<'_>>,
    mut supervisor: Option<&mut SchedulerSupervisor>,
    handle: &SchedulerHandle,
    max_steps: u64,
    adapter: &cli::Adapter,
    reply_wake: Option<&ReplyWakePipe<'_>>,
    mut local: Option<&mut wings_runtime::LocalWorker>,
    ready: Option<std::sync::mpsc::Sender<()>>,
) -> Result<(), String> {
    let handle = &handle.for_reactor_shard(shard)?;
    let mut poller = ReactorPoller::new()?;
    if let Some(l) = listener {
        poller.register_fixed(l.as_raw_fd(), TOKEN_LISTENER);
    }
    if let Some(pipe) = reply_wake {
        poller.register_fixed(pipe.read_fd, TOKEN_REPLY_WAKE);
    }
    if let Some(fd) = wake_fd.filter(|&fd| fd >= 0) {
        poller.register_fixed(fd, TOKEN_SIGNAL_WAKE);
    }

    let mut slab = ConnSlab::new(&connections.storage, connections.limits);
    let mut pending_tracker = PendingTracker::default();
    let mut events: Vec<PollerEvent> = Vec::with_capacity(128);
    let mut bufs = ReactorBuffers::default();
    let mut read_tmp = [0u8; REACTOR_READ_CHUNK];
    let mut handoff_batch = ChargedVec::default();
    let mut rr_cursor: usize = 0;
    let mut wake_ready = false;

    if let Some(ready) = ready {
        ready.send(()).map_err(|_| "reactor startup cancelled")?;
    } else if let Some(listener) = listener.filter(|_| entry.is_some()) {
        let address = listener.local_addr().map_err(|error| error.to_string())?;
        announce_listening(protocol.scheme(), address, admin_addr)?;
    }

    loop {
        if let Some(worker) = local.as_deref_mut() {
            worker.drive()?;
        }
        if let Some(pipe) = reply_wake {
            pipe.begin_poll(wake_ready);
        }
        if stop_flag.load(Ordering::Acquire)
            || shard_stop.load(Ordering::Acquire)
            || handle.is_draining()
        {
            break;
        }
        if let (Some(entry), Some(supervisor)) = (entry, supervisor.as_deref_mut()) {
            entry.refresh(supervisor);
        }
        if let Some(rx) = handoff_rx {
            rx.drain_into(&mut handoff_batch);
            for conn in handoff_batch.items.drain(..) {
                slab.register(conn, &mut poller, protocol);
            }
        }
        poll_pending_requests(
            protocol,
            adapter,
            entry,
            handle,
            &connections.storage,
            max_steps,
            false,
            reply_wake.is_some(),
            &mut slab,
            &mut pending_tracker,
            &mut poller,
            &mut bufs,
        );
        bufs.shrink_if_oversized();

        let until_tick = slab.expire(Instant::now(), &mut poller);
        let wait_timeout = reply_wait_timeout(
            handle,
            reply_wake.is_some(),
            !pending_tracker.is_empty(),
            until_tick.min(Duration::from_millis(ACCEPT_POLL_TIMEOUT_MS as u64)),
        );
        if let Some(worker) = local.as_deref_mut() {
            worker.poll_io(wait_timeout, |wait| poller.wait(wait, &mut events));
        } else {
            poller.wait(wait_timeout, &mut events);
        }

        let mut accept_ready = false;
        wake_ready = events.is_empty() && !wait_timeout.is_zero();
        if let Some(pipe) = reply_wake {
            handle.ack_reply_wake_shard(pipe.shard);
        }
        for ev in events.iter().copied() {
            match ev.token {
                TOKEN_LISTENER => accept_ready = true,
                TOKEN_REPLY_WAKE => wake_ready = true,
                TOKEN_SIGNAL_WAKE => {}
                token => {
                    let Some((slot, conn)) = slab.on_event(ev, app_tenant, protocol, &mut poller)
                    else {
                        continue;
                    };
                    let mut alive = true;
                    if ev.writable {
                        alive = conn.flush_write();
                        if alive
                            && !conn.has_write_pending()
                            && !conn.close_after_write
                            && conn.has_unconsumed_read()
                        {
                            alive = drain_buffered_frames(
                                protocol, conn, adapter, entry, handle, max_steps, &mut bufs,
                            );
                        }
                        if alive
                            && conn.eof_seen
                            && conn.pending.is_none()
                            && !conn.has_write_pending()
                        {
                            alive = false;
                        }
                    }
                    if alive && ev.readable {
                        if conn.pending.is_some() {
                            conn.mute_read_while_pending = true;
                        } else if !conn.close_after_write && !conn.has_write_pending() {
                            alive = handle_readable(
                                protocol,
                                conn,
                                &mut read_tmp,
                                adapter,
                                entry,
                                handle,
                                max_steps,
                                &mut bufs,
                            );
                        }
                    }
                    if alive {
                        if let Some(pending) = conn.pending.as_ref()
                            && !conn.in_pending_list
                        {
                            conn.in_pending_list = true;
                            if pending_tracker
                                .push(
                                    &connections.storage,
                                    token,
                                    pending.request.slot(),
                                    pending.request.deadline(),
                                )
                                .is_err()
                            {
                                slab.close_slot(slot, &mut poller);
                                continue;
                            }
                        }
                        conn.sync_poller(token, &mut poller);
                        if conn.evicted {
                            slab.park(slot);
                        }
                    } else {
                        slab.close_slot(slot, &mut poller);
                    }
                }
            }
        }

        if let Some(l) = listener.filter(|_| accept_ready) {
            accept_connections(
                protocol,
                l,
                connections,
                handoff_tx,
                &mut rr_cursor,
                &mut slab,
                &mut poller,
            );
        }
    }

    if listener.is_some() {
        shard_stop.store(true, Ordering::Release);
        handle.begin_drain();
        for tx in handoff_tx {
            tx.wake();
        }
    }
    if let Some(rx) = handoff_rx {
        rx.drain_into(&mut handoff_batch);
        for conn in handoff_batch.items.drain(..) {
            slab.register(conn, &mut poller, protocol);
        }
    }

    let deadline = Instant::now() + GRACEFUL_DRAIN_TIMEOUT;
    while !slab.is_empty() && Instant::now() < deadline {
        if let Some(worker) = local.as_deref_mut() {
            worker.drive()?;
        }
        if let Some(pipe) = reply_wake {
            pipe.begin_poll(true);
        }
        poll_pending_requests(
            protocol,
            adapter,
            entry,
            handle,
            &connections.storage,
            max_steps,
            true,
            reply_wake.is_some(),
            &mut slab,
            &mut pending_tracker,
            &mut poller,
            &mut bufs,
        );
        for slot in 0..slab.len() {
            slab.drain_slot(slot, &mut poller);
        }
        if !slab.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                let wait_timeout = reply_wait_timeout(
                    handle,
                    reply_wake.is_some(),
                    !pending_tracker.is_empty(),
                    remaining.min(Duration::from_millis(10)),
                );
                if let Some(worker) = local.as_deref_mut() {
                    worker.poll_io(wait_timeout, |wait| poller.wait(wait, &mut events));
                } else {
                    poller.wait(wait_timeout, &mut events);
                }
            }
        }
    }
    Ok(())
}
