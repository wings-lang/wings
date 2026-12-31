//! P2-2: Actor Runtime Deterministic Simulation & Fault Injection (`DST + Shrink`).
//!
//! Drives real `SchedulerSupervisor` + `Scheduler` instances through randomized
//! sequences of spawn, supervised restarts, preemptive yields, timers, peer asks,
//! cancellations, monitors, uncommitted dirty-state failures, stops, and
//! three-level quota/OOM spikes, asserting strict runtime invariants and exact
//! virtual-time replay.

mod actors;
mod shrink;

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use super::*;
use crate::{MessageValue, RestartPolicy, SchedulerChildId};
use actors::{DIRTY_SENTINEL, dst_actor_module, take_down_count, take_replies};
use shrink::{DST_SLOTS, DstOp, PressureLevel, generate_scenario, shrink_ops};

enum SlotEntry {
    Plain(SchedulerPid),
    Supervised {
        child: SchedulerChildId,
        pid: SchedulerPid,
    },
}

impl SlotEntry {
    fn pid(&self) -> SchedulerPid {
        match self {
            Self::Plain(pid) | Self::Supervised { pid, .. } => *pid,
        }
    }
}

struct AcceptedAsk {
    caller_pid: SchedulerPid,
    req_cap: i64,
}

struct AcceptedMonitor {
    watcher_cap: i64,
    target_cap: i64,
}

struct DstSummary {
    final_states: Vec<Option<i64>>,
    trace: Option<DeterministicTrace>,
}

fn dst_limits() -> Resources {
    Resources {
        bytes: 64 << 20,
        processes: 32,
        messages: 96,
        requests: 48,
    }
}

fn poll_supervisor(
    supervisor: &mut SchedulerSupervisor,
    slots: &mut [Option<SlotEntry>],
    retired_pids: &mut HashSet<SchedulerPid>,
) {
    while let Some(ev) = supervisor.poll() {
        apply_supervisor_event(ev, slots, retired_pids);
    }
}

fn apply_supervisor_event(
    ev: SchedulerSupervisorEvent,
    slots: &mut [Option<SlotEntry>],
    retired_pids: &mut HashSet<SchedulerPid>,
) {
    for slot in slots.iter_mut() {
        if let Some(SlotEntry::Supervised { child, pid }) = slot
            && *child == ev.child
        {
            retired_pids.insert(*pid);
            match ev.restart {
                SchedulerRestartStatus::Restarted(new_pid) => *pid = new_pid,
                _ => *slot = None,
            }
        }
    }
}

fn sync_supervisor_restarts(
    handle: &SchedulerHandle,
    supervisor: &mut SchedulerSupervisor,
    slots: &mut [Option<SlotEntry>],
    retired_pids: &mut HashSet<SchedulerPid>,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        poll_supervisor(supervisor, slots, retired_pids);
        let pending_retired = slots.iter().any(|slot| {
            matches!(slot, Some(SlotEntry::Supervised { pid, .. }) if handle.snapshot(*pid).is_err())
        });
        if !pending_retired || std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::yield_now();
    }
}

fn reserve_quota_spike(
    account: &ResourceAccount,
    tight_messages: bool,
    tight_requests: bool,
    tight_bytes: bool,
    held: &mut Vec<Reservation>,
) {
    let limit = account.limit();
    let used = account.used();
    let reserve_msgs = if tight_messages {
        limit
            .messages
            .saturating_sub(used.messages)
            .saturating_sub(1)
    } else {
        0
    };
    let reserve_reqs = if tight_requests {
        limit
            .requests
            .saturating_sub(used.requests)
            .saturating_sub(1)
    } else {
        0
    };
    let reserve_bytes = if tight_bytes {
        limit
            .bytes
            .saturating_sub(used.bytes)
            .saturating_sub(256 << 10)
    } else {
        0
    };
    if let Ok(res) = account.reserve(Resources {
        bytes: reserve_bytes,
        processes: 0,
        messages: reserve_msgs,
        requests: reserve_reqs,
    }) {
        held.push(res);
    }
}

