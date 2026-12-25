use super::ready::WakeSignal;
use super::*;

impl Shared {
    pub(super) fn effect(
        self: &Arc<Self>,
        pid: SchedulerPid,
        effect: crate::execution::ProcessEffect,
        budget: u64,
        _pool: &StackPool,
    ) -> (u32, i64) {
        let is_try = wings_abi::effect_is_try(effect.operation);
        let base_op = wings_abi::effect_base_op(effect.operation);
        if base_op == wings_abi::EFFECT_STOP_SELF && !is_try {
            if !effect.arguments.is_empty() || effect.target != 0 {
                return (wings_abi::STATUS_INVALID_CONTROL, 0);
            }
            let mut state = self.lock();
            if let Ok(actor) = state.actor_mut_checked(self.identity, pid) {
                actor.mailbox.mark_stopping();
            }
            return (wings_abi::STATUS_CANCELLED, 0);
        }
        if base_op == wings_abi::EFFECT_CANCEL_TIMER && !is_try {
            if !effect.arguments.is_empty() {
                return (wings_abi::STATUS_INVALID_CONTROL, 0);
            }
            if self.run_queues.closed.load(Ordering::Acquire) {
                return (wings_abi::STATUS_CANCELLED, 0);
            }
            let Some((shard_idx, seq)) =
                wings_abi::decode_timer_handle(self.identity, effect.target)
            else {
                return (wings_abi::STATUS_OK, 0);
            };
            let cancelled = self.timers.cancel(pid, shard_idx, seq);
            if let Some(entry) = cancelled {
                drop(entry);
                self.publish_next_deadline();
                return (wings_abi::STATUS_OK, 1);
            }
            return (wings_abi::STATUS_OK, 0);
        }
        if base_op == wings_abi::EFFECT_SUPERVISE_START_DYNAMIC && !is_try {
            if self.run_queues.closed.load(Ordering::Acquire) {
                return (wings_abi::STATUS_CANCELLED, 0);
            }
            let parent = self
                .fast_slots
                .get(pid.slot as usize)
                .and_then(|slot| {
                    slot.with_mailbox(pid.generation, self.fast_slot_contention(), |mailbox| {
                        (!mailbox.is_stopping() && !mailbox.is_retired()).then(|| mailbox.clone())
                    })
                })
                .flatten();
            let Some(parent) = parent else {
                return (wings_abi::STATUS_OK, 0);
            };
            return match self.execute_supervise_start_dynamic(
                pid,
                &parent,
                effect.handler,
                effect.arguments.as_slice(),
                &effect.lists,
                &effect.bytes,
            ) {
                Ok(cap) => (wings_abi::STATUS_OK, cap),
                Err(_) => (wings_abi::STATUS_INVALID_CONTROL, 0),
            };
        }
        if base_op == wings_abi::EFFECT_SUPERVISE_STOP_DYNAMIC && !is_try {
            if !effect.arguments.is_empty() {
                return (wings_abi::STATUS_INVALID_CONTROL, 0);
            }
            if self.run_queues.closed.load(Ordering::Acquire) {
                return (wings_abi::STATUS_CANCELLED, 0);
            }
            let stopped = self.execute_supervise_stop_dynamic(pid, effect.target);
            return (wings_abi::STATUS_OK, stopped);
        }
        if base_op == wings_abi::EFFECT_SUPERVISE_SPAWN && !is_try {
            if self.run_queues.closed.load(Ordering::Acquire) {
                return (wings_abi::STATUS_SPAWN_REJECTED, 0);
            }
            let parent = self
                .fast_slots
                .get(pid.slot as usize)
                .and_then(|slot| {
                    slot.with_mailbox(pid.generation, self.fast_slot_contention(), |mailbox| {
                        (!mailbox.is_stopping() && !mailbox.is_retired()).then(|| mailbox.clone())
                    })
                })
                .flatten();
            let Some(parent) = parent else {
                return (wings_abi::STATUS_SPAWN_REJECTED, 0);
            };
            return match self.execute_supervise_spawn(
                pid,
                &parent,
                effect.handler,
                effect.arguments.as_slice(),
                &effect.lists,
                &effect.bytes,
            ) {
                Ok(()) => (wings_abi::STATUS_OK, 0),
                Err(_) => (wings_abi::STATUS_SPAWN_REJECTED, 0),
            };
        }
        if matches!(
            base_op,
            wings_abi::EFFECT_SPAWN_SELF | wings_abi::EFFECT_SPAWN_ACTOR
        ) {
            let spawn_reject = |code: i64| {
                if is_try {
                    (wings_abi::STATUS_OK, code)
                } else {
                    (wings_abi::STATUS_SPAWN_REJECTED, 0)
                }
            };
            if self.run_queues.closed.load(Ordering::Acquire) {
                return if is_try {
                    (wings_abi::STATUS_CANCELLED, 0)
                } else {
                    (wings_abi::STATUS_SPAWN_REJECTED, 0)
                };
            }
            let parent = self
                .fast_slots
                .get(pid.slot as usize)
                .and_then(|slot| {
                    slot.with_mailbox(pid.generation, self.fast_slot_contention(), |mailbox| {
                        (!mailbox.is_stopping() && !mailbox.is_retired()).then(|| mailbox.clone())
                    })
                })
                .flatten();
            let Some(parent) = parent else {
                return spawn_reject(wings_abi::SUBMIT_REJECT_OTHER);
            };
            let target_mod = if base_op == wings_abi::EFFECT_SPAWN_SELF {
                parent.inner.module.clone()
            } else {
                let Some(m) = self.registered_module(effect.handler) else {
                    return spawn_reject(wings_abi::SUBMIT_REJECT_OTHER);
                };
                m
            };
            return match self.spawn_child_with_args(
                &target_mod,
                &parent,
                effect.arguments.as_slice(),
                &effect.lists,
                &effect.bytes,
            ) {
                Ok((_, capability)) => (wings_abi::STATUS_OK, capability),
                Err(_) => spawn_reject(wings_abi::SUBMIT_REJECT_LOCAL_QUOTA),
            };
        }
        if matches!(
            base_op,
            wings_abi::EFFECT_SEND_AFTER_SELF | wings_abi::EFFECT_SEND_AFTER
        ) && !self.run_queues.closed.load(Ordering::Acquire)
        {
            return self.execute_send_after_fast(pid, effect, budget);
        }
        let mut maybe_effect = Some(effect);
        if let Some(fast_res) =
            self.try_process_request_or_cancel_fast(pid, &mut maybe_effect, budget)
        {
            return fast_res;
        }
        let effect = maybe_effect.expect("unconsumed slow-path effect");
        let mut drain_timers_after = false;
        let mut state = self.lock();
        if state.closed || state.actor_checked(self.identity, pid).is_err() {
            return (wings_abi::STATUS_CANCELLED, 0);
        }
        let mut wake = WakeSignal::NONE;
        let result: Result<i64, crate::RuntimeError> = (|| {
            let actor = state.actor_checked(self.identity, pid)?;
            if actor.mailbox.is_stopping() {
                return Err(crate::RuntimeError::StalePid);
            }
            let module = actor.module().clone();
            match base_op {
                wings_abi::EFFECT_SELF_PID if !is_try && effect.arguments.is_empty() => {
                    Ok(actor.capability())
                }
                wings_abi::EFFECT_SUPERVISE_CHILD_PID if !is_try && effect.arguments.is_empty() => {
                    let Some(spec) = module.manifest().supervisor.as_ref() else {
                        return Err(crate::RuntimeError::InvalidHandler);
                    };
                    if effect.handler >= spec.children.len() {
                        return Err(crate::RuntimeError::InvalidHandler);
                    }
                    Ok(state
                        .sup_tree
                        .child_capability(pid, effect.handler)
                        .unwrap_or(0))
                }
                wings_abi::EFFECT_SUPERVISE_DYNAMIC_COUNT
                    if !is_try && effect.arguments.is_empty() =>
                {
                    let Some(count) = state.sup_tree.dynamic_count(pid) else {
                        return Err(crate::RuntimeError::InvalidHandler);
                    };
                    Ok(count as i64)
                }
                wings_abi::EFFECT_CANCEL_REQUEST => {
                    state.cancel(pid, effect.target)?;
                    wake = state.wake_all_parked();
                    Ok(0)
                }
                wings_abi::EFFECT_DEMONITOR if !is_try && effect.arguments.is_empty() => {
                    let Some(mon_id) =
                        wings_abi::decode_monitor_handle(self.identity, effect.target)
                    else {
                        return Ok(0);
                    };
                    let st = &mut *state;
                    let cancelled = st.monitors.cancel(&mut st.slots, pid, mon_id);
                    let was_cancelled = cancelled.is_some();
                    drop(cancelled);
                    Ok(i64::from(was_cancelled))
                }
                wings_abi::EFFECT_MONITOR => {
                    if !effect.arguments.is_empty()
                        || effect.target <= 0
                        || state.monitors.count() >= self.config.max_monitors
                    {
                        return Err(crate::RuntimeError::InvalidArguments(
                            "invalid monitor target or capacity",
                        ));
                    }
                    let handler = module.handler_by_index(effect.handler)?;
                    let schema = handler.schema();
                    if !schema.is_down()
                        || schema.reply.is_some()
                        || schema.parameters.len() != 2
                        || schema.parameters[0].1 != wings_abi::ValueType::Pid
                        || schema.parameters[1].1 != wings_abi::ValueType::Int
                    {
                        return Err(crate::RuntimeError::InvalidHandler);
                    }
                    let owner = state.actor_checked(self.identity, pid)?;
                    let envelope_charge = owner
                        .account()
                        .reserve_envelope(std::mem::size_of::<Envelope>() as u64)?;
                    let node_charge = owner.account().reserve_checked(Resources {
                        bytes: std::mem::size_of::<MonitorEntry>() as u64,
                        ..Resources::default()
                    })?;
                    let live_target = state.target(self.identity, effect.target).ok();
                    let reason = if live_target.is_some() {
                        None
                    } else {
                        Some(state.lookup_recent_exit(effect.target).unwrap_or(-1))
                    };
                    let fast_eligible = handler.fast_meta().fast_scalar();
                    let mon_id = state.monitors.alloc_id();
                    let Some(mon_handle) = wings_abi::encode_monitor_handle(self.identity, mon_id)
                    else {
                        return Err(crate::RuntimeError::InvalidArguments(
                            "monitor handle exhausted",
                        ));
                    };
                    let entry = Box::new(MonitorEntry {
                        id: mon_id,
                        owner: pid,
                        target_capability: effect.target,
                        handler_index: handler.index,
                        fast_eligible,
                        max_steps: budget,
                        reason,
                        envelope_charge,
                        _node_charge: node_charge,
                        next: None,
                    });
                    {
                        let st = &mut *state;
                        st.monitors.insert(&mut st.slots, entry, live_target);
                    }
                    if reason.is_some() {
                        wake = state.maintain(self.identity);
                    }
                    Ok(mon_handle)
                }
                wings_abi::EFFECT_REQUEST | wings_abi::EFFECT_REQUEST_ACTOR => {
                    // Live callers always dispatch via `try_process_request_or_cancel_fast`;
                    // reaching the locked slow path means the caller became ineligible.
                    Err(crate::RuntimeError::StalePid)
                }
                wings_abi::EFFECT_SEND
                | wings_abi::EFFECT_SEND_SELF
                | wings_abi::EFFECT_SEND_ACTOR
                | wings_abi::EFFECT_SEND_AFTER_SELF
                | wings_abi::EFFECT_SEND_AFTER
                | wings_abi::EFFECT_SEND_AFTER_ACTOR => {
                    let is_after = matches!(
                        base_op,
                        wings_abi::EFFECT_SEND_AFTER_SELF
                            | wings_abi::EFFECT_SEND_AFTER
                            | wings_abi::EFFECT_SEND_AFTER_ACTOR
                    );
                    let is_cross_actor = matches!(
                        base_op,
                        wings_abi::EFFECT_SEND_ACTOR | wings_abi::EFFECT_SEND_AFTER_ACTOR
                    );
                    let target = if matches!(
                        base_op,
                        wings_abi::EFFECT_SEND_SELF | wings_abi::EFFECT_SEND_AFTER_SELF
                    ) {
                        pid
                    } else {
                        state.target(self.identity, effect.target)?
                    };
                    let (target_module, handler_idx) = if is_cross_actor {
                        let (actor_idx, h_idx) = wings_abi::decode_actor_handler(effect.handler);
                        let reg_mod = state
                            .modules
                            .as_ref()
                            .and_then(|(mods, _)| mods.get(actor_idx).cloned())
                            .ok_or(crate::RuntimeError::InvalidHandler)?;
                        (reg_mod, h_idx)
                    } else {
                        (module.clone(), effect.handler)
                    };
                    let target_actor = state.actor_checked(self.identity, target)?;
                    let handler = target_module.handler_by_index(handler_idx)?;
                    let schema = handler.schema();
                    let arguments = effect.arguments.as_slice();
                    validate_checked(
                        target_actor,
                        &handler,
                        arguments,
                        false,
                        &effect.lists,
                        &effect.bytes,
                    )?;
                    if is_after {
                        if schema.reply.is_some()
                            || !(0..=86_400_000).contains(&effect.timeout_ms)
                            || !self.timers.try_reserve_slot(self.config.max_timers)
                        {
                            return Err(crate::RuntimeError::InvalidArguments(
                                "invalid send_after parameters or timer capacity",
                            ));
                        }
                        let Some(deadline) = self
                            .clock
                            .now()
                            .checked_add(Duration::from_millis(effect.timeout_ms as u64))
                        else {
                            self.timers.release_slot();
                            return Err(crate::RuntimeError::InvalidArguments(
                                "timer deadline overflow",
                            ));
                        };
                        let node_bytes = std::mem::size_of::<ScheduledTimer>()
                            .saturating_sub(std::mem::size_of::<Envelope>());
                        let node_charge = match target_actor.account().reserve_checked(Resources {
                            bytes: node_bytes as u64,
                            ..Resources::default()
                        }) {
                            Ok(charge) => charge,
                            Err(err) => {
                                self.timers.release_slot();
                                return Err(err);
                            }
                        };
                        let message = match delayed_envelope_checked(
                            target_actor,
                            &handler,
                            arguments,
                            budget,
                            effect.lists,
                            effect.bytes,
                            Reply::NONE,
                        ) {
                            Ok(message) => message,
                            Err(err) => {
                                self.timers.release_slot();
                                return Err(err);
                            }
                        };
                        target_actor
                            .mailbox
                            .inner
                            .has_scheduled_timer
                            .store(true, Ordering::Release);
                        let (shard_idx, seq) = self.timers.push_admitted(
                            pid,
                            target,
                            deadline,
                            message,
                            target_actor.account().clone(),
                            self.replies.clone(),
                            node_charge,
                        );
                        let timer_handle =
                            wings_abi::encode_timer_handle(self.identity, shard_idx, seq)
                                .unwrap_or(0);
                        let inserted_at_head = self.run_queues.publish_earlier_timer(deadline);
                        if effect.timeout_ms == 0 {
                            drain_timers_after = true;
                        } else if inserted_at_head && effect.timeout_ms < 50 {
                            wake = state.wake_all_parked();
                        }
                        return Ok(timer_handle);
                    }
                    if schema.reply.is_some() {
                        return Err(crate::RuntimeError::InvalidHandler);
                    }
                    let message = envelope_checked(
                        target_actor,
                        &handler,
                        arguments,
                        budget,
                        effect.lists,
                        effect.bytes,
                        false,
                        Reply::NONE,
                    )?;
                    state
                        .actor_mut_checked(self.identity, target)?
                        .mailbox
                        .push_checked(message)?;
                    wake = state.enqueue(target);
                    Ok(0)
                }
                _ => Err(crate::RuntimeError::InvalidHandler),
            }
        })();
        self.publish_signal(&mut state);
        drop(state);
        wake.fire(&self.run_queues.changed);
        if drain_timers_after {
            self.drain_due_timers(self.clock.now());
        }
        match result {
            Ok(value) => (wings_abi::STATUS_OK, value),
            Err(err) => {
                if is_try {
                    let code = match err {
                        crate::RuntimeError::StalePid | crate::RuntimeError::InvalidCapability => {
                            wings_abi::SUBMIT_REJECT_TARGET_DEAD
                        }
                        crate::RuntimeError::ResourceExhausted(_) => {
                            if matches!(
                                base_op,
                                wings_abi::EFFECT_SEND_AFTER_SELF
                                    | wings_abi::EFFECT_SEND_AFTER
                                    | wings_abi::EFFECT_SEND_AFTER_ACTOR
                                    | wings_abi::EFFECT_MONITOR
                            ) {
                                wings_abi::SUBMIT_REJECT_LOCAL_QUOTA
                            } else {
                                wings_abi::SUBMIT_REJECT_TARGET_FULL
                            }
                        }
                        crate::RuntimeError::InvalidArguments(msg) if msg.contains("capacity") => {
                            wings_abi::SUBMIT_REJECT_LOCAL_QUOTA
                        }
                        _ => wings_abi::SUBMIT_REJECT_OTHER,
                    };
                    return (wings_abi::STATUS_OK, code);
                }
                (
                    match base_op {
                        wings_abi::EFFECT_REQUEST
                        | wings_abi::EFFECT_REQUEST_ACTOR
                        | wings_abi::EFFECT_CANCEL_REQUEST
                        | wings_abi::EFFECT_MONITOR => wings_abi::STATUS_REQUEST_REJECTED,
                        wings_abi::EFFECT_SEND
                        | wings_abi::EFFECT_SEND_ACTOR
                        | wings_abi::EFFECT_SEND_SELF
                        | wings_abi::EFFECT_SEND_AFTER_SELF
                        | wings_abi::EFFECT_SEND_AFTER
                        | wings_abi::EFFECT_SEND_AFTER_ACTOR => wings_abi::STATUS_SEND_REJECTED,
                        _ => wings_abi::STATUS_INVALID_CONTROL,
                    },
                    0,
                )
            }
        }
    }
}
