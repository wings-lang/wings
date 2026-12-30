mod fast;
mod lifecycle;
mod rollback;
mod worker;
pub use worker::LocalWorker;
use worker::{Turn, Worker};

use fast::run_fast_claim;
use lifecycle::{FinishContext, finish, finish_claimed_process, finish_process, start};
use rollback::rollback_failed_start;

use super::locks::LockPhase;
use super::ready::{WAKE_GLOBAL_BIT, WakeSignal};
use super::*;
use crate::execution::{PreparedDirect, WorkerFibers};
use crate::latency::SliceSampler;
use crate::timer::SharedTimerHandle;
use crate::{ExecutionStatus, PreemptionToken, RequestOutcome, ScalarProcess, ScalarTask};
use std::collections::VecDeque;

const MIN_SPIN_WINDOW: Duration = Duration::from_micros(25);
const INITIAL_SPIN_WINDOW: Duration = Duration::from_micros(60);
const PEER_SPIN_WINDOW: Duration = Duration::from_micros(25);
const MAX_SOLO_SPIN_WINDOW: Duration = Duration::from_micros(1500);
const SOLO_SPIN_GROW_STEP: Duration = Duration::from_micros(250);
const SOLO_SPIN_DECAY_IDLE: Duration = Duration::from_micros(3000);
const IDLE_PARK_TIMEOUT: Duration = Duration::from_millis(50);
const SIBLING_BATCH_THRESHOLD: usize = 4;
const MAX_BACKLOG_BATCH: usize = 64;

pub(super) struct Running {
    pid: SchedulerPid,
    task: ScalarTask,
    mailbox: SharedMailbox,
    handler: usize,
    max_steps: u64,
    reply: Reply,
    snapshot_published: bool,
    _charge: crate::resources::EnvelopeCharge,
}

struct Claim {
    image: super::mailbox::ClaimedImage,
    message: Envelope,
    mailbox: SharedMailbox,
}

pub(super) struct AcquiredActor {
    pub(super) image: super::mailbox::ClaimedImage,
    pub(super) mailbox: SharedMailbox,
}

struct WorkerExit(Arc<Shared>);

impl Drop for WorkerExit {
    fn drop(&mut self) {
        self.0.close();
    }
}

fn map_outcome(result: Result<ExecutionStatus, String>) -> Result<Option<RequestOutcome>, String> {
    match result {
        Ok(ExecutionStatus::Suspended) => unreachable!(),
        Ok(ExecutionStatus::Complete(reply)) => Ok(reply.map(RequestOutcome::Reply)),
        Ok(ExecutionStatus::CompleteList(reply)) => Ok(Some(RequestOutcome::ReplyList(reply))),
        Ok(ExecutionStatus::CompleteTypedList(reply)) => {
            Ok(Some(RequestOutcome::ReplyTypedList(reply)))
        }
        Ok(ExecutionStatus::CompleteBytes(reply)) => Ok(Some(RequestOutcome::ReplyBytes(reply))),
        Ok(ExecutionStatus::CompleteString(reply)) => Ok(Some(RequestOutcome::ReplyString(reply))),
        Ok(ExecutionStatus::CompleteRecord(reply)) => Ok(Some(RequestOutcome::ReplyRecord(reply))),
        Err(error) => Err(error),
    }
}

impl Shared {
    pub(super) fn push_stealable_suspended(&self, running: run::Running, from_worker: usize) {
        let queue = self
            .suspended_steal
            .get(from_worker)
            .unwrap_or(&self.suspended_steal[0]);
        let mut queue = queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.push_back(running);
        self.suspended_steal_count.fetch_add(1, Ordering::Release);
        self.run_queues.dec_active(from_worker);
        drop(queue);
        self.run_queues.changed.wake_one_other(1u32 << from_worker);
    }

    pub(super) fn try_steal_suspended(&self, worker: usize) -> Option<run::Running> {
        if self.suspended_steal_count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let len = self.suspended_steal.len();
        for offset in 0..len {
            let victim = (worker + offset) % len;
            let mut queue = self.suspended_steal[victim]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(running) = queue.pop_front() {
                self.run_queues.inc_active(worker);
                self.suspended_steal_count.fetch_sub(1, Ordering::Release);
                return Some(running);
            }
        }
        None
    }