fn run_dst_scenario(
    ops: &[DstOp],
    workers: usize,
    virtual_time: bool,
    trace_capacity: usize,
) -> Result<DstSummary, String> {
    let limits = dst_limits();
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits)?;
    let config = SchedulerConfig {
        workers,
        capacity: 16,
        requests: 32,
        slice_steps: 4,
        max_timers: 64,
        max_monitors: 64,
        virtual_time,
        trace_capacity,
        ..SchedulerConfig::default()
    };
    let mut supervisor = SchedulerSupervisor::new(&tenant, config)?;
    let handle = supervisor.handle();
    let module = dst_actor_module();

    let h_read = module.handler("read")?;
    let h_bump = module.handler("bump")?;
    let h_dirty_fail = module.handler("dirty_fail")?;
    let h_arm_timer = module.handler("arm_timer")?;
    let h_cancel_timer = module.handler("cancel_timer")?;
    let h_peer_ask = module.handler("peer_ask")?;
    let h_cancel_ask = module.handler("cancel_ask")?;
    let h_echo = module.handler("echo_or_yield")?;
    let h_watch = module.handler("watch_peer")?;
    let h_unwatch = module.handler("unwatch_peer")?;

    let mut slots: Vec<Option<SlotEntry>> = (0..DST_SLOTS).map(|_| None).collect();
    let mut retired_pids: HashSet<SchedulerPid> = HashSet::new();
    let mut ingress_tickets: Vec<IngressRequest> = Vec::new();
    let mut peer_asks: Vec<AcceptedAsk> = Vec::new();
    let mut slot_asks: Vec<Vec<i64>> = vec![Vec::new(); DST_SLOTS];
    let mut slot_timers: Vec<Vec<i64>> = vec![Vec::new(); DST_SLOTS];
    let mut slot_monitors: Vec<Vec<i64>> = vec![Vec::new(); DST_SLOTS];
    let mut accepted_monitors: Vec<AcceptedMonitor> = Vec::new();
    let mut quota_spikes: Vec<Reservation> = Vec::new();

    let actor_limits = Resources {
        bytes: 8 << 20,
        processes: 4,
        messages: 32,
        requests: 16,
    };

    for op in ops {
        if virtual_time && trace_capacity > 0 {
            let _ = handle.wait_quiescent(Duration::from_secs(2));
            sync_supervisor_restarts(&handle, &mut supervisor, &mut slots, &mut retired_pids);
        } else {
            poll_supervisor(&mut supervisor, &mut slots, &mut retired_pids);
        }
        match *op {
            DstOp::SpawnWorker {
                slot,
                supervised,
                max_restarts,
                window_ms,
            } => {
                let idx = slot % DST_SLOTS;
                if slots[idx].is_some() {
                    continue;
                }
                if supervised {
                    let policy = RestartPolicy::OnFailure {
                        max_restarts: max_restarts as usize,
                        within: Duration::from_millis(window_ms),
                    };
                    if let Ok(child) = supervisor.spawn(&module, actor_limits, policy)
                        && let Ok(pid) = supervisor.current_pid(child)
                    {
                        slots[idx] = Some(SlotEntry::Supervised { child, pid });
                    }
                } else if let Ok(pid) = handle.spawn(&module, actor_limits) {
                    slots[idx] = Some(SlotEntry::Plain(pid));
                }
            }
            DstOp::SendBump {
                slot,
                delta,
                yields,
            } => {
                if let Some(entry) = &slots[slot % DST_SLOTS] {
                    let _ = handle.send(entry.pid(), &h_bump, &[delta, yields], 64);
                }
            }
            DstOp::IngressAsk {
                slot,
                payload,
                yields,
                timeout_ms,
            } => {
                if let Some(entry) = &slots[slot % DST_SLOTS]
                    && let Ok(ticket) = handle.request(
                        entry.pid(),
                        &h_echo,
                        &[payload, yields],
                        64,
                        Duration::from_millis(timeout_ms),
                    )
                {
                    ingress_tickets.push(ticket);
                }
            }
            DstOp::PeerAsk {
                caller,
                target,
                payload,
                yields,
                timeout_ms,
            } => {
                let c_idx = caller % DST_SLOTS;
                let t_idx = target % DST_SLOTS;
                if let (Some(c_entry), Some(t_entry)) = (&slots[c_idx], &slots[t_idx]) {
                    let caller_pid = c_entry.pid();
                    let target_cap = t_entry.pid().encode_capability();
                    if let Ok(mut ticket) = handle.request_values(
                        caller_pid,
                        &h_peer_ask,
                        &[
                            MessageValue::Pid(target_cap),
                            MessageValue::Int(payload),
                            MessageValue::Int(yields),
                            MessageValue::Int(timeout_ms as i64),
                        ],
                        64,
                        Duration::from_millis(if virtual_time { 5_000 } else { 500 }),
                    ) && let Ok(Some(RequestOutcome::Reply(req_cap))) =
                        ticket.wait(Duration::from_secs(2))
                        && req_cap > 0
                    {
                        peer_asks.push(AcceptedAsk {
                            caller_pid,
                            req_cap,
                        });
                        slot_asks[c_idx].push(req_cap);
                    }
                }
            }
            DstOp::CancelAsk { caller, pick } => {
                let c_idx = caller % DST_SLOTS;
                if let Some(entry) = &slots[c_idx]
                    && !slot_asks[c_idx].is_empty()
                {
                    let req_cap = slot_asks[c_idx][pick % slot_asks[c_idx].len()];
                    let _ = handle.send(entry.pid(), &h_cancel_ask, &[req_cap], 64);
                }
            }
            DstOp::ArmTimer {
                slot,
                delay_ms,
                delta,
            } => {
                let idx = slot % DST_SLOTS;
                if let Some(entry) = &slots[idx]
                    && let Ok(mut ticket) = handle.request(
                        entry.pid(),
                        &h_arm_timer,
                        &[delay_ms as i64, delta],
                        64,
                        Duration::from_millis(if virtual_time { 5_000 } else { 500 }),
                    )
                    && let Ok(Some(RequestOutcome::Reply(timer_handle))) =
                        ticket.wait(Duration::from_secs(2))
                    && timer_handle > 0
                {
                    slot_timers[idx].push(timer_handle);
                }
            }
            DstOp::CancelTimer { slot, pick } => {
                let idx = slot % DST_SLOTS;
                if let Some(entry) = &slots[idx]
                    && !slot_timers[idx].is_empty()
                {
                    let th = slot_timers[idx][pick % slot_timers[idx].len()];
                    let _ = handle.send(entry.pid(), &h_cancel_timer, &[th], 64);
                }
            }
            DstOp::MonitorPeer { watcher, target } => {
                let w_idx = watcher % DST_SLOTS;
                let t_idx = target % DST_SLOTS;
                if w_idx == t_idx {
                    continue;
                }
                if let (Some(w_entry), Some(t_entry)) = (&slots[w_idx], &slots[t_idx]) {
                    let watcher_cap = w_entry.pid().encode_capability();
                    let target_cap = t_entry.pid().encode_capability();
                    if let Ok(mut ticket) = handle.request_values(
                        w_entry.pid(),
                        &h_watch,
                        &[MessageValue::Pid(target_cap)],
                        64,
                        Duration::from_millis(if virtual_time { 5_000 } else { 500 }),
                    ) && let Ok(Some(RequestOutcome::Reply(mon_handle))) =
                        ticket.wait(Duration::from_secs(2))
                        && mon_handle > 0
                    {
                        slot_monitors[w_idx].push(mon_handle);
                        accepted_monitors.push(AcceptedMonitor {
                            watcher_cap,
                            target_cap,
                        });
                    }
                }
            }
            DstOp::DemonitorPeer { watcher, pick } => {
                let w_idx = watcher % DST_SLOTS;
                if let Some(entry) = &slots[w_idx]
                    && !slot_monitors[w_idx].is_empty()
                {
                    let mh = slot_monitors[w_idx][pick % slot_monitors[w_idx].len()];
                    let _ = handle.send(entry.pid(), &h_unwatch, &[mh], 64);
                }
            }
            DstOp::DirtyFail { slot, notify } => {
                let idx = slot % DST_SLOTS;
                let notify_cap = notify
                    .and_then(|n| slots[n % DST_SLOTS].as_ref())
                    .map_or(0, |e| e.pid().encode_capability());
                if let Some(entry) = &slots[idx] {
                    let _ = handle.send(entry.pid(), &h_dirty_fail, &[notify_cap], 64);
                }
            }
            DstOp::StopActor { slot } => {
                let idx = slot % DST_SLOTS;
                if let Some(entry) = slots[idx].take() {
                    let pid = entry.pid();
                    retired_pids.insert(pid);
                    let _ = handle.stop(pid);
                }
            }
            DstOp::QuotaSpike {
                level,
                tight_messages,
                tight_requests,
                tight_bytes,
            } => {
                let target_acc = match level {
                    PressureLevel::Runtime => &runtime,
                    PressureLevel::Tenant => &tenant,
                };
                reserve_quota_spike(
                    target_acc,
                    tight_messages,
                    tight_requests,
                    tight_bytes,
                    &mut quota_spikes,
                );
            }
            DstOp::ReleaseQuotaSpike => {
                quota_spikes.clear();
                if virtual_time {
                    let _ = handle.advance_time(Duration::ZERO);
                }
            }
            DstOp::AdvanceTime { ms } => {
                if virtual_time {
                    handle.advance_time(Duration::from_millis(ms))?;
                    let _ = handle.wait_quiescent(Duration::from_secs(2));
                }
            }
            DstOp::WaitQuiescent => {
                if virtual_time {
                    let _ = handle.wait_quiescent(Duration::from_secs(2));
                } else {
                    std::thread::yield_now();
                }
                poll_supervisor(&mut supervisor, &mut slots, &mut retired_pids);
            }
        }
    }

    // Teardown phase: release injected quota pressure, advance past all timers
    // and request timeouts, then assert every runtime invariant.
    quota_spikes.clear();
    if virtual_time {
        let _ = handle.advance_time(Duration::ZERO);
        if !handle.wait_quiescent(Duration::from_secs(2)) {
            return Err("virtual-time scheduler failed to become quiescent".into());
        }
        poll_supervisor(&mut supervisor, &mut slots, &mut retired_pids);
        for _ in 0..32 {
            if handle.advance_to_next_deadline()?.is_none() {
                break;
            }
            if !handle.wait_quiescent(Duration::from_secs(2)) {
                return Err("virtual-time scheduler failed to drain deadline".into());
            }
            poll_supervisor(&mut supervisor, &mut slots, &mut retired_pids);
        }
    } else {
        // Real-time multi-worker mode: give bounded timers/asks time to settle.
        std::thread::sleep(Duration::from_millis(90));
        poll_supervisor(&mut supervisor, &mut slots, &mut retired_pids);
    }

    // Invariant 1: Every live actor must hold committed non-negative state (never DIRTY_SENTINEL).
    let mut final_states = Vec::with_capacity(DST_SLOTS);
    let mut alive_pids = HashSet::new();
    for entry in &slots {
        if let Some(entry) = entry {
            let pid = entry.pid();
            if let Ok(mut ticket) = handle.request(pid, &h_read, &[], 64, Duration::from_secs(2)) {
                match ticket.wait(Duration::from_secs(2)) {
                    Ok(Some(RequestOutcome::Reply(val))) => {
                        if val == DIRTY_SENTINEL || val < 0 {
                            return Err(format!(
                                "uncommitted dirty state observed on {pid:?}: {val}"
                            ));
                        }
                        alive_pids.insert(pid);
                        final_states.push(Some(val));
                    }
                    Ok(Some(
                        RequestOutcome::Dead
                        | RequestOutcome::Failed
                        | RequestOutcome::Cancelled
                        | RequestOutcome::TimedOut,
                    )) => {
                        retired_pids.insert(pid);
                        final_states.push(None);
                    }
                    other => {
                        return Err(format!("read_state on {pid:?} ended abnormally: {other:?}"));
                    }
                }
            } else {
                retired_pids.insert(pid);
                final_states.push(None);
            }
        } else {
            final_states.push(None);
        }
    }

    // Invariant 2: Every accepted IngressRequest resolves to a terminal outcome.
    for (idx, mut ticket) in ingress_tickets.into_iter().enumerate() {
        match ticket.wait(Duration::from_secs(2)) {
            Ok(Some(_terminal)) => {}
            other => {
                return Err(format!(
                    "ingress request #{idx} failed to terminate: {other:?}"
                ));
            }
        }
    }

    // Invariant 3: Peer ask completion uniqueness (never >=2; live caller gets exactly 1).
    for ask in peer_asks {
        let replies = take_replies(ask.req_cap);
        if replies.len() > 1 {
            return Err(format!(
                "duplicate peer ask completion for cap {}: {replies:?}",
                ask.req_cap
            ));
        }
        if alive_pids.contains(&ask.caller_pid)
            && !retired_pids.contains(&ask.caller_pid)
            && replies.len() != 1
        {
            return Err(format!(
                "live caller {:?} missing terminal completion for cap {} (got {})",
                ask.caller_pid,
                ask.req_cap,
                replies.len()
            ));
        }
    }

    // Invariant 4: Monitor down deliveries never exceed watches registered per pair.
    let mut watch_counts: HashMap<(i64, i64), usize> = HashMap::new();
    for mon in accepted_monitors {
        *watch_counts
            .entry((mon.watcher_cap, mon.target_cap))
            .or_default() += 1;
    }
    for ((watcher_cap, target_cap), watches) in watch_counts {
        let delivered = take_down_count(watcher_cap, target_cap);
        if delivered > watches {
            return Err(format!(
                "monitor over-delivery for watcher={watcher_cap} target={target_cap}: \
                 delivered={delivered} > watches={watches}"
            ));
        }
    }

    let trace = (trace_capacity > 0)
        .then(|| handle.trace_snapshot())
        .flatten();

    // Stop remaining live actors and verify zero three-level accounting leak.
    for entry in slots.into_iter().flatten() {
        let _ = handle.stop(entry.pid());
    }
    drop((supervisor, handle, tenant));
    let leaked = runtime.used();
    if leaked != Resources::default() {
        return Err(format!(
            "three-level resource accounting leak after DST shutdown: {leaked:?}"
        ));
    }

    Ok(DstSummary {
        final_states,
        trace,
    })
}

