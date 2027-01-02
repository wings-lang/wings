use std::sync::{Arc, OnceLock};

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
mod conn;
mod flush;
mod pending;
pub(super) use buffer::ReactorBuffers;
pub(super) use conn::{IdleConn, PendingResponse, ReactorConn};
use flush::FlushQueue;
pub(super) use pending::pending_scan_stats;
use pending::{PendingTracker, poll_pending_requests};

pub(super) const REACTOR_READ_CHUNK: usize = 4096;
pub(super) const REACTOR_BUFFER_SHRINK_THRESHOLD: usize = 8192;
/// Coalesce pipelined writes in `write_buf` up to this threshold before
/// flushing mid-drain, keeping per-connection memory bounded.
pub(super) const REACTOR_WRITE_COALESCE_BYTES: usize = 16 * 1024;
/// Hard cap on one connection's queued-but-unwritten bytes: replies have no
/// inherent size limit, so without it a single huge reply (or a stalled
/// reader absorbing many) grows `write_buf` unboundedly inside the 2 MiB
/// connection quota's blind spot.
pub(super) const MAX_REACTOR_WRITE_BUF_BYTES: usize = 1 << 20;

/// Per-shard mutable I/O state shared across pending-reply polling and
/// deferred write flushes.
pub(super) struct ReactorIoState {
    pub(super) slab: ConnSlab,
    pending_tracker: PendingTracker,
    pub(super) poller: ReactorPoller,
    pub(super) bufs: ReactorBuffers,
}

/// Configuration and runtime handles for one network reactor shard thread.
pub(super) struct ShardRunConfig<'a> {
    pub(super) shard: u8,
    pub(super) protocol: ServeProtocol,
    pub(super) listener: Option<&'a TcpListener>,
    pub(super) admin_addr: Option<SocketAddr>,
    pub(super) handoff_rx: Option<&'a HandoffQueue>,
    pub(super) handoff_tx: &'a [Arc<HandoffQueue>],
    pub(super) connections: &'a Connections,
    pub(super) stop_flag: &'a AtomicU8,
    pub(super) shard_stop: &'a AtomicBool,
    pub(super) drain_deadline: &'a OnceLock<Instant>,
    pub(super) wake_fd: Option<libc::c_int>,
    pub(super) app_tenant: &'a ResourceAccount,
    pub(super) entry: Option<ShardEntry<'a>>,
    pub(super) supervisor: Option<&'a mut SchedulerSupervisor>,
    pub(super) handle: &'a SchedulerHandle,
    pub(super) max_steps: u64,
    pub(super) adapter: &'a cli::Adapter,
    pub(super) reply_wake: Option<&'a ReplyWakePipe<'a>>,
    pub(super) local: Option<&'a mut wings_runtime::LocalWorker>,
    pub(super) ready: Option<std::sync::mpsc::Sender<()>>,
}

