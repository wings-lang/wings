use super::*;

impl Shared {
    pub(super) fn execute_supervise_start_dynamic(
        &self,
        sup_pid: SchedulerPid,
        parent: &SharedMailbox,
        actor_idx: usize,
        arguments: &[i64],
        lists: &ListPayload,
        bytes: &BytePayload,
    ) -> Result<i64, String> {
        if self.run_queues.closed.load(Ordering::Acquire)
            || parent.is_stopping()
            || parent.is_retired()
        {
            return Err(crate::RuntimeError::SchedulerClosed.into());
        }
        let Some(spec) = parent.inner.module.manifest().supervisor.as_ref() else {
            return Err("SuperviseStartDynamic requires a supervisor module".into());
        };
        let Some(dyn_spec) = &spec.dynamic else {
            return Err("supervisor has no dynamic child spec".into());
        };
        let target_mod = self
            .registered_module(actor_idx)
            .ok_or_else(|| String::from("supervisor dynamic child module is not registered"))?;
        if target_mod.manifest().process != dyn_spec.actor {
            return Err("supervisor dynamic child actor does not match manifest spec".into());
        }
        {
            let state = self.lock();
            if state.closed || !state.sup_tree.has_dynamic_capacity(sup_pid) {
                return Ok(0);
            }
        }
        let Ok((child_pid, child_cap)) = self.spawn_child_with_args_at_depth(
            &target_mod,
            parent,
            spawn::SpawnInitArgs {
                arguments,
                lists,
                bytes,
            },
            1,
        ) else {
            return Ok(0);
        };
        let attach_res = {
            let mut state = self.lock();
            if state.closed {
                Err(())
            } else {
                state
                    .sup_tree
                    .attach_dynamic_child(sup_pid, child_pid, child_cap)
            }
        };
        match attach_res {
            Ok(()) => Ok(child_cap),
            Err(()) => {
                if let Some(cleanup) = self.stop_actor_internal(child_pid, 0, false) {
                    self.process_supervisor_cleanup(cleanup);
                }
                Ok(0)
            }
        }
    }

    pub(super) fn execute_supervise_stop_dynamic(
        &self,
        sup_pid: SchedulerPid,
        child_cap: i64,
    ) -> i64 {
        let Some((slot, generation)) = wings_abi::decode_capability(self.identity, child_cap)
        else {
            return 0;
        };
        let child_pid = SchedulerPid {
            scheduler: self.identity,
            slot: slot as u32,
            generation,
        };
        let detached = {
            let mut state = self.lock();
            if state.closed {
                false
            } else {
                state.sup_tree.detach_dynamic_child(sup_pid, child_pid)
            }
        };
        if !detached {
            return 0;
        }
        if let Some(cleanup) = self.stop_actor_internal(child_pid, 0, false) {
            self.process_supervisor_cleanup(cleanup);
        }
        1
    }

    pub(super) fn stop_actor_internal(
        &self,
        pid: SchedulerPid,
        exit_reason: i64,
        escalating: bool,
    ) -> Option<sup_tree::SupervisorCleanup> {
        let mut state = self.lock();
        if state.closed {
            return None;
        }
        let Ok(actor) = state.actor_mut(self.identity, pid) else {
            return None;
        };
        actor.mailbox.mark_stopping();
        actor.mailbox.inner.cancel();
        let detached = self.fast_slots[pid.slot as usize].detach();
        let unowned = {
            let mut exec = actor.mailbox.exec_lock();
            if exec.owner().is_none() {
                exec.set_retired(true);
                true
            } else {
                false
            }
        };
        let retired = if unowned {
            state.retire_with_reason(self.identity, pid, exit_reason)
        } else {
            if escalating {
                state.sup_tree.mark_escalating(pid);
            }
            None
        };
        let wake = state
            .maintain(self.identity)
            .combine(state.wake_all_parked());
        self.publish_signal(&mut state);
        drop(state);
        if let Some(detached) = detached {
            detached.reclaim(self.fast_slot_contention());
        }
        let sup_cleanup = if let Some(mut retired) = retired {
            let had_timers = retired
                .actor
                .mailbox
                .inner
                .has_scheduled_timer
                .load(Ordering::Acquire);
            retired.actor.mailbox.retire_clear();
            if had_timers {
                self.timers.drain_for_target(pid, &mut retired.timers);
                if !retired.timers.is_empty() {
                    self.publish_next_deadline();
                }
            }
            clear_timers(&mut retired.timers);
            clear_monitors(&mut retired.monitors);
            self.fail_deferred_for_owner(pid, &retired.actor.mailbox);
            drop(retired.actor);
            Some(retired.sup_cleanup)
        } else {
            None
        };
        wake.fire(&self.run_queues.changed);
        sup_cleanup
    }

    pub(super) fn enqueue_supervisor_start(
        &self,
        sup_pid: SchedulerPid,
        start_handler: u16,
    ) -> bool {
        let mut state = self.lock();
        if state.closed {
            return true;
        }
        let Ok(actor) = state.actor_mut(self.identity, sup_pid) else {
            return true;
        };
        if actor.mailbox.is_stopping() {
            return true;
        }
        let Ok(charge_bytes) = actor
            .account()
            .reserve_envelope_raw(std::mem::size_of::<Envelope>() as u64)
        else {
            return false;
        };
        let Ok(message) = Envelope::from_parts(
            start_handler,
            false,
            &[],
            wings_abi::DEFAULT_MAX_STEPS,
            None,
            Reply::NONE,
            charge_bytes,
            true,
            false,
        ) else {
            actor
                .account()
                .release_envelope_raw(u64::from(charge_bytes), 1, false);
            return false;
        };
        if actor.mailbox.push(message).is_err() {
            return false;
        }
        let wake = state.enqueue(sup_pid);
        self.publish_signal(&mut state);
        drop(state);
        wake.fire(&self.run_queues.changed);
        true
    }
}
