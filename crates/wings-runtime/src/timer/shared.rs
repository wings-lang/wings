use super::*;

#[repr(align(64))]
pub(super) struct SharedWorkerSlot {
    pub(super) packed: AtomicU64,
    token: OnceLock<PreemptionToken>,
}

pub(super) struct SharedControl {
    base: Instant,
    pub(super) slots: Box<[SharedWorkerSlot]>,
    sleeping_until_ns: AtomicU64,
    state: Mutex<State>,
    changed: Condvar,
}

pub(crate) struct SharedDeadlineTimer {
    thread: Option<JoinHandle<()>>,
    pub(super) control: Arc<SharedControl>,
    charge: Reservation,
}

pub(crate) struct SharedTimerHandle {
    control: Arc<SharedControl>,
    index: usize,
    preemption: PreemptionToken,
    // Worker-local mirror of whether this handle currently owns an armed
    // deadline in `control.slots[index]`, avoiding redundant `disarm_slot`
    // atomics on already-disarmed paths and enabling batch-level quantum reuse.
    armed: std::cell::Cell<bool>,
}

impl SharedDeadlineTimer {
    pub(crate) fn new(tenant: &ResourceAccount, workers: usize) -> Result<Self, String> {
        Self::new_with_stack_check(tenant, workers, crate::native::stack::measured_current)
    }

    fn new_with_stack_check(
        tenant: &ResourceAccount,
        workers: usize,
        stack_check: impl FnOnce(usize) -> Result<usize, &'static str> + Send + 'static,
    ) -> Result<Self, String> {
        // SAFETY: Querying `_SC_PAGESIZE` has no pointer arguments or preconditions.
        let page_bytes = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .map_err(|_| "failed to query timer OS page size")?;
        if !page_bytes.is_power_of_two() {
            return Err("unsupported timer OS page size".into());
        }
        let slots_bytes = workers
            .checked_mul(std::mem::size_of::<SharedWorkerSlot>())
            .ok_or("shared timer slot charge overflow")?;
        let overhead = slots_bytes
            .checked_add(TIMER_CONTROL_BYTES)
            .ok_or("shared timer charge overflow")?;
        let requested = TIMER_STACK_BYTES + 2 * page_bytes;
        let mut stack_bytes = stack_limit(page_bytes);
        let mut charge = tenant.reserve(Resources {
            bytes: overhead
                .checked_add(requested)
                .ok_or("shared timer charge overflow")? as u64,
            ..Resources::default()
        })?;
        if cfg!(target_os = "linux") {
            let maximum = overhead
                .checked_add(stack_bytes + 2 * page_bytes)
                .ok_or("shared timer charge overflow")?;
            if charge.resize_bytes(maximum as u64).is_err() {
                stack_bytes = requested;
            }
        }
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(workers)
            .map_err(|_| "shared timer slot allocation failed")?;
        for _ in 0..workers {
            slots.push(SharedWorkerSlot {
                packed: AtomicU64::new(0),
                token: OnceLock::new(),
            });
        }
        let control = Arc::new(SharedControl {
            base: Instant::now(),
            slots: slots.into_boxed_slice(),
            sleeping_until_ns: AtomicU64::new(0),
            state: crate::native::sync::mutex(State {
                startup: None,
                stopped: false,
            }),
            changed: crate::native::sync::condvar(),
        });
        let shared = control.clone();
        let thread = thread::Builder::new()
            .name("wings-deadline-shared".into())
            .stack_size(TIMER_STACK_BYTES)
            .spawn(move || {
                let status = stack_check(stack_bytes);
                let mut state = shared
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                state.startup = Some(status);
                shared.changed.notify_one();
                drop(state);
                if status.is_ok() {
                    run_shared(shared);
                }
            })
            .map_err(|error| format!("failed to create shared scheduler timer: {error}"))?;
        let mut timer = Self {
            thread: Some(thread),
            control,
            charge,
        };
        let status = {
            let mut state = timer
                .control
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            loop {
                if let Some(result) = state.startup {
                    break result;
                }
                state = timer
                    .control
                    .changed
                    .wait(state)
                    .unwrap_or_else(|error| error.into_inner());
            }
        };
        let usable = status?;
        timer
            .charge
            .shrink_bytes((overhead + usable.max(TIMER_STACK_BYTES) + 2 * page_bytes) as u64);
        Ok(timer)
    }

