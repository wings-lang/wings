use super::*;

#[inline]
fn record_rejection() {
    #[cfg(feature = "transfer-probe")]
    super::probe::record_quota_rejection();
}

#[inline]
fn rejected<E: Into<String>>(err: E) -> String {
    record_rejection();
    err.into()
}

pub(super) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) struct DemandState {
    pub(super) cached: Vec<CachedStack>,
    pub(super) direct_parked: Option<Reservation>,
    active: usize,
    parked: usize,
}

pub(crate) struct CachedStack {
    mapping: DefaultStack,
    charge: Reservation,
    reclaimed: bool,
}

#[cfg(unix)]
fn reclaim_stack_pages(mapping: &DefaultStack, page_bytes: usize) {
    let start = mapping.limit().get().saturating_add(page_bytes);
    let end = mapping.base().get();
    if end <= start {
        return;
    }
    if crate::native::memory::reclaim_pages(start as *mut u8, end - start) {
        #[cfg(feature = "transfer-probe")]
        super::probe::record_page_reclaim(end - start);
    }
}

#[cfg(not(unix))]
fn reclaim_stack_pages(_mapping: &DefaultStack, _page_bytes: usize) {}

#[cfg(target_os = "macos")]
fn reuse_stack_pages(mapping: &DefaultStack, page_bytes: usize) {
    let start = mapping.limit().get().saturating_add(page_bytes);
    let end = mapping.base().get();
    if end > start {
        let _ = crate::native::memory::reuse_pages(start as *mut u8, end - start);
    }
}

#[cfg(not(target_os = "macos"))]
fn reuse_stack_pages(_mapping: &DefaultStack, _page_bytes: usize) {}

fn push_cached_stack(state: &mut DemandState, stack: CachedStack, page_bytes: usize) {
    if let Some(prev) = state.cached.last_mut()
        && !prev.reclaimed
    {
        reclaim_stack_pages(&prev.mapping, page_bytes);
        prev.reclaimed = true;
    }
    #[cfg(feature = "transfer-probe")]
    super::probe::record_cache_push();
    state.cached.push(stack);
}

pub(crate) enum DirectStackLease {
    Cached {
        cached: CachedStack,
        _control: Reservation,
    },
    Cold(Reservation),
    Borrowed {
        tenant_charge: Reservation,
        process: ResourceAccount,
        bytes: u64,
    },
}

pub(crate) struct FiberStack {
    mapping: DefaultStack,
    page_bytes: usize,
}

impl FiberStack {
    pub(crate) fn managed_limit(&self) -> usize {
        self.mapping.limit().get() + self.page_bytes + SLOW_PATH_STACK_BYTES
    }
}

unsafe impl Stack for FiberStack {
    fn base(&self) -> StackPointer {
        self.mapping.base()
    }

    fn limit(&self) -> StackPointer {
        self.mapping.limit()
    }
}

