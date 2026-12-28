use super::prepared::new_reusable_coroutine;
use super::*;

pub(super) struct FiberStart {
    pub(super) entry: ScalarEntry,
    pub(super) state: i64,
    pub(super) arguments: *const i64,
    pub(super) argument_count: usize,
    pub(super) max_steps: u64,
    pub(super) slice_remaining: Option<u64>,
    pub(super) cancellation: *const crate::control_flag::FlagWord,
    pub(super) heap: Option<Box<AotHeap>>,
    pub(super) effects_enabled: bool,
    pub(super) inline: Option<crate::scheduler::EffectSendTarget>,
    pub(super) payload: Option<crate::scheduler::BoxedEnvelopePayload>,
    pub(super) module: Option<ScalarModule>,
    pub(super) handler_index: usize,
}

pub(super) enum FiberCommand {
    Start(FiberStart),
    Run(u64),
    Effect(u32, i64, Option<Box<[u8]>>, u64),
    Cancel,
    Shutdown,
}

pub(super) enum FiberEvent {
    Primed,
    Suspended(Checkpoint),
    Complete {
        status: u32,
        output: ScalarOutput,
        heap: Option<Box<AotHeap>>,
        checkpoint: Checkpoint,
        fault_stack: FaultStack,
    },
}

pub(super) struct ReusableControl<'scope> {
    pub(super) yielder: &'scope Yielder<FiberCommand, FiberEvent>,
    pub(super) preemption: &'scope PreemptionToken,
    /// Lock-free send context for `EFFECT_SELF_PID` / `EFFECT_SEND_SELF` /
    /// `EFFECT_SEND`; `None` (e.g. outside the scheduler) keeps the
    /// suspend-to-scheduler path. The borrow lives in the coroutine frame, so
    /// it stays valid across suspensions of this invocation.
    pub(super) inline: Option<&'scope crate::scheduler::EffectSendTarget>,
    /// `max_steps` of the current invocation; inline sends charge it to the
    /// delivered envelope exactly like the suspended effect path.
    pub(super) budget: u64,
}

pub(super) struct ParkedFiber {
    pub(super) coroutine: Option<ReusableCoroutine>,
    pub(super) stack_charge: Option<Reservation>,
    pub(super) pool: StackPool,
}

impl Drop for ParkedFiber {
    fn drop(&mut self) {
        if let Some(mut coroutine) = self.coroutine.take() {
            if coroutine.started()
                && !coroutine.done()
                && !matches!(
                    coroutine.resume(FiberCommand::Shutdown),
                    CoroutineResult::Return(())
                )
            {
                std::process::abort();
            }
            self.pool.drop_parked_fiber();
        }
    }
}

pub(super) struct ActiveReusableFiber {
    pub(super) coroutine: Option<ReusableCoroutine>,
    pub(super) stack_charge: Option<Reservation>,
    pub(super) pool: StackPool,
    pub(super) _cancellation: Option<CancellationToken>,
}

impl Drop for ActiveReusableFiber {
    fn drop(&mut self) {
        if let Some(mut coroutine) = self.coroutine.take() {
            let cancellation = self._cancellation.take();
            if cancellation.is_some()
                && coroutine.started()
                && !coroutine.done()
                && !matches!(
                    coroutine.resume(FiberCommand::Cancel),
                    CoroutineResult::Yield(FiberEvent::Complete { .. })
                )
            {
                std::process::abort();
            }
            drop(cancellation);
            if coroutine.started()
                && !coroutine.done()
                && !matches!(
                    coroutine.resume(FiberCommand::Shutdown),
                    CoroutineResult::Return(())
                )
            {
                std::process::abort();
            }
            self.pool.drop_active_fiber();
        }
    }
}

pub(crate) struct WorkerFibers {
    pub(super) pool: StackPool,
    pub(super) preemption: PreemptionToken,
    pub(super) slots: [Option<ParkedFiber>; 2],
    pub(super) direct_parked: Option<Reservation>,
    pub(super) limit: usize,
    pub(super) native_stack_limit: usize,
}

pub(crate) struct PreparedDirect {
    pub(super) stack_lease: Option<(StackPool, crate::stack_pool::DirectStackLease)>,
    pub(super) fast_borrowed: Option<(Reservation, u64)>,
    pub(super) native_stack_limit: usize,
}

impl Drop for PreparedDirect {
    fn drop(&mut self) {
        debug_assert!(
            self.fast_borrowed.is_none(),
            "PreparedDirect fast_borrowed must be released explicitly"
        );
        if let Some((pool, lease)) = self.stack_lease.take() {
            pool.release_direct_stack_charge(lease);
        }
    }
}

pub(crate) struct PreparedFiber {
    pub(super) active: ActiveReusableFiber,
    pub(super) control_charge: Option<Reservation>,
}

impl WorkerFibers {
    pub(crate) fn new(
        pool: &StackPool,
        preemption: &PreemptionToken,
        native_stack_limit: usize,
    ) -> Self {
        Self {
            pool: pool.clone(),
            preemption: preemption.clone(),
            slots: [None, None],
            direct_parked: None,
            limit: pool.max_cached_slots().min(2),
            native_stack_limit,
        }
    }