    pub(super) fn active_for_drain(&self) -> usize {
        let suspended: usize = self
            .suspended_steal
            .iter()
            .map(|queue| queue.lock().unwrap_or_else(|err| err.into_inner()).len())
            .sum();
        self.run_queues.total_active() + suspended
    }

    #[inline]
    pub(super) fn has_stealable_suspended(&self) -> bool {
        self.suspended_steal_count.load(Ordering::Acquire) > 0
    }
}

pub(super) fn worker(
    shared: Arc<Shared>,
    index: usize,
    preemption: PreemptionToken,
    timer: SharedTimerHandle,
    ready: mpsc::SyncSender<Result<(), String>>,
    stack_check: fn(usize) -> Result<(), &'static str>,
) {
    let _cpu = shared
        .lock_observations
        .get(index)
        .map(|observer| observer.cpu.begin());
    crate::profiler::init_from_env();
    let _exit = WorkerExit(shared.clone());
    // SAFETY: `shared` is owned by this function frame and outlives `_gc_scope`.
    let _gc_scope = unsafe { crate::latency::GcPauseScope::enter(&shared.latency.gc_pause) };
    let _reaper = crate::heap::ReaperScope::enter(&shared.hamt_reaper);
    shared.run_queues.changed.register(index);
    let mut worker = match Worker::new(shared.clone(), index, preemption, timer, stack_check) {
        Ok(worker) => {
            let _ = ready.send(Ok(()));
            worker
        }
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    // `hot` marks that work ran since the last park attempt; the spin deadline
    // is computed lazily when the loop actually goes idle so the per-message
    // path does not pay a clock read. `spin_window` adapts BEAM-style between
    // `MIN_SPIN_WINDOW` (idle) and `MAX_SPIN_WINDOW` (steady medium traffic).
    let max_spin = shared.config.max_spin.min(MAX_SOLO_SPIN_WINDOW);
    let min_spin = MIN_SPIN_WINDOW.min(max_spin);
    let mut spin_window = INITIAL_SPIN_WINDOW.min(max_spin);
    let watch = (1u32 << index) | WAKE_GLOBAL_BIT;
    loop {
        let attempted = match worker.turn(MAX_BACKLOG_BATCH) {
            Turn::Progress => continue,
            Turn::Closed => break,
            Turn::Idle { attempted } => attempted,
        };
        let bit = 1u32 << index;
        if !attempted && worker.hot && !spin_window.is_zero() {
            crate::allocator::flush_current_thread_stats();
            let mut solo = shared.run_queues.is_solo_awake(index);
            // Lower-index workers (`index < 4`) form the compact active prefix
            // that absorbs bursts without park/unpark churn; higher-index
            // overflow workers park immediately once their queue drains so they
            // don't burn cores or fragment actor affinity under moderate traffic.
            let window = if solo {
                spin_window
            } else if index < 4 {
                PEER_SPIN_WINDOW.min(spin_window)
            } else {
                Duration::ZERO
            };
            if window.is_zero() {
                worker.hot = false;
            } else {
                let spin_start = Instant::now();
                let Some(mut spin_deadline) = spin_start.checked_add(window) else {
                    worker.hot = false;
                    continue;
                };
                let has_ready_work = || {
                    !shared.run_queues.is_empty(index)
                        || {
                            let m = shared.run_queues.ready_mask.load(Ordering::Acquire);
                            (m & WAKE_GLOBAL_BIT) != 0
                                || ((m & !watch) != 0 && shared.run_queues.has_stealable(index))
                        }
                        || shared.has_stealable_suspended()
                        || shared.hamt_reaper.has_pending()
                };
                let mut now = spin_start;
                let mut backoff = super::locks::Backoff::new();
                while !has_ready_work() && !shared.run_queues.timer_due_at(now) {
                    for _ in 0..8 {
                        if has_ready_work() || shared.run_queues.timer_due_at(now) {
                            break;
                        }
                        backoff.spin();
                    }
                    if has_ready_work() {
                        break;
                    }
                    now = Instant::now();
                    if shared.run_queues.timer_due_at(now) {
                        break;
                    }
                    if solo && !shared.run_queues.is_solo_awake(index) {
                        solo = false;
                        if let Some(peer_deadline) = spin_start.checked_add(PEER_SPIN_WINDOW) {
                            spin_deadline = spin_deadline.min(peer_deadline);
                        }
                    }
                    if now >= spin_deadline {
                        worker.hot = false;
                        break;
                    }
                }
                if has_ready_work() || shared.run_queues.timer_due_at(now) {
                    continue;
                }
            }
        }
        shared.run_queues.changed.mark_parked(bit);
        // The park/unpark protocol is a Dekker pair: producers only unpark a
        // worker they observe as parked, so after marking this worker parked
        // the queues must be re-checked unconditionally. A failed start leaves
        // `attempted` set even though no progress was made, and gating this
        // recheck on it could strand a ready message behind the idle timeout.
        let (should_break, sleep_duration) = if !shared.run_queues.is_empty_seqcst(index)
            || (shared.run_queues.ready_mask.load(Ordering::SeqCst) & watch) != 0
            || shared.run_queues.has_stealable(index)
            || shared.has_stealable_suspended()
            || shared.hamt_reaper.has_pending_seqcst()
        {
            (false, None)
        } else if !shared.run_queues.closed.load(Ordering::SeqCst) {
            match shared.run_queues.next_timer_wait(IDLE_PARK_TIMEOUT) {
                Some(wait) => (false, Some(wait)),
                None => (false, None),
            }
        } else {
            let mut state = shared.lock();
            if state.closed && worker.local.is_empty() && !shared.has_stealable_suspended() {
                shared.publish_signal(&mut state);
                (true, None)
            } else {
                let sleep = state
                    .should_park(index, false, attempted)
                    .then(|| shared.next_park_timeout(IDLE_PARK_TIMEOUT));
                shared.publish_signal(&mut state);
                (false, sleep)
            }
        };
        if should_break {
            shared.run_queues.changed.clear_parked(bit);
            break;
        }
        if let Some(mut duration) = sleep_duration.filter(|d| !d.is_zero()) {
            crate::allocator::flush_current_thread_stats();
            let park_start = Instant::now();
            loop {
                std::thread::park_timeout(duration);
                let woke_for_work = !shared.run_queues.is_empty(index)
                    || (shared.run_queues.ready_mask.load(Ordering::Acquire) & watch) != 0
                    || shared.run_queues.has_stealable(index)
                    || shared.has_stealable_suspended()
                    || shared.hamt_reaper.has_pending()
                    || shared.run_queues.timer_due()
                    || shared.run_queues.closed.load(Ordering::Acquire);
                if woke_for_work || attempted {
                    let parked = park_start.elapsed();
                    if woke_for_work && parked < max_spin {
                        spin_window = spin_window
                            .saturating_add(SOLO_SPIN_GROW_STEP)
                            .min(max_spin);
                    } else if parked >= SOLO_SPIN_DECAY_IDLE {
                        spin_window = (spin_window / 2).max(min_spin);
                    }
                    break;
                }
                // Fallback timeout with no work: decay spin window, return any
                // warm cached stack pages to the OS, rearm our wake bit so a
                // future producer can summon us, and stay parked without
                // clearing `parked_mask` so we never disturb a solo-awake
                // sibling worker.
                worker.reclaim_idle_memory();
                if shared.run_queues.changed.rearm_parked(bit)
                    && (!shared.run_queues.is_empty_seqcst(index)
                        || (shared.run_queues.ready_mask.load(Ordering::SeqCst) & watch) != 0
                        || shared.run_queues.has_stealable(index)
                        || shared.has_stealable_suspended()
                        || shared.hamt_reaper.has_pending_seqcst()
                        || shared.run_queues.closed.load(Ordering::SeqCst))
                {
                    break;
                }
                if shared.run_queues.closed.load(Ordering::Acquire) {
                    break;
                }
                spin_window = (spin_window / 2).max(min_spin);
                match shared.run_queues.next_timer_wait(IDLE_PARK_TIMEOUT) {
                    Some(next) if !next.is_zero() => duration = next,
                    _ => break,
                }
            }
        }
        shared.run_queues.changed.clear_parked(bit);
    }
}

/// Per-worker mutable execution context passed into active-slice and
/// fast-claim runners to avoid repeating worker-local references.
pub(super) struct WorkerRunCtx<'a> {
    pub(super) shared: &'a Arc<Shared>,
    pub(super) index: usize,
    pub(super) pool: &'a StackPool,
    pub(super) timer: &'a SharedTimerHandle,
    pub(super) fibers: &'a mut WorkerFibers,
    pub(super) local: &'a mut VecDeque<Running>,
    pub(super) sampler: &'a mut SliceSampler,
}