impl StackPool {
    pub(crate) fn new_on_demand(
        tenant: &ResourceAccount,
        capacity: usize,
        max_cached: usize,
    ) -> Result<Self, String> {
        wings_abi::host_target()?;
        if tenant.level() != ResourceLevel::Tenant
            || !(1..=MAX_STACK_POOL_SLOTS).contains(&capacity)
            || max_cached > capacity
        {
            return Err(format!(
                "on-demand stacks require a tenant, 1..={MAX_STACK_POOL_SLOTS} slots and bounded cache"
            ));
        }
        let page_bytes = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .map_err(|_| "failed to query OS page size")?;
        if !page_bytes.is_power_of_two() || page_bytes < STACK_ALIGNMENT {
            return Err("unsupported OS stack page size".into());
        }
        let slot_bytes = EXECUTION_STACK_BYTES
            .checked_add(page_bytes - 1)
            .map(|bytes| bytes & !(page_bytes - 1))
            .and_then(|bytes| bytes.checked_add(page_bytes))
            .ok_or(crate::RuntimeError::StackSizeOverflow)?;
        let metadata_bytes = std::mem::size_of::<PoolInner>()
            + std::mem::size_of::<StackPool>()
            + 2 * std::mem::size_of::<usize>()
            + max_cached * std::mem::size_of::<CachedStack>();
        let metadata = tenant.reserve(Resources {
            bytes: metadata_bytes as u64,
            ..Resources::default()
        })?;
        let mut cached = Vec::new();
        cached
            .try_reserve_exact(max_cached)
            .map_err(|_| "on-demand stack cache allocation failed")?;
        Ok(Self {
            inner: Arc::new(PoolInner {
                mapping: None,
                mapping_bytes: 0,
                slot_bytes,
                page_bytes,
                capacity,
                max_cached,
                state: crate::native::sync::mutex(PoolState {
                    free: Vec::new(),
                    cached: Vec::new(),
                    active: 0,
                    reset_failures: 0,
                    charges: Vec::new(),
                }),
                accounting: Some(PoolAccounting {
                    tenant: tenant.clone(),
                    _metadata: metadata,
                    charged_bytes: metadata_bytes as u64,
                }),
                demand: Some(crate::native::sync::mutex(DemandState {
                    cached,
                    direct_parked: None,
                    active: 0,
                    parked: 0,
                })),
            }),
            process: None,
        })
    }

    pub(crate) fn max_cached_slots(&self) -> usize {
        self.inner.max_cached
    }

    /// Reclaims OS physical pages for all cached on-demand stacks that have
    /// not yet been advised back to the kernel. Safe to invoke when a worker
    /// enters an idle sleep window after traffic subsides.
    pub(crate) fn reclaim_idle_pages(&self) -> usize {
        let Some(demand) = self.inner.demand.as_ref() else {
            return 0;
        };
        let mut state = lock_unpoisoned(demand);
        let mut reclaimed = 0usize;
        for cached in &mut state.cached {
            if !cached.reclaimed {
                reclaim_stack_pages(&cached.mapping, self.inner.page_bytes);
                cached.reclaimed = true;
                reclaimed += 1;
            }
        }
        reclaimed
    }