    #[inline]
    pub(crate) fn can_run_direct_parts(
        &self,
        module: &ScalarModule,
        heap: Option<&AotHeap>,
        handler_index: usize,
        max_steps: u64,
        slice_steps: u64,
        yield_observed: bool,
    ) -> bool {
        !yield_observed
            && self.native_stack_limit != 0
            && self.preemption.flag.load(Ordering::Relaxed) == 0
            && module
                .direct_max_steps(handler_index, heap)
                .is_some_and(|bound| bound <= max_steps && bound <= slice_steps)
    }

    pub(crate) fn prepare_direct_parts(
        &mut self,
        failed: bool,
        process_account: &ResourceAccount,
    ) -> Result<PreparedDirect, String> {
        if failed {
            return Err(crate::RuntimeError::ProcessFailed.into());
        }
        if process_account.level() != ResourceLevel::Process {
            return Err(crate::RuntimeError::StackPoolUnbound.into());
        }
        if let Some(bytes) = self.direct_parked.as_ref().and_then(|charge| {
            process_account
                .is_child_of(charge.account())
                .then(|| charge.amount().bytes)
        }) {
            if let Err(exhaustion) = process_account.try_add_bytes_local(bytes) {
                return Err(crate::RuntimeError::ResourceExhausted(exhaustion).into());
            }
            let tenant_charge = self.direct_parked.take().expect("direct_parked checked");
            return Ok(PreparedDirect {
                stack_lease: None,
                fast_borrowed: Some((tenant_charge, bytes)),
                native_stack_limit: self.native_stack_limit,
            });
        }
        let lease = self
            .pool
            .acquire_direct_with_overhead(process_account, INVOCATION_OVERHEAD)?;
        Ok(PreparedDirect {
            stack_lease: Some((self.pool.clone(), lease)),
            fast_borrowed: None,
            native_stack_limit: self.native_stack_limit,
        })
    }

    #[inline]
    pub(crate) fn can_run_fast(
        handler: &HandlerId,
        _lists: &ListPayload,
        _bytes: &BytePayload,
    ) -> bool {
        handler.fast_meta().fast_scalar()
    }

    pub(crate) fn prepare(
        &mut self,
        process: &ScalarProcess,
        process_account: &ResourceAccount,
    ) -> Result<PreparedFiber, String> {
        if process.failed {
            return Err(crate::RuntimeError::ProcessFailed.into());
        }
        if process_account.level() != ResourceLevel::Process {
            return Err(crate::RuntimeError::StackPoolUnbound.into());
        }
        for slot in &mut self.slots[..self.limit] {
            if let Some(mut parked) = slot.take() {
                let Some(charge_ref) = parked.stack_charge.as_mut() else {
                    *slot = Some(parked);
                    return Err("parked fiber is missing stack charge".into());
                };
                match self.pool.activate_parked_fiber(charge_ref, process_account) {
                    Ok(()) => {
                        let (Some(coroutine), Some(stack_charge)) =
                            (parked.coroutine.take(), parked.stack_charge.take())
                        else {
                            return Err(
                                "activated parked fiber is missing coroutine or stack charge"
                                    .into(),
                            );
                        };
                        return Ok(PreparedFiber {
                            active: ActiveReusableFiber {
                                coroutine: Some(coroutine),
                                stack_charge: Some(stack_charge),
                                pool: self.pool.clone(),
                                _cancellation: None,
                            },
                            control_charge: None,
                        });
                    }
                    Err(error) => {
                        *slot = Some(parked);
                        return Err(error);
                    }
                }
            }
        }
        // A cold fiber has no parked charge to reuse, so the invocation
        // overhead is a standalone reservation; on completion it merges into
        // `stack_charge` (see `recycle`) and amortizes away for warm fibers.
        let control_charge = Some(process_account.reserve(Resources {
            bytes: INVOCATION_OVERHEAD,
            ..Resources::default()
        })?);
        let (stack, stack_charge) = self.pool.allocate_fiber_stack(process_account)?;
        let coroutine = new_reusable_coroutine(stack, self.preemption.clone());
        Ok(PreparedFiber {
            active: ActiveReusableFiber {
                coroutine: Some(coroutine),
                stack_charge: Some(stack_charge),
                pool: self.pool.clone(),
                _cancellation: None,
            },
            control_charge,
        })
    }

    pub(super) fn recycle(
        &mut self,
        mut coroutine: ReusableCoroutine,
        mut stack_charge: Reservation,
        pool: StackPool,
    ) {
        if self.limit > 0 && pool.park_active_fiber(&mut stack_charge) {
            for slot in &mut self.slots[..self.limit] {
                if slot.is_none() {
                    *slot = Some(ParkedFiber {
                        coroutine: Some(coroutine),
                        stack_charge: Some(stack_charge),
                        pool,
                    });
                    return;
                }
            }
            drop(ParkedFiber {
                coroutine: Some(coroutine),
                stack_charge: Some(stack_charge),
                pool,
            });
            return;
        }
        if self.limit == 0 {
            pool.drop_active_fiber();
        }
        if coroutine.started()
            && !coroutine.done()
            && !matches!(
                coroutine.resume(FiberCommand::Shutdown),
                CoroutineResult::Return(())
            )
        {
            std::process::abort();
        }
    }
}
