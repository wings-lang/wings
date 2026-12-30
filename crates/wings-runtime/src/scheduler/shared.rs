use wings_abi::EffectOp;

use super::ready::WakeSignal;
use super::*;

impl Shared {
    fn live_parent_mailbox(&self, pid: SchedulerPid) -> Option<SharedMailbox> {
        self.fast_slots
            .get(pid.slot as usize)
            .and_then(|slot| {
                slot.with_mailbox(pid.generation, self.fast_slot_contention(), |mailbox| {
                    (!mailbox.is_stopping() && !mailbox.is_retired()).then(|| mailbox.clone())
                })
            })
            .flatten()
    }

    fn try_effect_lockfree(
        self: &Arc<Self>,
        pid: SchedulerPid,
        effect: &mut Option<crate::execution::ProcessEffect>,
        budget: u64,
    ) -> Option<(u32, i64)> {
        let decoded = effect.as_ref()?.operation;
        match decoded.op {
            EffectOp::StopSelf => {
                let eff = effect.take().expect("effect");
                if !eff.arguments.is_empty() || eff.target != 0 {
                    return Some((wings_abi::STATUS_INVALID_CONTROL, 0));
                }
                let mut state = self.lock();
                if let Ok(actor) = state.actor_mut(self.identity, pid) {
                    actor.mailbox.mark_stopping();
                }
                Some((wings_abi::STATUS_CANCELLED, 0))
            }
            EffectOp::CancelTimer => {
                let eff = effect.take().expect("effect");
                if !eff.arguments.is_empty() {
                    return Some((wings_abi::STATUS_INVALID_CONTROL, 0));
                }
                if self.run_queues.closed.load(Ordering::Acquire) {
                    return Some((wings_abi::STATUS_CANCELLED, 0));
                }
                let Some((shard_idx, seq)) =
                    wings_abi::decode_timer_handle(self.identity, eff.target)
                else {
                    return Some((wings_abi::STATUS_OK, 0));
                };
                if let Some(entry) = self.timers.cancel(pid, shard_idx, seq) {
                    drop(entry);
                    self.publish_next_deadline();
                    return Some((wings_abi::STATUS_OK, 1));
                }
                Some((wings_abi::STATUS_OK, 0))
            }
            EffectOp::SuperviseStartDynamic => {
                let eff = effect.take().expect("effect");
                if self.run_queues.closed.load(Ordering::Acquire) {
                    return Some((wings_abi::STATUS_CANCELLED, 0));
                }
                let Some(parent) = self.live_parent_mailbox(pid) else {
                    return Some((wings_abi::STATUS_OK, 0));
                };
                Some(
                    match self.execute_supervise_start_dynamic(
                        pid,
                        &parent,
                        eff.handler,
                        eff.arguments.as_slice(),
                        &eff.lists,
                        &eff.bytes,
                    ) {
                        Ok(cap) => (wings_abi::STATUS_OK, cap),
                        Err(_) => (wings_abi::STATUS_INVALID_CONTROL, 0),
                    },
                )
            }
            EffectOp::SuperviseStopDynamic => {
                let eff = effect.take().expect("effect");
                if !eff.arguments.is_empty() {
                    return Some((wings_abi::STATUS_INVALID_CONTROL, 0));
                }
                if self.run_queues.closed.load(Ordering::Acquire) {
                    return Some((wings_abi::STATUS_CANCELLED, 0));
                }
                let stopped = self.execute_supervise_stop_dynamic(pid, eff.target);
                Some((wings_abi::STATUS_OK, stopped))
            }
            EffectOp::SuperviseSpawn => {
                let eff = effect.take().expect("effect");
                if self.run_queues.closed.load(Ordering::Acquire) {
                    return Some((wings_abi::STATUS_SPAWN_REJECTED, 0));
                }
                let Some(parent) = self.live_parent_mailbox(pid) else {
                    return Some((wings_abi::STATUS_SPAWN_REJECTED, 0));
                };
                Some(
                    match self.execute_supervise_spawn(
                        pid,
                        &parent,
                        eff.handler,
                        eff.arguments.as_slice(),
                        &eff.lists,
                        &eff.bytes,
                    ) {
                        Ok(()) => (wings_abi::STATUS_OK, 0),
                        Err(_) => (wings_abi::STATUS_SPAWN_REJECTED, 0),
                    },
                )
            }
            EffectOp::SpawnSelf | EffectOp::SpawnActor => {
                let eff = effect.take().expect("effect");
                Some(self.effect_spawn(pid, decoded.op, decoded.is_try, &eff))
            }
            EffectOp::SendAfterSelf | EffectOp::SendAfter | EffectOp::SendAfterActor
                if !self.run_queues.closed.load(Ordering::Acquire) =>
            {
                let eff = effect.take().expect("effect");
                Some(self.execute_send_after_fast(pid, eff, budget))
            }
            _ => self.try_process_request_or_cancel_fast(pid, effect, budget),
        }
    }

