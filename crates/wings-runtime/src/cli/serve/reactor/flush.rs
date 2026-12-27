use super::*;

/// Deduplicated per-tick flush queue (mirrors Bun's `DeferredTaskQueue`):
/// connections are enqueued at most once per turn via `FLAG_IN_FLUSH_LIST`,
/// then flushed and synced with the poller in one batch at the end of the
/// event/pending pass.
#[derive(Default)]
pub(super) struct FlushQueue {
    tokens: Vec<usize>,
}

impl FlushQueue {
    #[inline]
    pub(super) fn enqueue(&mut self, token: usize, conn: &mut ReactorConn) {
        if !conn.in_flush_list() {
            conn.set_in_flush_list(true);
            self.tokens.push(token);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn flush_all(
        &mut self,
        protocol: ServeProtocol,
        adapter: &cli::Adapter,
        entry: Option<ShardEntry<'_>>,
        handle: &SchedulerHandle,
        storage: &ResourceAccount,
        max_steps: u64,
        draining: bool,
        slab: &mut ConnSlab,
        pending_tracker: &mut PendingTracker,
        poller: &mut ReactorPoller,
        bufs: &mut ReactorBuffers,
        mut local: Option<&mut wings_runtime::LocalWorker>,
        now: Instant,
    ) {
        if self.tokens.is_empty() {
            return;
        }
        let mut remaining = self.tokens.len();
        let mut idx = 0;
        while idx < self.tokens.len() && remaining > 0 {
            let token = self.tokens[idx];
            idx += 1;
            remaining -= 1;
            let Some((slot, conn)) = slab.get_mut_by_token(token) else {
                continue;
            };
            conn.set_in_flush_list(false);
            let mut alive = if conn.has_write_pending() {
                conn.flush_write(now)
            } else {
                !conn.close_after_write()
            };
            if alive
                && !draining
                && conn.pending.is_none()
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
                    bufs,
                    local.as_deref_mut(),
                    now,
                );
                if alive && conn.has_write_pending() {
                    alive = conn.flush_write(now);
                }
            }
            if alive && conn.eof_seen() && conn.pending.is_none() && !conn.has_write_pending() {
                alive = false;
            }
            if !alive {
                slab.close_slot(slot, poller);
                continue;
            }
            if let Some((req_slot, deadline)) = conn
                .pending
                .as_ref()
                .filter(|_| !conn.in_pending_list())
                .map(|p| (p.request.slot(), p.request.deadline()))
            {
                conn.set_in_pending_list(true);
                if pending_tracker
                    .push(storage, token, req_slot, deadline)
                    .is_err()
                {
                    slab.close_slot(slot, poller);
                    continue;
                }
            }
            conn.sync_poller(token, poller);
            if conn.evicted() {
                slab.park(slot);
            }
        }
        self.tokens.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn flush_queue_deduplicates_tokens_per_turn() {
        let limits = Resources {
            bytes: 1 << 20,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let account = tenant.process_accounted(limits).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        let ticket = ActiveConnTicket::try_acquire(&counter, 4).unwrap();
        let charge = account
            .reserve(Resources {
                bytes: size_of::<ReactorConn>() as u64,
                ..Resources::default()
            })
            .unwrap();
        let mut conn = ReactorConn::new(
            IdleConn {
                stream,
                ticket,
                last_activity: Instant::now(),
            },
            account,
            charge,
        );
        let mut queue = FlushQueue::default();
        queue.enqueue(42, &mut conn);
        queue.enqueue(42, &mut conn);
        assert_eq!(queue.tokens, vec![42]);
        assert!(conn.in_flush_list());
        assert!(!conn.can_park());
        conn.set_in_flush_list(false);
        assert!(conn.can_park());
    }
}