/// Actor metadata needed to dispatch a suspended task's pending effect.
pub(super) struct SuspendedEffectTarget<'a> {
    pub(super) pid: SchedulerPid,
    pub(super) mailbox: &'a SharedMailbox,
    pub(super) handler: usize,
    pub(super) max_steps: u64,
    pub(super) reply: &'a mut Reply,
}

pub(super) struct SuspendedFastStep {
    pub(super) pid: SchedulerPid,
    pub(super) mailbox: SharedMailbox,
    pub(super) handler: usize,
    pub(super) max_steps: u64,
    pub(super) reply: Reply,
    pub(super) raw_charge: (u32, u64, bool),
    pub(super) started_at: Option<Instant>,
    pub(super) returned_at: Option<Instant>,
}

pub(super) fn park_suspended_fast_step(
    ctx: &mut WorkerRunCtx<'_>,
    mut task: ScalarTask,
    step: SuspendedFastStep,
) {
    let SuspendedFastStep {
        pid,
        mailbox,
        handler,
        max_steps,
        mut reply,
        raw_charge,
        started_at,
        returned_at,
    } = step;
    if let (Some(started_at), Some(returned_at)) = (started_at, returned_at) {
        let suspended_status = Ok(ExecutionStatus::Suspended);
        ctx.shared.slice_observations[ctx.index].record(
            pid,
            ctx.index,
            started_at,
            returned_at,
            &suspended_status,
        );
    }
    if let Some(observer) = ctx.shared.observations.get(ctx.index) {
        observer.record(pid, ctx.index);
    }
    dispatch_suspended_effect(
        ctx,
        SuspendedEffectTarget {
            pid,
            mailbox: &mailbox,
            handler,
            max_steps,
            reply: &mut reply,
        },
        &mut task,
    );
    let snapshot = task.snapshot();
    mailbox.set_live_execution(snapshot);
    mailbox.exec_lock().set_execution(snapshot);
    let charge = crate::resources::EnvelopeCharge::from_raw(
        &mailbox.inner.account,
        raw_charge.0,
        raw_charge.1 != 0,
        raw_charge.2,
    );
    ctx.local.push_back(Running {
        pid,
        task,
        mailbox,
        handler,
        max_steps,
        reply,
        snapshot_published: true,
        _charge: charge,
    });
}