    fn effect_spawn(
        &self,
        pid: SchedulerPid,
        base_op: EffectOp,
        is_try: bool,
        effect: &crate::execution::ProcessEffect,
    ) -> (u32, i64) {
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
        let Some(parent) = self.live_parent_mailbox(pid) else {
            return spawn_reject(wings_abi::SUBMIT_REJECT_OTHER);
        };
        let target_mod = if base_op == EffectOp::SpawnSelf {
            parent.inner.module.clone()
        } else {
            let Some(m) = self.registered_module(effect.handler) else {
                return spawn_reject(wings_abi::SUBMIT_REJECT_OTHER);
            };
            m
        };
        match self.spawn_child_with_args(
            &target_mod,
            &parent,
            effect.arguments.as_slice(),
            &effect.lists,
            &effect.bytes,
        ) {
            Ok((_, capability)) => (wings_abi::STATUS_OK, capability),
            Err(_) => spawn_reject(wings_abi::SUBMIT_REJECT_LOCAL_QUOTA),
        }
    }

    fn effect_monitor_locked(
        &self,
        state: &mut State,
        pid: SchedulerPid,
        module: &ScalarModule,
        effect: &crate::execution::ProcessEffect,
        budget: u64,
        wake: &mut WakeSignal,
    ) -> Result<i64, crate::RuntimeError> {
        if !effect.arguments.is_empty() || effect.target <= 0 {
            return Err(crate::RuntimeError::InvalidArguments(
                "invalid monitor target or arguments",
            ));
        }
        if state.monitors.count() >= self.config.max_monitors {
            return Err(crate::RuntimeError::MonitorCapacityExhausted);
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
        let owner = state.actor(self.identity, pid)?;
        let envelope_charge = owner
            .account()
            .reserve_envelope(std::mem::size_of::<Envelope>() as u64)?;
        let node_charge = owner.account().reserve(Resources {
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
        let Some(mon_handle) = wings_abi::encode_monitor_handle(self.identity, mon_id) else {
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
        state.monitors.insert(&mut state.slots, entry, live_target);
        if reason.is_some() {
            self.run_queues.notify_maintain_work();
            *wake = state.maintain(self.identity);
        }
        Ok(mon_handle)
    }

    fn effect_send_locked(
        &self,
        state: &mut State,
        pid: SchedulerPid,
        module: &ScalarModule,
        base_op: EffectOp,
        effect: crate::execution::ProcessEffect,
        budget: u64,
    ) -> Result<(i64, WakeSignal, SendTimerAction), crate::RuntimeError> {
        let is_after = matches!(
            base_op,
            EffectOp::SendAfterSelf | EffectOp::SendAfter | EffectOp::SendAfterActor
        );
        if is_after && !(0..=86_400_000).contains(&effect.timeout_ms) {
            return Err(crate::RuntimeError::InvalidArguments(
                "invalid send_after timeout",
            ));
        }
        let is_cross_actor = matches!(base_op, EffectOp::SendActor | EffectOp::SendAfterActor);
        let target = if matches!(base_op, EffectOp::SendSelf | EffectOp::SendAfterSelf) {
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
        let target_actor = state.actor(self.identity, target)?;
        let handler = target_module.handler_by_index(handler_idx)?;
        let schema = handler.schema();
        let arguments = effect.arguments.as_slice();
        validate(
            target_actor,
            &handler,
            arguments,
            false,
            &effect.lists,
            &effect.bytes,
            self.config.transfer_budget,
        )?;
        if is_after {
            if schema.reply.is_some() {
                return Err(crate::RuntimeError::OneWayHandlerRequired);
            }
            if !self.timers.try_reserve_slot(self.config.max_timers) {
                return Err(crate::RuntimeError::TimerCapacityExhausted);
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
            let node_charge = match target_actor.account().reserve(Resources {
                bytes: node_bytes as u64,
                ..Resources::default()
            }) {
                Ok(charge) => charge,
                Err(err) => {
                    self.timers.release_slot();
                    return Err(err);
                }
            };
            let message = match envelope(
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
            let (shard_idx, seq) = self.timers.push_admitted(AdmittedTimer {
                owner: pid,
                target,
                deadline,
                envelope: message,
                account: target_actor.account().clone(),
                replies: self.replies.clone(),
                node_charge,
            });
            let timer_handle =
                wings_abi::encode_timer_handle(self.identity, shard_idx, seq).unwrap_or(0);
            let inserted_at_head = self.run_queues.publish_earlier_timer(deadline);
            let post_action = if effect.timeout_ms == 0 {
                SendTimerAction::DrainDue
            } else if inserted_at_head && effect.timeout_ms < 50 {
                SendTimerAction::WakeOne
            } else {
                SendTimerAction::None
            };
            return Ok((timer_handle, WakeSignal::NONE, post_action));
        }
        if schema.reply.is_some() {
            return Err(crate::RuntimeError::InvalidHandler);
        }
        let message = envelope(
            target_actor,
            &handler,
            arguments,
            budget,
            effect.lists,
            effect.bytes,
            Reply::NONE,
        )?;
        state
            .actor_mut(self.identity, target)?
            .mailbox
            .push(message)?;
        let wake = state.enqueue(target);
        Ok((0, wake, SendTimerAction::None))
    }

    pub(super) fn effect(
        self: &Arc<Self>,
        pid: SchedulerPid,
        effect: crate::execution::ProcessEffect,
        budget: u64,
        _pool: &StackPool,
    ) -> (u32, i64) {
        let mut maybe_effect = Some(effect);
        if let Some(res) = self.try_effect_lockfree(pid, &mut maybe_effect, budget) {
            return res;
        }
        let effect = maybe_effect.expect("unconsumed slow-path effect");
        let is_try = effect.operation.is_try;
        let base_op = effect.operation.op;
        let mut timer_action = SendTimerAction::None;
        let mut state = self.lock();
        if state.closed || state.actor(self.identity, pid).is_err() {
            return (wings_abi::STATUS_CANCELLED, 0);
        }
        let mut wake = WakeSignal::NONE;
        let result: Result<i64, crate::RuntimeError> = (|| {
            let actor = state.actor(self.identity, pid)?;
            if actor.mailbox.is_stopping() {
                return Err(crate::RuntimeError::StalePid);
            }
            let module = actor.module().clone();
            match base_op {
                EffectOp::SelfPid if effect.arguments.is_empty() => Ok(actor.capability()),
                EffectOp::SuperviseChildPid if effect.arguments.is_empty() => {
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
                EffectOp::SuperviseDynamicCount if effect.arguments.is_empty() => {
                    let Some(count) = state.sup_tree.dynamic_count(pid) else {
                        return Err(crate::RuntimeError::InvalidHandler);
                    };
                    Ok(count as i64)
                }
                EffectOp::CancelRequest => {
                    state.cancel(pid, effect.target)?;
                    wake = state.wake_all_parked();
                    Ok(0)
                }
                EffectOp::Demonitor if effect.arguments.is_empty() => {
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
                EffectOp::Monitor => {
                    self.effect_monitor_locked(&mut state, pid, &module, &effect, budget, &mut wake)
                }
                EffectOp::Request | EffectOp::RequestActor => {
                    // Live callers always dispatch via `try_process_request_or_cancel_fast`;
                    // reaching the locked slow path means the caller became ineligible.
                    Err(crate::RuntimeError::StalePid)
                }
                EffectOp::Send
                | EffectOp::SendSelf
                | EffectOp::SendActor
                | EffectOp::SendAfterSelf
                | EffectOp::SendAfter
                | EffectOp::SendAfterActor => {
                    let (value, send_wake, post_action) =
                        self.effect_send_locked(&mut state, pid, &module, base_op, effect, budget)?;
                    wake = send_wake;
                    timer_action = post_action;
                    Ok(value)
                }
                EffectOp::SelfPid
                | EffectOp::SuperviseChildPid
                | EffectOp::SuperviseDynamicCount
                | EffectOp::Demonitor
                | EffectOp::SpawnSelf
                | EffectOp::SpawnActor
                | EffectOp::Hostcall
                | EffectOp::AsyncHostcall
                | EffectOp::SuperviseSpawn
                | EffectOp::StopSelf
                | EffectOp::SuperviseStartDynamic
                | EffectOp::SuperviseStopDynamic
                | EffectOp::CancelTimer
                | EffectOp::DeferReply
                | EffectOp::CompleteReply => Err(crate::RuntimeError::InvalidHandler),
            }
        })();
        self.publish_signal(&mut state);
        drop(state);
        wake.fire(&self.run_queues.changed);
        match timer_action {
            SendTimerAction::None => {}
            SendTimerAction::DrainDue => self.drain_due_timers(self.clock.now()),
            SendTimerAction::WakeOne => self.run_queues.changed.wake_one_other(0),
        }
        match result {
            Ok(value) => (wings_abi::STATUS_OK, value),
            Err(err) => map_effect_error(base_op, is_try, err),
        }
    }
}

#[derive(Clone, Copy)]
enum SendTimerAction {
    None,
    DrainDue,
    WakeOne,
}

fn map_effect_error(base_op: EffectOp, is_try: bool, err: crate::RuntimeError) -> (u32, i64) {
    if is_try {
        let code = match err {
            crate::RuntimeError::StalePid | crate::RuntimeError::InvalidCapability => {
                wings_abi::SUBMIT_REJECT_TARGET_DEAD
            }
            crate::RuntimeError::TimerCapacityExhausted
            | crate::RuntimeError::MonitorCapacityExhausted => wings_abi::SUBMIT_REJECT_LOCAL_QUOTA,
            crate::RuntimeError::ResourceExhausted(_) => {
                if matches!(base_op, EffectOp::Monitor) {
                    wings_abi::SUBMIT_REJECT_LOCAL_QUOTA
                } else {
                    wings_abi::SUBMIT_REJECT_TARGET_FULL
                }
            }
            _ => wings_abi::SUBMIT_REJECT_OTHER,
        };
        return (wings_abi::STATUS_OK, code);
    }
    (
        match base_op {
            EffectOp::Request
            | EffectOp::RequestActor
            | EffectOp::CancelRequest
            | EffectOp::Monitor => wings_abi::STATUS_REQUEST_REJECTED,
            EffectOp::Send
            | EffectOp::SendActor
            | EffectOp::SendSelf
            | EffectOp::SendAfterSelf
            | EffectOp::SendAfter
            | EffectOp::SendAfterActor => wings_abi::STATUS_SEND_REJECTED,
            EffectOp::SelfPid
            | EffectOp::SpawnSelf
            | EffectOp::SpawnActor
            | EffectOp::Hostcall
            | EffectOp::AsyncHostcall
            | EffectOp::SuperviseSpawn
            | EffectOp::SuperviseChildPid
            | EffectOp::StopSelf
            | EffectOp::SuperviseStartDynamic
            | EffectOp::SuperviseStopDynamic
            | EffectOp::SuperviseDynamicCount
            | EffectOp::CancelTimer
            | EffectOp::Demonitor
            | EffectOp::DeferReply
            | EffectOp::CompleteReply => wings_abi::STATUS_INVALID_CONTROL,
        },
        0,
    )
}