fn sample_count(default: usize) -> usize {
    std::env::var("WINGS_RELIABILITY_SAMPLES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

#[test]
fn dst_single_worker_virtual_time_invariants_and_replay() {
    let samples = sample_count(10);
    for i in 0..samples {
        let seed = 0x517C_C1B7_2722_0A95u64.wrapping_add(i as u64 * 7919);
        let ops = generate_scenario(seed, 36, true);
        let check_replay = i < 4;
        let trace_cap = if check_replay { 4096 } else { 0 };
        let first = match run_dst_scenario(&ops, 1, true, trace_cap) {
            Ok(summary) => summary,
            Err(err) => {
                let shrunk = shrink_ops(&ops, |cand| run_dst_scenario(cand, 1, true, 0).is_err());
                panic!(
                    "DST virtual-time seed={seed:#x} failed: {err}\n\
                     minimized ({} -> {} ops): {shrunk:?}",
                    ops.len(),
                    shrunk.len()
                );
            }
        };
        if check_replay {
            let second = run_dst_scenario(&ops, 1, true, trace_cap).expect("replay run failed");
            assert_eq!(
                first.final_states, second.final_states,
                "virtual-time final states diverged for seed={seed:#x}"
            );
            let t1 = first.trace.as_ref().expect("first trace");
            let t2 = second.trace.as_ref().expect("second trace");
            assert_eq!(
                t1.verify_replay(t2),
                Ok(()),
                "deterministic trace diverged for seed={seed:#x}"
            );
        }
    }
}

#[test]
fn dst_multi_worker_fault_injection_invariants() {
    let samples = sample_count(6);
    for i in 0..samples {
        let seed = 0xA076_1D64_78BD_642Fu64.wrapping_add(i as u64 * 6151);
        let workers = 2 + (i % 2);
        let ops = generate_scenario(seed, 30, false);
        if let Err(err) = run_dst_scenario(&ops, workers, false, 0) {
            let shrunk = shrink_ops(&ops, |cand| {
                run_dst_scenario(cand, workers, false, 0).is_err()
            });
            panic!(
                "DST multi-worker ({workers}w) seed={seed:#x} failed: {err}\n\
                 minimized ({} -> {} ops): {shrunk:?}",
                ops.len(),
                shrunk.len()
            );
        }
    }
}