/// Dispatches a suspended task's pending effect (if any) and acknowledges the
/// result back onto `task`. Shared between `run_active_slice` and `run_fast_claim`.
pub(super) fn dispatch_suspended_effect(
    ctx: &WorkerRunCtx<'_>,
    target: SuspendedEffectTarget<'_>,
    task: &mut ScalarTask,
) {
    let SuspendedEffectTarget {
        pid,
        mailbox,
        handler,
        max_steps,
        reply,
    } = target;
    let shared = ctx.shared;
    if let Some(effect) = task.take_effect() {
        #[cfg(feature = "transfer-probe")]
        crate::stack_pool::probe::record_effect_suspend();
        match effect.operation.op {
            wings_abi::EffectOp::Hostcall => match shared.execute_hostcall(pid, effect) {
                Ok(bytes) => {
                    task.acknowledge_effect_bytes(wings_abi::STATUS_OK, bytes);
                }
                Err(status) => task.acknowledge_effect(status, 0),
            },
            wings_abi::EffectOp::AsyncHostcall => {
                let (status, req_id) = shared.execute_async_hostcall(pid, effect, max_steps);
                task.acknowledge_effect(status, req_id);
            }
            wings_abi::EffectOp::DeferReply => {
                let (status, cap) = shared.defer_active_reply(pid, mailbox, handler, reply);
                task.acknowledge_effect(status, cap);
            }
            wings_abi::EffectOp::CompleteReply => {
                let (status, ok) = shared.complete_deferred_reply(
                    pid,
                    mailbox,
                    Some(ctx.index),
                    effect.target,
                    deferred_replies::DeferredReplyPayload {
                        arguments: effect.arguments.as_slice(),
                        lists: effect.lists,
                        bytes: effect.bytes,
                        record: effect.record,
                    },
                );
                task.acknowledge_effect(status, ok);
            }
            wings_abi::EffectOp::SendSelf
            | wings_abi::EffectOp::SelfPid
            | wings_abi::EffectOp::SpawnSelf
            | wings_abi::EffectOp::Send
            | wings_abi::EffectOp::Request
            | wings_abi::EffectOp::CancelRequest
            | wings_abi::EffectOp::SpawnActor
            | wings_abi::EffectOp::SendActor
            | wings_abi::EffectOp::RequestActor
            | wings_abi::EffectOp::SendAfterSelf
            | wings_abi::EffectOp::SendAfter
            | wings_abi::EffectOp::SendAfterActor
            | wings_abi::EffectOp::Monitor
            | wings_abi::EffectOp::SuperviseSpawn
            | wings_abi::EffectOp::SuperviseChildPid
            | wings_abi::EffectOp::StopSelf
            | wings_abi::EffectOp::SuperviseStartDynamic
            | wings_abi::EffectOp::SuperviseStopDynamic
            | wings_abi::EffectOp::SuperviseDynamicCount
            | wings_abi::EffectOp::CancelTimer
            | wings_abi::EffectOp::Demonitor => {
                let (status, value) = shared.effect(pid, effect, max_steps, ctx.pool);
                task.acknowledge_effect(status, value);
            }
        }
    } else {
        #[cfg(feature = "transfer-probe")]
        crate::stack_pool::probe::record_preemption_suspend();
    }
}

