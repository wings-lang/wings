use super::*;

#[derive(Clone)]
pub(in crate::scheduler) enum RequestCancel {
    Async(crate::CancellationToken),
    Deferred(Box<crate::scheduler::DeferredCancel>),
    Port(crate::host::port::PortRequest),
    Tcp(Arc<dyn crate::host::async_driver::NetworkRequest>),
}

impl RequestCancel {
    pub(in crate::scheduler) fn cancel(&self) {
        match self {
            Self::Async(token) => token.cancel(),
            Self::Deferred(token) => token.cancel(),
            Self::Port(request) => request.cancel(),
            Self::Tcp(request) => request.cancel(),
        }
    }
}

impl RequestHub {
    #[inline]
    pub(in crate::scheduler) fn attach_deferred(
        &self,
        key: RequestKey,
        token: crate::scheduler::DeferredCancel,
    ) -> bool {
        let (shard, local) = self.split_index(key.slot as usize);
        let mut inner = self.shards[shard]
            .inner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(slot) = inner
            .slots
            .get_mut(local)
            .filter(|slot| slot.generation == key.generation)
        else {
            return false;
        };
        let Some(pending) = slot.pending.as_mut().filter(|pending| {
            pending.publisher && pending.outcome.is_none() && !pending.owner_retired
        }) else {
            return false;
        };
        let Some(completion) = pending
            .completion
            .as_mut()
            .filter(|entry| entry.io_cancel.is_none())
        else {
            return false;
        };
        completion.io_cancel = Some(RequestCancel::Deferred(Box::new(token)));
        true
    }

    pub(in crate::scheduler) fn retire_actor(&self, pid: SchedulerPid, now: Instant) {
        self.retire_calls.fetch_add(1, Ordering::Relaxed);
        if self.is_empty_fast() {
            return;
        }
        let mut slots_visited = 0u64;
        let mut lock_wait_ns = 0u64;
        for shard in self.shards.iter() {
            if shard.active_len.load(Ordering::Acquire) == 0 {
                continue;
            }
            let lock_t0 = Instant::now();
            let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
            lock_wait_ns = lock_wait_ns.saturating_add(lock_t0.elapsed().as_nanos() as u64);
            let mut changed = false;
            for w in 0..inner.words {
                let mut bits = inner.maybe_active[w];
                while bits != 0 {
                    slots_visited += 1;
                    let bit = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let idx = (w << 6) + bit;
                    if idx >= inner.slots.len() {
                        inner.maybe_active[w] &= !(1u64 << bit);
                        continue;
                    }
                    if let Some(pending) = &mut inner.slots[idx].pending {
                        if pending.owner != pid && pending.target != pid {
                            continue;
                        }
                        if pending.owner == pid {
                            pending.cancel_io();
                            if pending.completion.take().is_some() {
                                self.completions_pending.fetch_sub(1, Ordering::AcqRel);
                            }
                            pending.owner_retired = true;
                            pending.publisher = false;
                        }
                        if pending.target == pid {
                            pending.publisher = false;
                            if pending.outcome.is_none() {
                                pending.outcome = Some(if now >= pending.deadline {
                                    RequestOutcome::TimedOut
                                } else {
                                    RequestOutcome::Failed
                                });
                            }
                        }
                    }
                    inner.retire_local(self, idx);
                    changed = true;
                }
            }
            if changed {
                self.sync_shard_counts(shard, &inner);
            }
        }
        if slots_visited != 0 {
            self.retire_slots_visited
                .fetch_add(slots_visited, Ordering::Relaxed);
        }
        if lock_wait_ns != 0 {
            self.retire_lock_wait_ns
                .fetch_add(lock_wait_ns, Ordering::Relaxed);
        }
    }
}