pub(super) fn run_reactor_shard(cfg: ShardRunConfig<'_>) -> Result<(), String> {
    let ShardRunConfig {
        shard,
        protocol,
        listener,
        admin_addr,
        handoff_rx,
        handoff_tx,
        connections,
        stop_flag,
        shard_stop,
        drain_deadline,
        wake_fd,
        app_tenant,
        entry,
        mut supervisor,
        handle,
        max_steps,
        adapter,
        reply_wake,
        mut local,
        ready,
    } = cfg;
    crate::profiler::init_from_env();
    let handle = handle.for_reactor_shard(shard)?;
    let env = DispatchEnv {
        protocol,
        adapter,
        entry,
        handle: &handle,
        max_steps,
        http_max_body_bytes: connections.limits.http_max_body_bytes as usize,
        http_max_response_bytes: connections.limits.http_max_response_bytes as usize,
    };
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

    let mut io = ReactorIoState {
        slab: ConnSlab::new(&connections.storage, connections.limits),
        pending_tracker: PendingTracker::default(),
        poller,
        bufs: ReactorBuffers::default(),
    };
    let mut flush_queue = FlushQueue::default();
    let mut events: Vec<PollerEvent> = Vec::with_capacity(128);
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

    let mut batch_now = Instant::now();
    loop {
        if let Some(worker) = local.as_deref_mut() {
            worker.drive()?;
        }
        if let Some(pipe) = reply_wake {
            pipe.begin_poll(wake_ready);
        }
        if stop_flag.load(Ordering::Acquire) != SHUTDOWN_RUNNING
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
                io.slab.register(conn, &mut io.poller, protocol);
            }
        }
        poll_pending_requests(
            &env,
            &connections.storage,
            false,
            reply_wake.is_some(),
            &mut io,
            &mut flush_queue,
            batch_now,
        );
        flush_queue.flush_all(
            &env,
            &connections.storage,
            false,
            &mut io,
            local.as_deref_mut(),
            batch_now,
        );
        io.bufs.shrink_if_oversized();

        let until_tick = io.slab.expire(batch_now, &mut io.poller);
        let wait_timeout = reply_wait_timeout(
            &handle,
            reply_wake.is_some(),
            !io.pending_tracker.is_empty(),
            until_tick.min(Duration::from_millis(ACCEPT_POLL_TIMEOUT_MS as u64)),
        );
        let _poll_span = crate::profiler::SpanGuard::enter(crate::profiler::SpanKind::ReactorPoll);
        if let Some(worker) = local.as_deref_mut() {
            worker.poll_io(wait_timeout, |wait| io.poller.wait(wait, &mut events));
        } else {
            io.poller.wait(wait_timeout, &mut events);
        }
        drop(_poll_span);
        batch_now = Instant::now();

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
                    let Some((slot, conn)) =
                        io.slab.on_event(ev, app_tenant, protocol, &mut io.poller)
                    else {
                        continue;
                    };
                    let mut alive = true;
                    if ev.writable {
                        alive = conn.flush_write(batch_now);
                        if alive
                            && !conn.has_write_pending()
                            && !conn.close_after_write()
                            && conn.has_unconsumed_read()
                        {
                            alive = drain_buffered_frames(
                                &env,
                                conn,
                                &mut io.bufs,
                                local.as_deref_mut(),
                                batch_now,
                            );
                        }
                        if alive
                            && conn.eof_seen()
                            && conn.pending.is_none()
                            && !conn.has_write_pending()
                        {
                            alive = false;
                        }
                    }
                    if alive && ev.readable {
                        if conn.pending.is_some() {
                            conn.set_mute_read_while_pending(true);
                        } else if !conn.close_after_write() && !conn.has_write_pending() {
                            alive = handle_readable(
                                &env,
                                conn,
                                &mut read_tmp,
                                &mut io.bufs,
                                local.as_deref_mut(),
                                batch_now,
                            );
                        }
                    }
                    if alive {
                        if conn.has_write_pending()
                            || conn.close_after_write()
                            || conn.pending.is_some()
                            || conn.needs_poller_sync()
                            || conn.evicted()
                        {
                            flush_queue.enqueue(token, conn);
                        }
                    } else {
                        io.slab.close_slot(slot, &mut io.poller);
                    }
                }
            }
        }
        flush_queue.flush_all(
            &env,
            &connections.storage,
            false,
            &mut io,
            local.as_deref_mut(),
            batch_now,
        );

        if let Some(l) = listener.filter(|_| accept_ready) {
            accept_connections(
                protocol,
                l,
                connections,
                handoff_tx,
                &mut rr_cursor,
                &mut io,
                batch_now,
            );
        }
    }

    if listener.is_some() {
        let _ = drain_deadline.set(Instant::now() + connections.limits.drain_timeout());
        shard_stop.store(true, Ordering::Release);
        handle.begin_drain();
        for tx in handoff_tx {
            tx.wake();
        }
    }
    if let Some(fd) = wake_fd {
        drain_wake_fd(fd);
    }
    if let Some(rx) = handoff_rx {
        rx.drain_into(&mut handoff_batch);
        for conn in handoff_batch.items.drain(..) {
            io.slab.register(conn, &mut io.poller, protocol);
        }
    }

    let deadline =
        *drain_deadline.get_or_init(|| Instant::now() + connections.limits.drain_timeout());
    drain_shard_connections(
        &env,
        &connections.storage,
        stop_flag,
        wake_fd,
        handoff_tx,
        deadline,
        reply_wake,
        &mut io,
        &mut flush_queue,
        &mut events,
        local,
    )
}

#[allow(clippy::too_many_arguments)]
fn drain_shard_connections(
    env: &DispatchEnv<'_>,
    storage: &ResourceAccount,
    stop_flag: &AtomicU8,
    wake_fd: Option<libc::c_int>,
    handoff_tx: &[Arc<HandoffQueue>],
    deadline: Instant,
    reply_wake: Option<&ReplyWakePipe<'_>>,
    io: &mut ReactorIoState,
    flush_queue: &mut FlushQueue,
    events: &mut Vec<PollerEvent>,
    mut local: Option<&mut wings_runtime::LocalWorker>,
) -> Result<(), String> {
    while !io.slab.is_empty() {
        if stop_flag.load(Ordering::Acquire) >= SHUTDOWN_FORCE_EXIT {
            for tx in handoff_tx {
                tx.wake();
            }
            break;
        }
        let drain_now = Instant::now();
        if drain_now >= deadline {
            break;
        }
        if let Some(worker) = local.as_deref_mut() {
            worker.drive()?;
        }
        if let Some(pipe) = reply_wake {
            pipe.begin_poll(true);
        }
        poll_pending_requests(
            env,
            storage,
            true,
            reply_wake.is_some(),
            io,
            flush_queue,
            drain_now,
        );
        flush_queue.flush_all(env, storage, true, io, local.as_deref_mut(), drain_now);
        for slot in 0..io.slab.len() {
            io.slab.drain_slot(slot, &mut io.poller, drain_now);
        }
        if !io.slab.is_empty() {
            let remaining = deadline.saturating_duration_since(drain_now);
            if !remaining.is_zero() {
                let wait_timeout = reply_wait_timeout(
                    env.handle,
                    reply_wake.is_some(),
                    !io.pending_tracker.is_empty(),
                    remaining.min(Duration::from_millis(10)),
                );
                if let Some(worker) = local.as_deref_mut() {
                    worker.poll_io(wait_timeout, |wait| io.poller.wait(wait, events));
                } else {
                    io.poller.wait(wait_timeout, events);
                }
                if let Some(fd) = wake_fd
                    && events.iter().any(|ev| ev.token == TOKEN_SIGNAL_WAKE)
                {
                    drain_wake_fd(fd);
                }
            }
        }
    }
    Ok(())
}