fn run_active_slice(
    ctx: &mut WorkerRunCtx<'_>,
    mut active: Running,
    allow_continue: bool,
) -> Option<Claim> {
    let shared = ctx.shared;
    let index = ctx.index;
    match ctx.timer.arm_after(shared.config.quantum) {
        Ok(()) => {
            let sampled = ctx.sampler.sample().then(Instant::now);
            let started_at = shared.slice_observations.get(index).map(|_| Instant::now());
            #[cfg(feature = "transfer-probe")]
            crate::stack_pool::probe::record_fiber_resume();
            let result = active
                .task
                .resume_with_fibers(shared.config.slice_steps, ctx.fibers);
            if let Some(sampled) = sampled {
                let elapsed = sampled.elapsed();
                shared.run_queues.observe_slice(index, elapsed);
                shared.latency.execution_slice.record(elapsed);
                shared.handler_latency.record(
                    index,
                    &active.mailbox.inner.module,
                    active.handler,
                    elapsed,
                );
            }
            if let Some(started_at) = started_at {
                shared.slice_observations[index].record(
                    active.pid,
                    index,
                    started_at,
                    Instant::now(),
                    &result,
                );
            }
            if let Some(observer) = shared.observations.get(index) {
                observer.record(active.pid, index);
            }
            ctx.timer.disarm();
            if matches!(result, Ok(ExecutionStatus::Suspended)) {
                dispatch_suspended_effect(
                    ctx,
                    SuspendedEffectTarget {
                        pid: active.pid,
                        mailbox: &active.mailbox,
                        handler: active.handler,
                        max_steps: active.max_steps,
                        reply: &mut active.reply,
                    },
                    &mut active.task,
                );
                let snapshot = active.task.snapshot();
                active.mailbox.set_live_execution(snapshot);
                if !active.snapshot_published {
                    active.mailbox.exec_lock().set_execution(snapshot);
                    active.snapshot_published = true;
                }
                if shared.config.workers > 1 && !ctx.local.is_empty() {
                    shared.push_stealable_suspended(active, index);
                } else {
                    ctx.local.push_back(active);
                }
                None
            } else {
                finish(shared, index, active, map_outcome(result), allow_continue)
            }
        }
        Err(_) => finish(
            shared,
            index,
            active,
            Err(crate::RuntimeError::TimerFailure.into()),
            allow_continue,
        ),
    }
}
