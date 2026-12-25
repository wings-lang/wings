use super::ready::WakeSignal;
use super::*;

impl Shared {
    pub(super) fn execute_send_after_fast(
        &self,
        pid: SchedulerPid,
        mut effect: crate::execution::ProcessEffect,
        budget: u64,
    ) -> (u32, i64) {
        let is_try = wings_abi::effect_is_try(effect.operation);
        let base_op = wings_abi::effect_base_op(effect.operation);
        let reject = |code: i64| {
            if is_try {
                (wings_abi::STATUS_OK, code)
            } else {
                (wings_abi::STATUS_SEND_REJECTED, 0)
            }
        };
        if !(0..=86_400_000).contains(&effect.timeout_ms) {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        }
        let target = if base_op == wings_abi::EFFECT_SEND_AFTER_SELF {
            pid
        } else {
            let Some((slot, generation)) =
                wings_abi::decode_capability(self.identity, effect.target)
            else {
                return reject(wings_abi::SUBMIT_REJECT_TARGET_DEAD);
            };
            SchedulerPid {
                scheduler: self.identity,
                slot: slot as u32,
                generation,
            }
        };
        let Some(sender_slot) = self.fast_slots.get(pid.slot as usize) else {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        };
        let Some(sender_module) =
            sender_slot.with_mailbox(pid.generation, self.fast_slot_contention(), |mailbox| {
                (!mailbox.inner.stopping.load(Ordering::Acquire))
                    .then(|| mailbox.inner.module.clone())
            })
        else {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        };
        let Some(sender_module) = sender_module else {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        };
        let Ok(handler) = sender_module.handler_by_index(effect.handler) else {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        };
        let schema = handler.schema();
        if schema.is_system() || schema.reply.is_some() {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        }
        let arguments = effect.arguments.as_slice();
        if crate::message_values::validate_message_payload_with_schemas(
            &schema.parameters,
            arguments,
            false,
            true,
            &effect.lists,
            &effect.bytes,
            &sender_module.manifest().records,
            &sender_module.manifest().list_schemas,
            &sender_module.manifest().map_schemas,
        )
        .is_err()
        {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        }
        let Some(deadline) = self
            .clock
            .now()
            .checked_add(Duration::from_millis(effect.timeout_ms as u64))
        else {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        };
        let Some(target_slot) = self.fast_slots.get(target.slot as usize) else {
            return reject(wings_abi::SUBMIT_REJECT_TARGET_DEAD);
        };
        let mut lists = std::mem::take(&mut effect.lists);
        let mut bytes = std::mem::take(&mut effect.bytes);
        let pushed =
            target_slot.with_mailbox(target.generation, self.fast_slot_contention(), |mailbox| {
                if self.run_queues.closed.load(Ordering::Acquire) {
                    return Err(wings_abi::SUBMIT_REJECT_OTHER);
                }
                if mailbox.inner.stopping.load(Ordering::Acquire) || mailbox.is_retired() {
                    return Err(wings_abi::SUBMIT_REJECT_TARGET_DEAD);
                }
                if !Arc::ptr_eq(&mailbox.inner.module.inner, &handler.module.inner) {
                    return Err(wings_abi::SUBMIT_REJECT_OTHER);
                }
                if !self.timers.try_reserve_slot(self.config.max_timers) {
                    return Err(wings_abi::SUBMIT_REJECT_LOCAL_QUOTA);
                }
                let node_bytes = std::mem::size_of::<ScheduledTimer>()
                    .saturating_sub(std::mem::size_of::<Envelope>());
                let node_charge = match mailbox.inner.account.reserve_checked(Resources {
                    bytes: node_bytes as u64,
                    ..Resources::default()
                }) {
                    Ok(charge) => charge,
                    Err(_) => {
                        self.timers.release_slot();
                        return Err(wings_abi::SUBMIT_REJECT_TARGET_FULL);
                    }
                };
                let mut local_bytes = std::mem::take(&mut bytes);
                let local_lists = std::mem::take(&mut lists);
                if local_bytes
                    .transfer_checked(&mailbox.inner.account)
                    .is_err()
                {
                    self.timers.release_slot();
                    return Err(wings_abi::SUBMIT_REJECT_TARGET_FULL);
                }
                let charge_bytes = match mailbox.inner.account.reserve_envelope_raw(
                    std::mem::size_of::<Envelope>() as u64
                        + MessageArguments::overflow_bytes(arguments.len())
                        + local_lists.overflow_bytes(),
                ) {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        self.timers.release_slot();
                        return Err(wings_abi::SUBMIT_REJECT_TARGET_FULL);
                    }
                };
                let fast_eligible = envelope_fast_eligible(&handler, &local_lists, &local_bytes);
                let Ok(envelope) = Envelope::from_parts(
                    handler.index as u16,
                    fast_eligible,
                    arguments,
                    budget,
                    box_envelope_payload(local_lists, local_bytes),
                    Reply::NONE,
                    charge_bytes,
                    true,
                    false,
                ) else {
                    mailbox
                        .inner
                        .account
                        .release_envelope_raw(u64::from(charge_bytes), 1, false);
                    self.timers.release_slot();
                    return Err(wings_abi::SUBMIT_REJECT_TARGET_FULL);
                };
                mailbox
                    .inner
                    .has_scheduled_timer
                    .store(true, Ordering::Release);
                let (shard_idx, seq) = self.timers.push_admitted(
                    pid,
                    target,
                    deadline,
                    envelope,
                    mailbox.inner.account.clone(),
                    self.replies.clone(),
                    node_charge,
                );
                Ok(wings_abi::encode_timer_handle(self.identity, shard_idx, seq).unwrap_or(0))
            });
        let timer_handle = match pushed {
            Some(Ok(handle)) => handle,
            Some(Err(code)) => return reject(code),
            None => return reject(wings_abi::SUBMIT_REJECT_TARGET_DEAD),
        };
        let inserted_at_head = self.run_queues.publish_earlier_timer(deadline);
        if effect.timeout_ms == 0 {
            self.drain_due_timers(self.clock.now());
        } else if inserted_at_head && effect.timeout_ms < 50 {
            WakeSignal::ALL.fire(&self.run_queues.changed);
        }
        (wings_abi::STATUS_OK, timer_handle)
    }
}