    fn demand_state(&self) -> Result<MutexGuard<'_, DemandState>, String> {
        let demand =
            self.inner.demand.as_ref().ok_or_else(|| {
                "stack pool is not configured for on-demand allocation".to_string()
            })?;
        Ok(lock_unpoisoned(demand))
    }

    pub(crate) fn allocate_fiber_stack(
        &self,
        process: &ResourceAccount,
    ) -> Result<(FiberStack, Reservation), String> {
        let mut state = self.demand_state()?;
        if state.active == self.inner.capacity {
            return Err(rejected(crate::RuntimeError::StackPoolExhausted));
        }
        let CachedStack {
            mapping,
            charge,
            reclaimed,
        } = if let Some(mut cached) = state.cached.pop() {
            if let Err(err) = cached.charge.transfer(process) {
                state.cached.push(cached);
                return Err(rejected(err));
            }
            #[cfg(feature = "transfer-probe")]
            super::probe::record_cache_hit();
            cached
        } else {
            let charge = process
                .reserve(Resources {
                    bytes: self.inner.slot_bytes as u64,
                    ..Resources::default()
                })
                .map_err(rejected)?;
            let mapping = DefaultStack::new(EXECUTION_STACK_BYTES)
                .map_err(|error| format!("allocate on-demand stack: {error}"))?;
            if mapping.base().get() - mapping.limit().get() != self.inner.slot_bytes {
                return Err("unexpected on-demand stack mapping size".into());
            }
            #[cfg(feature = "transfer-probe")]
            super::probe::record_fresh_alloc(self.inner.slot_bytes);
            CachedStack {
                mapping,
                charge,
                reclaimed: false,
            }
        };
        if reclaimed {
            reuse_stack_pages(&mapping, self.inner.page_bytes);
        }
        state.active += 1;
        #[cfg(feature = "transfer-probe")]
        super::probe::record_active_inc();
        Ok((
            FiberStack {
                mapping,
                page_bytes: self.inner.page_bytes,
            },
            charge,
        ))
    }

    pub(crate) fn activate_parked_fiber(
        &self,
        charge: &mut Reservation,
        process: &ResourceAccount,
    ) -> Result<(), String> {
        let mut state = self.demand_state()?;
        if state.active == self.inner.capacity {
            return Err(rejected(crate::RuntimeError::StackPoolExhausted));
        }
        charge.transfer(process).map_err(rejected)?;
        state.parked = state.parked.saturating_sub(1);
        state.active += 1;
        #[cfg(feature = "transfer-probe")]
        {
            super::probe::record_cache_hit();
            super::probe::record_active_inc();
        }
        Ok(())
    }

    pub(crate) fn park_active_fiber(&self, charge: &mut Reservation) -> bool {
        let Some(demand) = self.inner.demand.as_ref() else {
            return false;
        };
        let mut state = lock_unpoisoned(demand);
        state.active = state.active.saturating_sub(1);
        #[cfg(feature = "transfer-probe")]
        super::probe::record_active_dec();
        if state.cached.len() + state.parked < self.inner.max_cached
            && let Some(accounting) = self.inner.accounting.as_ref()
            && charge.transfer(&accounting.tenant).is_ok()
        {
            state.parked += 1;
            #[cfg(feature = "transfer-probe")]
            super::probe::record_cache_push();
            return true;
        }
        #[cfg(feature = "transfer-probe")]
        super::probe::record_eviction(self.inner.slot_bytes);
        false
    }

    pub(crate) fn drop_parked_fiber(&self) {
        if let Some(demand) = self.inner.demand.as_ref() {
            let mut state = lock_unpoisoned(demand);
            state.parked = state.parked.saturating_sub(1);
            #[cfg(feature = "transfer-probe")]
            {
                super::probe::record_cache_hit();
                super::probe::record_eviction(self.inner.slot_bytes);
            }
        }
    }

    pub(crate) fn drop_active_fiber(&self) {
        if let Some(demand) = self.inner.demand.as_ref() {
            let mut state = lock_unpoisoned(demand);
            state.active = state.active.saturating_sub(1);
            #[cfg(feature = "transfer-probe")]
            {
                super::probe::record_active_dec();
                super::probe::record_eviction(self.inner.slot_bytes);
            }
        }
    }

    pub(crate) fn acquire_direct_with_overhead(
        &self,
        process: &ResourceAccount,
        overhead: u64,
    ) -> Result<DirectStackLease, String> {
        let mut state = self.demand_state()?;
        if state.active == self.inner.capacity {
            record_rejection();
            let _check = process.reserve_bytes(overhead)?;
            return Err(crate::RuntimeError::StackPoolExhausted.into());
        }
        let required = overhead + self.inner.slot_bytes as u64;
        if state.direct_parked.as_ref().is_some_and(|charge| {
            charge.amount().bytes == required && process.is_child_of(charge.account())
        }) {
            if let Err(exhaustion) = process.try_add_bytes_local(required) {
                return Err(rejected(crate::RuntimeError::ResourceExhausted(exhaustion)));
            }
            if let Some(tenant_charge) = state.direct_parked.take() {
                state.active += 1;
                return Ok(DirectStackLease::Borrowed {
                    tenant_charge,
                    process: process.clone(),
                    bytes: required,
                });
            }
            process.sub_bytes_local(required);
        }
        if state
            .direct_parked
            .as_ref()
            .is_some_and(|charge| charge.amount().bytes == required)
            && let Some(mut charge) = state.direct_parked.take()
        {
            if let Err(err) = charge.transfer(process) {
                state.direct_parked = Some(charge);
                return Err(rejected(err));
            }
            state.active += 1;
            return Ok(DirectStackLease::Cold(charge));
        }
        if let Some(mut cached) = state.cached.pop() {
            let control = match process.reserve_bytes(overhead) {
                Ok(control) => control,
                Err(err) => {
                    state.cached.push(cached);
                    return Err(rejected(err));
                }
            };
            if let Err(err) = cached.charge.transfer(process) {
                state.cached.push(cached);
                return Err(rejected(err));
            }
            state.active += 1;
            Ok(DirectStackLease::Cached {
                cached,
                _control: control,
            })
        } else {
            let charge = process.reserve_bytes(required).map_err(rejected)?;
            state.active += 1;
            Ok(DirectStackLease::Cold(charge))
        }
    }

    pub(crate) fn release_direct_active_only(&self) {
        if let Some(demand) = self.inner.demand.as_ref() {
            let mut state = lock_unpoisoned(demand);
            state.active = state.active.saturating_sub(1);
        }
    }

    pub(crate) fn try_transfer_to_tenant(&self, charge: &mut Reservation) -> bool {
        self.inner
            .accounting
            .as_ref()
            .is_some_and(|accounting| charge.transfer(&accounting.tenant).is_ok())
    }

    pub(crate) fn release_direct_stack_charge(&self, lease: DirectStackLease) {
        let Some(demand) = self.inner.demand.as_ref() else {
            return;
        };
        let mut state = lock_unpoisoned(demand);
        state.active = state.active.saturating_sub(1);
        match lease {
            DirectStackLease::Cached {
                mut cached,
                _control,
            } => {
                drop(_control);
                if state.cached.len() + state.parked < self.inner.max_cached
                    && let Some(accounting) = self.inner.accounting.as_ref()
                    && cached.charge.transfer(&accounting.tenant).is_ok()
                {
                    push_cached_stack(&mut state, cached, self.inner.page_bytes);
                }
            }
            DirectStackLease::Borrowed {
                tenant_charge,
                process,
                bytes,
            } => {
                process.sub_bytes_local(bytes);
                if state.direct_parked.is_none()
                    && state.cached.len() + state.parked < self.inner.max_cached
                {
                    state.direct_parked = Some(tenant_charge);
                } else {
                    drop(tenant_charge);
                }
            }
            DirectStackLease::Cold(mut charge) => {
                if state.direct_parked.is_none()
                    && state.cached.len() + state.parked < self.inner.max_cached
                {
                    if let Some(accounting) = self.inner.accounting.as_ref()
                        && charge.transfer(&accounting.tenant).is_ok()
                    {
                        state.direct_parked = Some(charge);
                    }
                } else {
                    drop(charge);
                }
            }
        }
    }

    pub(super) fn demand_stats(&self, state: &DemandState) -> StackPoolStats {
        let mapped_bytes =
            (state.active + state.cached.len() + state.parked) * self.inner.slot_bytes;
        let direct_parked_bytes = state
            .direct_parked
            .as_ref()
            .map_or(0, |charge| charge.amount().bytes);
        let accounting_bytes = self
            .inner
            .accounting
            .as_ref()
            .map_or(0, |accounting| accounting.charged_bytes);
        StackPoolStats {
            capacity: self.inner.capacity,
            active: state.active,
            cached: state.cached.len(),
            available: self.inner.capacity.saturating_sub(state.active),
            reserved_bytes: mapped_bytes,
            usable_bytes_per_stack: self.inner.slot_bytes - self.inner.page_bytes,
            guard_bytes_per_stack: self.inner.page_bytes,
            reset_failures: 0,
            charged_bytes: accounting_bytes + mapped_bytes as u64 + direct_parked_bytes,
        }
    }

    pub(super) fn acquire_demand(&self) -> Result<PooledStack, String> {
        self.acquire_demand_with(|| {
            DefaultStack::new(EXECUTION_STACK_BYTES)
                .map_err(|error| format!("allocate on-demand stack: {error}"))
        })
    }

    fn acquire_demand_with(
        &self,
        allocate: impl FnOnce() -> Result<DefaultStack, String>,
    ) -> Result<PooledStack, String> {
        let process = self
            .process
            .as_ref()
            .ok_or("on-demand stack pool must be bound to a process")?;
        let mut state = self.demand_state()?;
        if state.active == self.inner.capacity {
            return Err(rejected(crate::RuntimeError::StackPoolExhausted));
        }
        let CachedStack {
            mapping,
            charge,
            reclaimed,
        } = if let Some(mut cached) = state.cached.pop() {
            if let Err(err) = cached.charge.transfer(process) {
                state.cached.push(cached);
                return Err(rejected(err));
            }
            #[cfg(feature = "transfer-probe")]
            super::probe::record_cache_hit();
            cached
        } else {
            let charge = process
                .reserve(Resources {
                    bytes: self.inner.slot_bytes as u64,
                    ..Resources::default()
                })
                .map_err(rejected)?;
            let mapping = allocate()?;
            if mapping.base().get() - mapping.limit().get() != self.inner.slot_bytes {
                return Err("unexpected on-demand stack mapping size".into());
            }
            #[cfg(feature = "transfer-probe")]
            super::probe::record_fresh_alloc(self.inner.slot_bytes);
            CachedStack {
                mapping,
                charge,
                reclaimed: false,
            }
        };
        if reclaimed {
            reuse_stack_pages(&mapping, self.inner.page_bytes);
        }
        state.active += 1;
        #[cfg(feature = "transfer-probe")]
        super::probe::record_active_inc();
        Ok(PooledStack {
            pool: self.inner.clone(),
            index: 0,
            charge: Some(charge),
            mapping: Some(mapping),
        })
    }
}

