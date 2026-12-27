use std::sync::Arc;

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
    crate::profiler::init_from_env();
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
    let mut flush_queue = FlushQueue::default();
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

    let mut batch_now = Instant::now();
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
            &mut flush_queue,
            &mut poller,
            &mut bufs,
            batch_now,
        );
        flush_queue.flush_all(
            protocol,
            adapter,
            entry,
            handle,
            &connections.storage,
            max_steps,
            false,
            &mut slab,
            &mut pending_tracker,
            &mut poller,
            &mut bufs,
            local.as_deref_mut(),
            batch_now,
        );
        bufs.shrink_if_oversized();

        let until_tick = slab.expire(batch_now, &mut poller);
        let wait_timeout = reply_wait_timeout(
            handle,
            reply_wake.is_some(),
            !pending_tracker.is_empty(),
            until_tick.min(Duration::from_millis(ACCEPT_POLL_TIMEOUT_MS as u64)),
        );
        let _poll_span = crate::profiler::SpanGuard::enter(crate::profiler::SpanKind::ReactorPoll);
        if let Some(worker) = local.as_deref_mut() {
            worker.poll_io(wait_timeout, |wait| poller.wait(wait, &mut events));
        } else {
            poller.wait(wait_timeout, &mut events);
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
                    let Some((slot, conn)) = slab.on_event(ev, app_tenant, protocol, &mut poller)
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
                                protocol,
                                conn,
                                adapter,
                                entry,
                                handle,
                                max_steps,
                                &mut bufs,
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
                                protocol,
                                conn,
                                &mut read_tmp,
                                adapter,
                                entry,
                                handle,
                                max_steps,
                                &mut bufs,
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
                        slab.close_slot(slot, &mut poller);
                    }
                }
            }
        }
        flush_queue.flush_all(
            protocol,
            adapter,
            entry,
            handle,
            &connections.storage,
            max_steps,
            false,
            &mut slab,
            &mut pending_tracker,
            &mut poller,
            &mut bufs,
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
                &mut slab,
                &mut poller,
                batch_now,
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
    while !slab.is_empty() {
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
            &mut flush_queue,
            &mut poller,
            &mut bufs,
            drain_now,
        );
        flush_queue.flush_all(
            protocol,
            adapter,
            entry,
            handle,
            &connections.storage,
            max_steps,
            true,
            &mut slab,
            &mut pending_tracker,
            &mut poller,
            &mut bufs,
            local.as_deref_mut(),
            drain_now,
        );
        for slot in 0..slab.len() {
            slab.drain_slot(slot, &mut poller, drain_now);
        }
        if !slab.is_empty() {
            let remaining = deadline.saturating_duration_since(drain_now);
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
