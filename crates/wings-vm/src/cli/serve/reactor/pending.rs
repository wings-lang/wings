use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn poll_pending_requests(
    protocol: ServeProtocol,
    adapter: &cli::Adapter,
    entry: Option<ShardEntry<'_>>,
    handle: &SchedulerHandle,
    max_steps: u64,
    draining: bool,
    slab: &mut ConnSlab,
    pending_slots: &mut Vec<usize>,
    poller: &mut ReactorPoller,
    bufs: &mut ReactorBuffers,
) {
    let now = Instant::now();
    let mut i = 0;
    while i < pending_slots.len() {
        let token = pending_slots[i];
        let Some((slot, conn)) = slab.get_mut_by_token(token) else {
            pending_slots.swap_remove(i);
            continue;
        };
        let Some(pending) = conn.pending.as_mut() else {
            conn.in_pending_list = false;
            pending_slots.swap_remove(i);
            continue;
        };
        let Some(outcome) = pending.request.poll(now).transpose() else {
            i += 1;
            continue;
        };
        let mut pending = conn.pending.take().expect("polled a pending response");
        match pending.finish(outcome, entry, conn, adapter, handle, max_steps, bufs) {
            Ok(false) => {
                conn.pending = Some(pending);
                i += 1;
                continue;
            }
            Ok(true) => match protocol.http {
                false => conn.queue_bytes(&[], &bufs.out),
                true => {
                    conn.queue_http_json(200, "OK", &bufs.out, pending.http_close);
                }
            },
            Err(err) => conn.queue_rpc_error(protocol, &err, pending.http_close, &mut bufs.out),
        }
        conn.mute_read_while_pending = false;
        let mut alive = conn.flush_write();
        if alive
            && !draining
            && !conn.has_write_pending()
            && !conn.close_after_write
            && conn.has_unconsumed_read()
        {
            alive = drain_buffered_frames(protocol, conn, adapter, entry, handle, max_steps, bufs);
        }
        if alive && conn.eof_seen && conn.pending.is_none() && !conn.has_write_pending() {
            alive = false;
        }
        if !alive {
            conn.in_pending_list = false;
            pending_slots.swap_remove(i);
            slab.close_slot(slot, poller);
        } else if conn.pending.is_some() {
            conn.sync_poller(token, poller);
            i += 1;
        } else {
            conn.in_pending_list = false;
            pending_slots.swap_remove(i);
            conn.sync_poller(token, poller);
            if conn.evicted {
                slab.park(slot);
            }
        }
    }
}
