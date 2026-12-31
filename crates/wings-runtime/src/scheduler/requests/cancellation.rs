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
        // Dekker barrier paired with `claim_and_stage` / `stage_claim`: callers
        // mark the retiring actor's mailbox retired and detach its fast slot
        // before calling `retire_actor`, so this fence guarantees we cannot both
        // skip `is_empty_fast` / `active_len` / `actor_bloom` AND let a racing
        // requester miss the target's retirement.
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.is_empty_fast() {
            return;
        }
        let mut slots_visited = 0u64;
        let mut lock_wait_ns = 0u64;
        for shard in self.shards.iter() {
            if shard.active_len.load(Ordering::Acquire) == 0
                || !self.shard_may_contain_actor(shard, pid.slot)
            {
                continue;
            }
            let lock_t0 = Instant::now();
            let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
            lock_wait_ns = lock_wait_ns.saturating_add(lock_t0.elapsed().as_nanos() as u64);
            let mut cancels = Vec::new();
            let mut changed = false;
            let mut rebuild_bloom = [0u64; 4];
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
                            let (ow, om) = actor_bloom_word_mask(pending.owner.slot);
                            let (tw, tm) = actor_bloom_word_mask(pending.target.slot);
                            rebuild_bloom[ow] |= om;
                            rebuild_bloom[tw] |= tm;
                            continue;
                        }
                        if pending.owner == pid {
                            if let Some(cancel) = pending.io_cancel_token() {
                                cancels.push(cancel);
                            }
                            if pending.completion.take().is_some() {
                                self.completions_pending.fetch_sub(1, Ordering::AcqRel);
                            }
                            pending.owner_retired = true;
                            pending.publisher = false;
                        }
                        if pending.target == pid {
                            pending.publisher = false;
                            if pending.outcome.is_none() {
                                let is_deferred = matches!(
                                    pending
                                        .completion
                                        .as_ref()
                                        .and_then(|c| c.io_cancel.as_ref()),
                                    Some(RequestCancel::Deferred(_))
                                );
                                pending.outcome = Some(if now >= pending.deadline {
                                    RequestOutcome::TimedOut
                                } else if is_deferred {
                                    RequestOutcome::Failed
                                } else {
                                    RequestOutcome::Dead
                                });
                            }
                        }
                    }
                    inner.retire_local(self, idx);
                    if let Some(pending) = inner.slots[idx].pending.as_ref() {
                        let (ow, om) = actor_bloom_word_mask(pending.owner.slot);
                        let (tw, tm) = actor_bloom_word_mask(pending.target.slot);
                        rebuild_bloom[ow] |= om;
                        rebuild_bloom[tw] |= tm;
                    }
                    changed = true;
                }
            }
            for (dst, &bits) in shard.actor_bloom.iter().zip(&rebuild_bloom) {
                dst.store(bits, Ordering::Release);
            }
            if changed {
                self.sync_shard_counts(shard, &inner);
            }
            drop(inner);
            for cancel in cancels {
                cancel.cancel();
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

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn test_pending(
        account: &ResourceAccount,
        owner: SchedulerPid,
        target: SchedulerPid,
    ) -> Pending {
        Pending {
            owner,
            target,
            capability: 1,
            deadline: Instant::now() + Duration::from_secs(60),
            outcome: None,
            publisher: true,
            delivering: false,
            owner_retired: false,
            completion: Some(Completion {
                io_cancel: None,
                owner_account: account.clone(),
                handler: crate::tests::module().handler("Bump").unwrap(),
                max_steps: 32,
                charge: account.reserve_bytes(8).unwrap(),
                context: None,
            }),
            created_ns: 0,
            _charge: account.reserve_bytes(8).unwrap(),
        }
    }

    #[test]
    fn retire_actor_bloom_skips_unrelated_shards_and_retires_owner_and_target() {
        let account = ResourceAccount::runtime(Resources {
            bytes: 4 << 20,
            requests: 8,
            ..Resources::default()
        });
        let hub = RequestHub::new(&account, 128, 4).unwrap();
        let now = Instant::now();
        let owner = SchedulerPid {
            scheduler: 1,
            slot: 10,
            generation: 1,
        };
        let target = SchedulerPid {
            scheduler: 1,
            slot: 20,
            generation: 1,
        };
        let (index, generation) = hub.claim_slot(0).unwrap();
        let req = test_pending(&account, owner, target);
        hub.stage_claim(index, req);
        assert!(hub.finish_stage(index).0.is_none());

        let mut skipped = 0;
        for slot in 100..140u32 {
            let before = hub.retire_probe_stats().slots_visited;
            hub.retire_actor(
                SchedulerPid {
                    scheduler: 1,
                    slot,
                    generation: 1,
                },
                now,
            );
            if hub.retire_probe_stats().slots_visited == before {
                skipped += 1;
            }
        }
        assert!(
            skipped > 30,
            "expected bloom filter to skip unrelated actors"
        );

        hub.retire_actor(target, now);
        hub.test_with_slot(index, |slot| {
            let p = slot.pending.as_ref().expect("pending survives for owner");
            assert_eq!(p.outcome, Some(RequestOutcome::Dead));
            assert!(!p.publisher);
            assert_eq!(slot.generation, generation);
        });

        // A deferred request whose holder retires resolves to Failed, not Dead.
        let deferred_table = crate::scheduler::deferred_replies::DeferredReplyTable::new(4);
        let (def_idx, def_gen) = hub.claim_slot(0).unwrap();
        let def_key = RequestKey {
            slot: def_idx as u32,
            generation: def_gen,
        };
        let def_req = test_pending(&account, owner, target);
        hub.stage_claim(def_idx, def_req);
        let (_, def_cancel) = deferred_table
            .insert(
                target,
                &account,
                crate::scheduler::envelope::Reply::language(def_key),
                wings_abi::ValueType::Int,
            )
            .unwrap();
        assert!(hub.attach_deferred(def_key, def_cancel));
        assert!(hub.finish_stage(def_idx).0.is_none());
        hub.retire_actor(target, now);
        hub.test_with_slot(def_idx, |slot| {
            let p = slot.pending.as_ref().expect("deferred pending survives");
            assert_eq!(p.outcome, Some(RequestOutcome::Failed));
            assert!(!p.publisher);
        });

        hub.retire_actor(owner, now);
        assert!(hub.test_all_empty());
        assert_eq!(hub.test_completions_pending(), 0);
    }

    #[test]
    fn completing_non_earliest_request_reports_unchanged_shard_deadline() {
        let account = ResourceAccount::runtime(Resources {
            bytes: 4 << 20,
            ..Resources::default()
        });
        let hub = RequestHub::new(&account, 64, 1).unwrap();
        let now = Instant::now();
        let pid = |slot| SchedulerPid {
            scheduler: 1,
            slot,
            generation: 1,
        };
        let make = |secs: u64| {
            let (idx, generation) = hub.claim_slot(0).unwrap();
            let mut req = test_pending(&account, pid(1), pid(2));
            req.deadline = now + Duration::from_secs(secs);
            hub.stage_claim(idx, req);
            assert!(hub.finish_stage(idx).0.is_none());
            RequestKey {
                slot: idx as u32,
                generation,
            }
        };
        let early = make(5);
        let late = make(60);
        let (late_item, late_changed) = hub.take_for_fast_delivery(late, RequestOutcome::Reply(1));
        assert!(late_item.is_some());
        assert!(!late_changed);
        hub.finish_fast_delivery(late.slot as usize, late.generation);

        let (early_item, early_changed) =
            hub.take_for_fast_delivery(early, RequestOutcome::Reply(2));
        assert!(early_item.is_some());
        assert!(early_changed);
        hub.finish_fast_delivery(early.slot as usize, early.generation);
        assert!(hub.test_all_empty());
    }

    fn pending_with_token(
        account: &ResourceAccount,
        owner: SchedulerPid,
        target: SchedulerPid,
    ) -> (Pending, crate::CancellationToken) {
        let token = crate::CancellationToken::new_accounted(account).unwrap();
        let mut pending = test_pending(account, owner, target);
        pending.completion.as_mut().unwrap().io_cancel = Some(RequestCancel::Async(token.clone()));
        (pending, token)
    }

    #[test]
    fn terminal_cancel_paths_cancel_once_and_isolate_the_next_request() {
        let account = ResourceAccount::runtime(Resources {
            bytes: 8 << 20,
            requests: 64,
            ..Resources::default()
        });
        let hub = RequestHub::new(&account, 16, 1).unwrap();
        let owner = SchedulerPid {
            scheduler: 1,
            slot: 10,
            generation: 1,
        };
        let target = SchedulerPid {
            scheduler: 1,
            slot: 20,
            generation: 1,
        };

        let (idx, generation) = hub.claim_slot(0).unwrap();
        let (mut pending, token) = pending_with_token(&account, owner, target);
        pending.deadline = Instant::now();
        hub.stage_claim(idx, pending);
        assert!(hub.finish_stage(idx).0.is_none());
        let key = RequestKey {
            slot: idx as u32,
            generation,
        };
        let (item, _) = hub.take_for_fast_delivery(key, RequestOutcome::Reply(1));
        assert_eq!(
            item.expect("timeout delivery").outcome,
            RequestOutcome::TimedOut
        );
        assert!(token.is_cancelled());
        hub.finish_fast_delivery(idx, generation);
        assert!(hub.test_all_empty());
        let (again, _) = hub.take_for_fast_delivery(key, RequestOutcome::Reply(2));
        assert!(
            again.is_none(),
            "terminal outcome must not be delivered twice"
        );

        let (idx2, generation2) = hub.claim_slot(0).unwrap();
        assert_eq!(idx2, idx);
        let (mut next, next_token) = pending_with_token(&account, owner, target);
        next.deadline = Instant::now() + Duration::from_secs(60);
        hub.stage_claim(idx2, next);
        assert!(hub.finish_stage(idx2).0.is_none());
        let next_key = RequestKey {
            slot: idx2 as u32,
            generation: generation2,
        };
        let (next_item, _) = hub.take_for_fast_delivery(next_key, RequestOutcome::Reply(9));
        assert_eq!(
            next_item.expect("next request delivery").outcome,
            RequestOutcome::Reply(9)
        );
        assert!(
            !next_token.is_cancelled(),
            "old cancellation must not leak to the next generation"
        );
        hub.finish_fast_delivery(idx2, generation2);
        assert!(hub.test_all_empty());

        let (idx3, generation3) = hub.claim_slot(0).unwrap();
        let (mut pending3, token3) = pending_with_token(&account, owner, target);
        pending3.deadline = Instant::now() + Duration::from_secs(60);
        let capability = wings_abi::encode_request_capability(1, idx3 as u32, generation3).unwrap();
        pending3.capability = capability;
        hub.stage_claim(idx3, pending3);
        assert!(hub.finish_stage(idx3).0.is_none());
        hub.completions_pending
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let (item3, _) = hub.cancel_for_fast_delivery(owner, capability).unwrap();
        assert_eq!(
            item3.expect("cancelled delivery").outcome,
            RequestOutcome::Cancelled
        );
        assert!(token3.is_cancelled());
        hub.finish_fast_delivery(idx3, generation3);
        assert!(hub.test_all_empty());

        let (idx4, generation4) = hub.claim_slot(0).unwrap();
        let (mut pending4, token4) = pending_with_token(&account, owner, target);
        pending4.deadline = Instant::now() + Duration::from_secs(60);
        let capability4 =
            wings_abi::encode_request_capability(1, idx4 as u32, generation4).unwrap();
        pending4.capability = capability4;
        hub.stage_claim(idx4, pending4);
        assert!(hub.finish_stage(idx4).0.is_none());
        hub.cancel_in_state(owner, capability4).unwrap();
        assert!(token4.is_cancelled());
        hub.test_with_slot(idx4, |slot| {
            assert_eq!(
                slot.pending.as_ref().unwrap().outcome,
                Some(RequestOutcome::Cancelled)
            );
        });
        hub.retire_actor(owner, Instant::now());
        assert!(hub.test_all_empty());
    }

    #[test]
    fn concurrent_claim_stage_and_retire_never_strand_requests() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        let limits = Resources {
            bytes: 16 << 20,
            requests: 256,
            ..Resources::default()
        };
        let account = ResourceAccount::runtime(limits);
        let hub = RequestHub::new(&account, 256, 4).unwrap();
        let owner = SchedulerPid {
            scheduler: 1,
            slot: 7,
            generation: 1,
        };
        let rounds = if cfg!(miri) { 16 } else { 400 };
        for round in 0..rounds {
            let target = SchedulerPid {
                scheduler: 1,
                slot: 100 + (round as u32 % 64),
                generation: 1,
            };
            let retired = Arc::new(AtomicBool::new(false));
            let barrier = Arc::new(Barrier::new(2));

            let hub_a = hub.clone();
            let acc_a = account.clone();
            let retired_a = retired.clone();
            let bar_a = barrier.clone();
            let requester = std::thread::spawn(move || {
                bar_a.wait();
                let (idx, generation, _cap) = hub_a
                    .claim_and_stage(round, 1, |cap| {
                        let mut p = test_pending(&acc_a, owner, target);
                        p.capability = cap;
                        p
                    })
                    .expect("claim_and_stage");
                if retired_a.load(AtomicOrdering::Acquire) {
                    let _ = hub_a.disarm_and_abort(idx);
                    return None;
                }
                let (ready, _) = hub_a.finish_stage(idx);
                if let Some(item) = ready {
                    assert_eq!(item.outcome, RequestOutcome::Dead);
                    hub_a.finish_fast_delivery(idx, generation);
                    return Some((idx, true));
                }
                Some((idx, false))
            });

            let hub_b = hub.clone();
            let retired_b = retired.clone();
            let bar_b = barrier.clone();
            let retirer = std::thread::spawn(move || {
                bar_b.wait();
                retired_b.store(true, AtomicOrdering::Release);
                hub_b.retire_actor(target, Instant::now());
            });

            let staged_outcome = requester.join().unwrap();
            retirer.join().unwrap();

            // If requester staged before observing `retired == true` AND did not
            // already get an immediate Dead completion from `finish_stage`, then
            // `retire_actor` MUST have observed the request and marked it Dead.
            if let Some((idx, false)) = staged_outcome {
                hub.test_with_slot(idx, |slot| {
                    let pending = slot
                        .pending
                        .as_ref()
                        .expect("pending survives for owner delivery");
                    assert_eq!(
                        pending.outcome,
                        Some(RequestOutcome::Dead),
                        "round {round}: staged ask targeting retired actor was stranded without Dead outcome"
                    );
                });
                hub.retire_actor(owner, Instant::now());
            }
            assert!(
                hub.test_all_empty(),
                "round {round}: request hub leaked active request"
            );
        }
        drop(hub);
        assert_eq!(account.used(), Resources::default());
    }
}