    pub(crate) fn handle(&self, index: usize, preemption: PreemptionToken) -> SharedTimerHandle {
        let _ = self.control.slots[index].token.set(preemption.clone());
        SharedTimerHandle {
            control: self.control.clone(),
            index,
            preemption,
            armed: std::cell::Cell::new(false),
        }
    }
}

impl Drop for SharedDeadlineTimer {
    fn drop(&mut self) {
        for slot in self.control.slots.iter() {
            disarm_slot(&slot.packed);
            if let Some(token) = slot.token.get() {
                token.clear();
            }
        }
        {
            let mut state = self
                .control
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.stopped = true;
            self.control.changed.notify_one();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl SharedTimerHandle {
    pub(crate) fn arm_after(&self, quantum: Duration) -> Result<(), String> {
        let now = Instant::now();
        let deadline = now
            .checked_add(quantum)
            .ok_or("scheduler timer deadline overflow")?;
        let packed = &self.control.slots[self.index].packed;
        if self.armed.get() {
            disarm_slot(packed);
            self.armed.set(false);
        }
        self.preemption.clear();
        if deadline <= now {
            self.preemption.request();
            return Ok(());
        }
        let target_ns = offset_ns(self.control.base, deadline);
        packed.store(pack_deadline(target_ns) | ARMED_BIT, Ordering::SeqCst);
        self.armed.set(true);
        if target_ns < self.control.sleeping_until_ns.load(Ordering::SeqCst) {
            let _state = self
                .control
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.control.changed.notify_one();
        }
        Ok(())
    }

    /// Reuses an already-armed quantum deadline across consecutive short
    /// slices in the same actor batch, eliminating per-message `Instant::now()`
    /// and `SeqCst` arm/disarm traffic while bounding total batch runtime by
    /// one `quantum`.
    #[inline]
    pub(crate) fn ensure_armed_for_batch(&self, quantum: Duration) -> Result<(), String> {
        if self.armed.get() && self.preemption.flag.load(Ordering::Relaxed) == 0 {
            return Ok(());
        }
        self.arm_after(quantum)
    }

    #[inline]
    pub(crate) fn preemption_triggered(&self) -> bool {
        self.preemption.flag.load(Ordering::Relaxed) != 0
    }

    pub(crate) fn disarm(&self) {
        if self.armed.replace(false) {
            disarm_slot(&self.control.slots[self.index].packed);
        }
        if self.preemption.flag.load(Ordering::Relaxed) != 0 {
            self.preemption.clear();
        }
    }
}

fn disarm_slot(packed: &AtomicU64) {
    let mut backoff = crate::scheduler::locks::Backoff::new();
    loop {
        let word = packed.load(Ordering::Acquire);
        if word & FIRING_BIT != 0 {
            backoff.snooze();
            continue;
        }
        if word & ARMED_BIT == 0 {
            break;
        }
        if packed
            .compare_exchange_weak(word, word & !ARMED_BIT, Ordering::SeqCst, Ordering::Acquire)
            .is_ok()
        {
            break;
        }
    }
}

fn run_shared(control: Arc<SharedControl>) {
    let mut coaster_until_ns = 0u64;
    loop {
        let mut earliest = DISARMED_NS;
        let mut fired_any = false;
        let now_ns = offset_ns(control.base, Instant::now());
        for slot in control.slots.iter() {
            let word = slot.packed.load(Ordering::Acquire);
            if word & ARMED_BIT == 0 {
                continue;
            }
            let target_ns = packed_ns(word);
            if target_ns <= now_ns {
                if slot
                    .packed
                    .compare_exchange(word, word | FIRING_BIT, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    if let Some(token) = slot.token.get() {
                        token.request();
                    }
                    slot.packed
                        .fetch_and(!(ARMED_BIT | FIRING_BIT), Ordering::SeqCst);
                    fired_any = true;
                }
            } else if target_ns < earliest {
                earliest = target_ns;
            }
        }
        if fired_any {
            continue;
        }
        if earliest != DISARMED_NS {
            coaster_until_ns = coaster_until_ns.max(earliest);
            let state = control
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.stopped {
                break;
            }
            control.sleeping_until_ns.store(earliest, Ordering::SeqCst);
            let mut earlier_appeared = false;
            for slot in control.slots.iter() {
                let recheck = slot.packed.load(Ordering::SeqCst);
                if recheck & ARMED_BIT != 0 && packed_ns(recheck) < earliest {
                    earlier_appeared = true;
                    break;
                }
            }
            if earlier_appeared {
                control.sleeping_until_ns.store(0, Ordering::Release);
                continue;
            }
            let now_ns = offset_ns(control.base, Instant::now());
            if earliest > now_ns {
                drop(
                    control
                        .changed
                        .wait_timeout(state, Duration::from_nanos(earliest - now_ns))
                        .unwrap_or_else(|poisoned| poisoned.into_inner()),
                );
            }
            control.sleeping_until_ns.store(0, Ordering::Release);
        } else {
            let state = control
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.stopped {
                break;
            }
            let now_ns = offset_ns(control.base, Instant::now());
            if coaster_until_ns > now_ns {
                control
                    .sleeping_until_ns
                    .store(coaster_until_ns, Ordering::SeqCst);
                let mut rearmed_earlier = false;
                for slot in control.slots.iter() {
                    let recheck = slot.packed.load(Ordering::SeqCst);
                    if recheck & ARMED_BIT != 0 && packed_ns(recheck) < coaster_until_ns {
                        rearmed_earlier = true;
                        break;
                    }
                }
                if rearmed_earlier {
                    control.sleeping_until_ns.store(0, Ordering::Release);
                    continue;
                }
                drop(
                    control
                        .changed
                        .wait_timeout(state, Duration::from_nanos(coaster_until_ns - now_ns))
                        .unwrap_or_else(|poisoned| poisoned.into_inner()),
                );
                control.sleeping_until_ns.store(0, Ordering::Release);
                continue;
            }
            coaster_until_ns = 0;
            control
                .sleeping_until_ns
                .store(DISARMED_NS, Ordering::SeqCst);
            let any_armed = control
                .slots
                .iter()
                .any(|slot| slot.packed.load(Ordering::SeqCst) & ARMED_BIT != 0);
            if any_armed {
                control.sleeping_until_ns.store(0, Ordering::Release);
                continue;
            }
            drop(
                control
                    .changed
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
            control.sleeping_until_ns.store(0, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timer_bytes(stack: usize) -> u64 {
        // SAFETY: Querying `_SC_PAGESIZE` has no pointer arguments or preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        (TIMER_CONTROL_BYTES + size_of::<SharedWorkerSlot>() + 2 * page + stack) as u64
    }

    #[test]
    fn startup_reserves_the_stack_bound_and_refunds_unused_bytes() {
        let usable = if cfg!(target_os = "linux") {
            512 << 10
        } else {
            TIMER_STACK_BYTES
        };
        let runtime = ResourceAccount::runtime(Resources {
            bytes: 2 << 20,
            ..Resources::default()
        });
        let tenant = runtime.tenant(runtime.limit()).unwrap();
        let account = tenant.clone();
        let timer = SharedDeadlineTimer::new_with_stack_check(&tenant, 1, move |maximum| {
            if maximum < usable || account.used().bytes < timer_bytes(usable) {
                return Err("timer stack not reserved before startup");
            }
            Ok(usable)
        })
        .unwrap();
        assert_eq!(runtime.used().bytes, timer_bytes(usable));
        drop(timer);
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn tight_quota_rejects_oversized_stacks_and_admits_requested_size() {
        let bound = timer_bytes(TIMER_STACK_BYTES);
        let runtime = ResourceAccount::runtime(Resources {
            bytes: bound,
            ..Resources::default()
        });
        let tenant = runtime.tenant(runtime.limit()).unwrap();
        let rejected = SharedDeadlineTimer::new_with_stack_check(&tenant, 1, |maximum| {
            if maximum < 512 << 10 {
                Err("oversized stack")
            } else {
                Ok(512 << 10)
            }
        });
        assert!(matches!(rejected, Err(ref reason) if reason == "oversized stack"));
        assert_eq!(runtime.used(), Resources::default());
        let timer =
            SharedDeadlineTimer::new_with_stack_check(&tenant, 1, |_| Ok(TIMER_STACK_BYTES))
                .unwrap();
        assert_eq!(runtime.used().bytes, bound);
        drop(timer);
        assert_eq!(runtime.used(), Resources::default());
    }
}