impl PooledStack {
    pub(super) fn release_demand(&mut self) {
        let Some(demand) = self.pool.demand.as_ref() else {
            return;
        };
        let mut state = lock_unpoisoned(demand);
        let (Some(mapping), Some(mut charge)) = (self.mapping.take(), self.charge.take()) else {
            return;
        };
        if state.cached.len() + state.parked < self.pool.max_cached
            && let Some(accounting) = self.pool.accounting.as_ref()
            && charge.transfer(&accounting.tenant).is_ok()
        {
            push_cached_stack(
                &mut state,
                CachedStack {
                    mapping,
                    charge,
                    reclaimed: false,
                },
                self.pool.page_bytes,
            );
            state.active = state.active.saturating_sub(1);
            #[cfg(feature = "transfer-probe")]
            super::probe::record_active_dec();
            return;
        }
        drop(mapping);
        drop(charge);
        #[cfg(feature = "transfer-probe")]
        super::probe::record_eviction(self.pool.slot_bytes);
        #[cfg(feature = "transfer-probe")]
        super::probe::record_active_dec();
        state.active = state.active.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping_failure_after_admission_restores_quota_and_retryable_capacity() {
        let limits = Resources {
            bytes: 4 << 20,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();
        let pool = StackPool::new_on_demand(&tenant, 1, 0).unwrap();
        let bound = pool.for_process(&process).unwrap();
        let baseline = runtime.used();
        let stats = pool.stats();
        assert!(
            bound
                .acquire_demand_with(|| {
                    assert_eq!(process.used().bytes, pool.inner.slot_bytes as u64);
                    Err("injected mapping failure".into())
                })
                .is_err()
        );
        assert_eq!(runtime.used(), baseline);
        assert_eq!(pool.stats(), stats);
        let stack = bound.acquire().unwrap();
        assert_eq!(pool.stats().active, 1);
        drop((pool, bound, stack, process, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn non_demand_pool_returns_errors_instead_of_panicking() {
        let limits = Resources {
            bytes: 4 << 20,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();
        let fixed = StackPool::new_accounted(&tenant, 1, 1).unwrap();

        assert!(fixed.allocate_fiber_stack(&process).is_err());
        assert!(fixed.acquire_direct_with_overhead(&process, 64).is_err());
        let mut charge = process.reserve_bytes(64).unwrap();
        assert!(fixed.activate_parked_fiber(&mut charge, &process).is_err());
        assert!(!fixed.park_active_fiber(&mut charge));
        fixed.drop_active_fiber();
        fixed.drop_parked_fiber();
        drop((charge, fixed, process, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn demand_pool_exhaustion_and_unbound_acquire_return_structured_errors() {
        let limits = Resources {
            bytes: 8 << 20,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();
        let pool = StackPool::new_on_demand(&tenant, 1, 1).unwrap();

        // Unbound pool rejects acquire_demand cleanly.
        assert_eq!(
            pool.acquire_demand().err().as_deref(),
            Some("on-demand stack pool must be bound to a process")
        );

        let bound = pool.for_process(&process).unwrap();
        let stack = bound.acquire().unwrap();
        assert_eq!(pool.stats().active, 1);
        assert_eq!(
            bound.acquire().err().as_deref(),
            Some(crate::RuntimeError::StackPoolExhausted.as_str())
        );
        assert_eq!(
            pool.allocate_fiber_stack(&process).err().as_deref(),
            Some(crate::RuntimeError::StackPoolExhausted.as_str())
        );
        assert_eq!(
            pool.acquire_direct_with_overhead(&process, 64)
                .err()
                .as_deref(),
            Some(crate::RuntimeError::StackPoolExhausted.as_str())
        );

        // Drop stack into cache, then fail transfer into a starved process and confirm cached stack is preserved.
        drop(stack);
        assert_eq!(pool.stats().cached, 1);
        let tiny_process = tenant
            .process_accounted(Resources {
                bytes: 64,
                ..Resources::default()
            })
            .unwrap();
        assert!(pool.allocate_fiber_stack(&tiny_process).is_err());
        assert_eq!(pool.stats().cached, 1);

        // Subsequent acquisition by a well-funded process reuses the preserved cached stack cleanly.
        let (_fiber_stack, fiber_charge) = pool.allocate_fiber_stack(&process).unwrap();
        assert_eq!(pool.stats().active, 1);
        assert_eq!(pool.stats().cached, 0);
        pool.drop_active_fiber();
        drop((
            fiber_charge,
            _fiber_stack,
            bound,
            tiny_process,
            process,
            pool,
            tenant,
        ));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[cfg(feature = "transfer-probe")]
    #[test]
    fn demand_stack_pool_probe_records_burst_cache_reclaim_and_reborrow() {
        let limits = Resources {
            bytes: 32 << 20,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();
        let pool = StackPool::new_on_demand(&tenant, 64, 2).unwrap();
        let bound = pool.for_process(&process).unwrap();
        let before = crate::stack_pool_probe_stats();

        // Cycle 1: burst 8 concurrent stacks, then drop all -> caches 2, evicts 6, reclaims 1 cached stack's pages.
        let burst: Vec<_> = (0..8).map(|_| bound.acquire().unwrap()).collect();
        assert_eq!(pool.stats().active, 8);
        drop(burst);
        assert_eq!(pool.stats().active, 0);
        assert_eq!(pool.stats().cached, 2);

        // Cycle 2: re-borrow 2 cached stacks and measure latency.
        let t0 = std::time::Instant::now();
        let s1 = bound.acquire().unwrap();
        let s2 = bound.acquire().unwrap();
        let reborrow_ns = t0.elapsed().as_nanos();
        drop((s1, s2));

        let after = crate::stack_pool_probe_stats();
        assert!(after.peak_active >= 8);
        assert!(after.cache_hits.saturating_sub(before.cache_hits) >= 2);
        assert!(after.evictions.saturating_sub(before.evictions) >= 6);
        assert!(after.page_reclaims.saturating_sub(before.page_reclaims) >= 2);
        eprintln!(
            "stack_pool_probe: peak_active={} cached={} reserved={}B hits={} fresh={} evictions={} reclaims={}({}B) reborrow_2_ns={}",
            after.peak_active,
            pool.stats().cached,
            pool.stats().reserved_bytes,
            after.cache_hits - before.cache_hits,
            after.fresh_allocs - before.fresh_allocs,
            after.evictions - before.evictions,
            after.page_reclaims - before.page_reclaims,
            after.page_reclaim_bytes - before.page_reclaim_bytes,
            reborrow_ns,
        );
        drop((bound, pool, process, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}
