use std::sync::atomic::Ordering;
use std::time::Duration;

use super::super::*;
use super::thread_request_hint;

impl EffectSendTarget {
    pub(in crate::scheduler) unsafe fn try_actor_or_request_effect(
        &self,
        context: &mut wings_abi::ScalarContext,
        request: &wings_abi::EffectRequest,
        output: *mut i64,
        budget: u64,
    ) -> Option<u32> {
        let base_op = wings_abi::effect_base_op(request.operation);
        match base_op {
            wings_abi::EFFECT_SEND_ACTOR => {
                Some(unsafe { self.execute_send_actor_inline(context, request, output, budget) })
            }
            wings_abi::EFFECT_REQUEST | wings_abi::EFFECT_REQUEST_ACTOR => {
                Some(unsafe { self.execute_request_inline(context, request, output, budget) })
            }
            wings_abi::EFFECT_CANCEL_REQUEST if !wings_abi::effect_is_try(request.operation) => {
                Some(self.execute_cancel_inline(request, output))
            }
            _ => None,
        }
    }

    unsafe fn execute_send_actor_inline(
        &self,
        context: &mut wings_abi::ScalarContext,
        request: &wings_abi::EffectRequest,
        output: *mut i64,
        budget: u64,
    ) -> u32 {
        let is_try = wings_abi::effect_is_try(request.operation);
        let reject = |code: i64| {
            if self.shared.run_queues.closed.load(Ordering::Acquire) || self.mailbox.is_retired() {
                wings_abi::STATUS_CANCELLED
            } else if is_try {
                unsafe { output.write(code) };
                wings_abi::STATUS_OK
            } else {
                wings_abi::STATUS_SEND_REJECTED
            }
        };
        if self.mailbox.is_retired()
            || self.mailbox.is_stopping()
            || self.shared.run_queues.closed.load(Ordering::Acquire)
        {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        }
        let (actor_idx, h_idx) = wings_abi::decode_actor_handler(request.handler as usize);
        let Some(reg_mod) = self.shared.registered_module(actor_idx) else {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        };
        let Some((slot, generation)) =
            wings_abi::decode_capability(self.shared.identity, request.target)
        else {
            return reject(wings_abi::SUBMIT_REJECT_TARGET_DEAD);
        };
        let mut to_enqueue = None;
        let outcome = self.shared.fast_slots.get(slot).and_then(|entry| {
            entry.with_mailbox(generation, self.shared.fast_slot_contention(), |target| {
                unsafe { crate::aot_heap::AotHeap::sync_from_context_ptr(context) };
                let payload_res =
                    unsafe { crate::execution::copy_effect_payload(context, request) };
                unsafe { crate::aot_heap::AotHeap::sync_to_context_ptr(context) };
                let (arguments, lists, mut bytes, _) = match payload_res {
                    Ok(p) => p,
                    Err(status) => return status,
                };
                let Ok(handler) = reg_mod.handler_by_index(h_idx) else {
                    return reject(wings_abi::SUBMIT_REJECT_OTHER);
                };
                let schema = handler.schema();
                if target.is_stopping() || target.is_retired() {
                    return reject(wings_abi::SUBMIT_REJECT_TARGET_DEAD);
                }
                if handler.fast_meta().is_system()
                    || schema.reply.is_some()
                    || crate::message_values::validate_message_payload_with_schemas(
                        &schema.parameters,
                        arguments.as_slice(),
                        false,
                        true,
                        &lists,
                        &bytes,
                        &reg_mod.manifest().records,
                        &reg_mod.manifest().list_schemas,
                        &reg_mod.manifest().map_schemas,
                    )
                    .is_err()
                    || !Arc::ptr_eq(&target.inner.module.inner, &reg_mod.inner)
                {
                    return reject(wings_abi::SUBMIT_REJECT_OTHER);
                }
                if bytes.transfer(&target.inner.account).is_err() {
                    return reject(wings_abi::SUBMIT_REJECT_TARGET_FULL);
                }
                let Ok(charge_bytes) = target.inner.account.reserve_envelope_raw(
                    std::mem::size_of::<Envelope>() as u64
                        + MessageArguments::overflow_bytes(arguments.as_slice().len())
                        + lists.overflow_bytes(),
                ) else {
                    return reject(wings_abi::SUBMIT_REJECT_TARGET_FULL);
                };
                let fast_eligible = envelope_fast_eligible(&handler, &lists, &bytes);
                let Ok(message) = Envelope::from_parts(
                    handler.index as u16,
                    fast_eligible,
                    arguments.as_slice(),
                    budget,
                    box_envelope_payload(lists, bytes),
                    Reply::NONE,
                    charge_bytes,
                    true,
                    false,
                ) else {
                    target
                        .inner
                        .account
                        .release_envelope_raw(u64::from(charge_bytes), 1, false);
                    return reject(wings_abi::SUBMIT_REJECT_TARGET_FULL);
                };
                match target.try_push_fast(&self.shared.run_queues.closed, message) {
                    Ok(already_active) => {
                        if !already_active {
                            to_enqueue = Some(target.clone());
                        }
                        unsafe { output.write(0) };
                        wings_abi::STATUS_OK
                    }
                    Err(FastPushError::ResourceExhausted) => {
                        reject(wings_abi::SUBMIT_REJECT_TARGET_FULL)
                    }
                    Err(FastPushError::ClosedOrStopped) => {
                        if self.shared.run_queues.closed.load(Ordering::Acquire) {
                            wings_abi::STATUS_CANCELLED
                        } else {
                            reject(wings_abi::SUBMIT_REJECT_TARGET_DEAD)
                        }
                    }
                }
            })
        });
        let Some(status) = outcome else {
            return reject(wings_abi::SUBMIT_REJECT_TARGET_DEAD);
        };
        if let Some(target) = to_enqueue {
            self.shared
                .run_queues
                .enqueue_lifo_pushed(self.worker_index, target);
        }
        status
    }

    unsafe fn execute_request_inline(
        &self,
        context: &mut wings_abi::ScalarContext,
        request: &wings_abi::EffectRequest,
        output: *mut i64,
        budget: u64,
    ) -> u32 {
        let is_try = wings_abi::effect_is_try(request.operation);
        let reject = || {
            if self.shared.run_queues.closed.load(Ordering::Acquire) || self.mailbox.is_retired() {
                wings_abi::STATUS_CANCELLED
            } else if is_try {
                unsafe { output.write(wings_abi::SUBMIT_REJECT_OTHER) };
                wings_abi::STATUS_OK
            } else {
                wings_abi::STATUS_REQUEST_REJECTED
            }
        };
        if self.mailbox.is_retired()
            || self.mailbox.is_stopping()
            || self.shared.run_queues.closed.load(Ordering::Acquire)
        {
            return reject();
        }
        unsafe { crate::aot_heap::AotHeap::sync_from_context_ptr(context) };
        let payload_res = unsafe { crate::execution::copy_effect_payload(context, request) };
        unsafe { crate::aot_heap::AotHeap::sync_to_context_ptr(context) };
        let (arguments, lists, bytes, completion_ctx) = match payload_res {
            Ok(p) => p,
            Err(status) => return status,
        };
        let is_cross =
            wings_abi::effect_base_op(request.operation) == wings_abi::EFFECT_REQUEST_ACTOR;
        let (status, cap) = self.shared.execute_request_fast(
            Some(self.worker_index),
            self.mailbox.inner.pid(),
            &self.mailbox,
            is_cross,
            is_try,
            request.target,
            request.handler as usize,
            request.callback as usize,
            request.timeout_ms,
            arguments,
            lists,
            bytes,
            completion_ctx,
            budget,
        );
        if status == wings_abi::STATUS_OK {
            unsafe { output.write(cap) };
        }
        status
    }

    fn execute_cancel_inline(&self, request: &wings_abi::EffectRequest, output: *mut i64) -> u32 {
        if request.count != 0
            || request.list_mask != 0
            || request.bytes_mask != 0
            || request.string_mask != 0
        {
            return wings_abi::STATUS_INVALID_CONTROL;
        }
        if self.mailbox.is_retired() || self.shared.run_queues.closed.load(Ordering::Acquire) {
            return wings_abi::STATUS_CANCELLED;
        }
        if self.mailbox.is_stopping() {
            return wings_abi::STATUS_REQUEST_REJECTED;
        }
        match self
            .shared
            .requests
            .cancel_for_fast_delivery(self.mailbox.inner.pid(), request.target)
        {
            Ok((maybe_item, deadline_changed)) => {
                if let Some(item) = maybe_item {
                    self.shared
                        .deliver_ready_completion(Some(self.worker_index), item);
                }
                if deadline_changed {
                    self.shared.publish_next_deadline();
                }
                unsafe { output.write(0) };
                wings_abi::STATUS_OK
            }
            Err(_) => wings_abi::STATUS_REQUEST_REJECTED,
        }
    }
}

impl Shared {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::scheduler) fn execute_request_fast(
        &self,
        worker_index: Option<usize>,
        owner_pid: SchedulerPid,
        owner_mb: &SharedMailbox,
        is_cross_actor: bool,
        is_try: bool,
        target_cap: i64,
        raw_handler: usize,
        callback_idx: usize,
        timeout_ms: i64,
        arguments: MessageArguments,
        mut lists: ListPayload,
        mut bytes: BytePayload,
        completion_ctx: Option<Box<crate::message_values::CompletionContext>>,
        budget: u64,
    ) -> (u32, i64) {
        let reject = |code: i64| {
            if is_try {
                (wings_abi::STATUS_OK, code)
            } else {
                (wings_abi::STATUS_REQUEST_REJECTED, 0)
            }
        };
        if !(0..=86_400_000).contains(&timeout_ms) {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        }
        let owner_module = &owner_mb.inner.module;
        let (target_module, handler_idx) = if is_cross_actor {
            let (actor_idx, h_idx) = wings_abi::decode_actor_handler(raw_handler);
            let Some(reg_mod) = self.registered_module(actor_idx) else {
                return reject(wings_abi::SUBMIT_REJECT_OTHER);
            };
            (reg_mod, h_idx)
        } else {
            (owner_module.clone(), raw_handler)
        };
        let Ok(handler) = target_module.handler_by_index(handler_idx) else {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        };
        let schema = handler.schema();
        if handler.fast_meta().is_system()
            || !schema.reply.is_some_and(|ty| ty.is_supported_reply())
        {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        }
        let Ok(callback) = owner_module.handler_by_index(callback_idx) else {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        };
        if !callback.fast_meta().is_completion() {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        }
        let valid_cb = match (callback.schema().completion_reply(), schema.reply) {
            (Some(cb_ty), Some(rep_ty)) => wings_abi::equivalent_types_with_schemas(
                &owner_module.manifest().records,
                &owner_module.manifest().list_schemas,
                &owner_module.manifest().map_schemas,
                cb_ty,
                &target_module.manifest().records,
                &target_module.manifest().list_schemas,
                &target_module.manifest().map_schemas,
                rep_ty,
            ),
            _ => false,
        };
        let valid_ctx = match (&callback.schema().context[..], completion_ctx.as_deref()) {
            ([], None) => true,
            (ctx_types, Some(ctx)) => crate::message_values::validate_context_payload(
                ctx_types,
                ctx.arguments.as_slice(),
                &ctx.bytes,
            )
            .is_ok(),
            _ => false,
        };
        if !valid_cb
            || !valid_ctx
            || crate::message_values::validate_message_payload_with_schemas(
                &schema.parameters,
                arguments.as_slice(),
                false,
                true,
                &lists,
                &bytes,
                &target_module.manifest().records,
                &target_module.manifest().list_schemas,
                &target_module.manifest().map_schemas,
            )
            .is_err()
        {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        }
        let Some(deadline) = self
            .clock
            .now()
            .checked_add(Duration::from_millis(timeout_ms as u64))
        else {
            return reject(wings_abi::SUBMIT_REJECT_OTHER);
        };
        let Some((slot, generation)) = wings_abi::decode_capability(self.identity, target_cap)
        else {
            return reject(wings_abi::SUBMIT_REJECT_TARGET_DEAD);
        };
        let target_pid = SchedulerPid {
            scheduler: self.identity,
            slot: slot as u32,
            generation,
        };
        let Some(target_entry) = self.fast_slots.get(slot) else {
            return reject(wings_abi::SUBMIT_REJECT_TARGET_DEAD);
        };
        let hint = worker_index.unwrap_or_else(thread_request_hint);
        let Some((req_index, req_gen)) = self.requests.claim_slot(hint) else {
            return reject(wings_abi::SUBMIT_REJECT_LOCAL_QUOTA);
        };
        let Some(capability) =
            wings_abi::encode_request_capability(self.identity, req_index as u32, req_gen)
        else {
            self.requests.abort_claim(req_index);
            return reject(wings_abi::SUBMIT_REJECT_LOCAL_QUOTA);
        };
        let owner_account = &owner_mb.inner.account;
        let Ok(request_charge) = owner_account.reserve(Resources {
            requests: 1,
            ..Resources::default()
        }) else {
            self.requests.abort_claim(req_index);
            return reject(wings_abi::SUBMIT_REJECT_LOCAL_QUOTA);
        };
        let list_overflow = match callback.schema().completion_reply() {
            Some(wings_abi::ValueType::ListRef)
            | Some(wings_abi::ValueType::TypedListRef(_))
            | Some(wings_abi::ValueType::MapRef(_))
            | Some(wings_abi::ValueType::RecordRef(_)) => ListPayload::max_overflow_bytes(),
            _ => 0,
        };
        let Ok(completion_charge) = owner_account.reserve(Resources {
            messages: 1,
            bytes: std::mem::size_of::<Envelope>() as u64
                + MessageArguments::overflow_bytes(callback.schema().parameters.len())
                + list_overflow,
            ..Resources::default()
        }) else {
            drop(request_charge);
            self.requests.abort_claim(req_index);
            return reject(wings_abi::SUBMIT_REJECT_LOCAL_QUOTA);
        };

        let pending = Pending {
            owner: owner_pid,
            target: target_pid,
            capability,
            deadline,
            created_ns: crate::latency::monotonic_ns(),
            outcome: None,
            publisher: true,
            delivering: false,
            owner_retired: false,
            completion: Some(Completion {
                io_cancel: None,
                owner_account: owner_account.clone(),
                handler: callback.clone(),
                max_steps: budget,
                charge: completion_charge,
                context: completion_ctx,
            }),
            _charge: request_charge,
        };
        self.requests.stage_claim(req_index, pending);
        let mut to_enqueue = None;

        let pushed = target_entry.with_mailbox(
            generation,
            self.fast_slot_contention(),
            |target_mb| -> Result<(), (u32, i64)> {
                if self.run_queues.closed.load(Ordering::Acquire) {
                    return Err((wings_abi::STATUS_CANCELLED, 0));
                }
                if target_mb.is_stopping() || target_mb.is_retired() {
                    return Err(reject(wings_abi::SUBMIT_REJECT_TARGET_DEAD));
                }
                if owner_mb.is_stopping()
                    || owner_mb.is_retired()
                    || !Arc::ptr_eq(&target_mb.inner.module.inner, &target_module.inner)
                {
                    return Err(reject(wings_abi::SUBMIT_REJECT_OTHER));
                }
                let local_lists = std::mem::take(&mut lists);
                let mut local_bytes = std::mem::take(&mut bytes);
                if local_bytes.transfer(&target_mb.inner.account).is_err() {
                    return Err(reject(wings_abi::SUBMIT_REJECT_TARGET_FULL));
                }
                let Ok(charge_bytes) = target_mb.inner.account.reserve_envelope_raw(
                    std::mem::size_of::<Envelope>() as u64
                        + MessageArguments::overflow_bytes(arguments.as_slice().len())
                        + local_lists.overflow_bytes(),
                ) else {
                    return Err(reject(wings_abi::SUBMIT_REJECT_TARGET_FULL));
                };
                let fast_eligible = envelope_fast_eligible(&handler, &local_lists, &local_bytes);
                let key = RequestKey {
                    slot: req_index as u32,
                    generation: req_gen,
                };
                let Ok(message) = Envelope::from_parts(
                    handler.index as u16,
                    fast_eligible,
                    arguments.as_slice(),
                    budget,
                    box_envelope_payload(local_lists, local_bytes),
                    Reply::language(key),
                    charge_bytes,
                    true,
                    false,
                ) else {
                    target_mb
                        .inner
                        .account
                        .release_envelope_raw(u64::from(charge_bytes), 1, false);
                    return Err(reject(wings_abi::SUBMIT_REJECT_TARGET_FULL));
                };
                match target_mb.try_push_fast(&self.run_queues.closed, message) {
                    Ok(already_active) => {
                        if !already_active {
                            to_enqueue = Some(target_mb.clone());
                        }
                        Ok(())
                    }
                    Err(FastPushError::ResourceExhausted) => {
                        Err(reject(wings_abi::SUBMIT_REJECT_TARGET_FULL))
                    }
                    Err(FastPushError::ClosedOrStopped) => {
                        if self.run_queues.closed.load(Ordering::Acquire) {
                            Err((wings_abi::STATUS_CANCELLED, 0))
                        } else {
                            Err(reject(wings_abi::SUBMIT_REJECT_TARGET_DEAD))
                        }
                    }
                }
            },
        );

        match pushed {
            Some(Ok(())) => {
                let (maybe_item, deadline_changed) = self.requests.finish_stage(req_index);
                if let Some(item) = maybe_item {
                    self.deliver_ready_completion(worker_index, item);
                    if deadline_changed {
                        self.publish_next_deadline();
                    }
                } else if timeout_ms == 0 {
                    self.drain_due_requests(self.clock.now());
                    self.publish_next_deadline();
                } else if self.run_queues.publish_earlier_timer(deadline) && timeout_ms < 50 {
                    self.run_queues.changed.wake_one_other(0);
                }
                if let Some(mb) = to_enqueue {
                    if let Some(w) = worker_index {
                        self.run_queues.enqueue_lifo_pushed(w, mb);
                    } else {
                        self.run_queues.enqueue_fast_pushed(mb);
                    }
                }
                (wings_abi::STATUS_OK, capability)
            }
            Some(Err((status, val))) => {
                let _ = self.requests.disarm_and_abort(req_index);
                (status, val)
            }
            None => {
                let _ = self.requests.disarm_and_abort(req_index);
                reject(wings_abi::SUBMIT_REJECT_TARGET_DEAD)
            }
        }
    }

    pub(in crate::scheduler) fn try_process_request_or_cancel_fast(
        &self,
        pid: SchedulerPid,
        effect: &mut Option<crate::execution::ProcessEffect>,
        budget: u64,
    ) -> Option<(u32, i64)> {
        if self.run_queues.closed.load(Ordering::Acquire) || self.identity != pid.scheduler {
            return None;
        }
        let op = effect.as_ref()?.operation;
        let base_op = wings_abi::effect_base_op(op);
        let is_try = wings_abi::effect_is_try(op);
        if matches!(
            base_op,
            wings_abi::EFFECT_REQUEST | wings_abi::EFFECT_REQUEST_ACTOR
        ) {
            let owner_mb = self.fast_slots.get(pid.slot as usize).and_then(|entry| {
                entry
                    .with_mailbox(pid.generation, self.fast_slot_contention(), |mb| {
                        (!mb.is_stopping() && !mb.is_retired()).then(|| mb.clone())
                    })
                    .flatten()
            })?;
            let eff = effect.take().expect("process effect");
            return Some(self.execute_request_fast(
                None,
                pid,
                &owner_mb,
                base_op == wings_abi::EFFECT_REQUEST_ACTOR,
                is_try,
                eff.target,
                eff.handler,
                eff.callback,
                eff.timeout_ms,
                eff.arguments,
                eff.lists,
                eff.bytes,
                eff.context,
                budget,
            ));
        }
        if op == wings_abi::EFFECT_CANCEL_REQUEST {
            let eff_ref = effect.as_ref().expect("process effect");
            if !eff_ref.arguments.is_empty() || eff_ref.lists.mask != 0 || eff_ref.bytes.mask != 0 {
                return None;
            }
            let live = self.fast_slots.get(pid.slot as usize).and_then(|entry| {
                entry.with_mailbox(pid.generation, self.fast_slot_contention(), |mb| {
                    !mb.is_stopping() && !mb.is_retired()
                })
            });
            if live == Some(true) {
                let target_cap = eff_ref.target;
                let _ = effect.take();
                return Some(
                    match self.requests.cancel_for_fast_delivery(pid, target_cap) {
                        Ok((maybe_item, deadline_changed)) => {
                            if let Some(item) = maybe_item {
                                self.deliver_ready_completion(None, item);
                            }
                            if deadline_changed {
                                self.publish_next_deadline();
                            }
                            (wings_abi::STATUS_OK, 0)
                        }
                        Err(_) => (wings_abi::STATUS_REQUEST_REJECTED, 0),
                    },
                );
            }
        }
        None
    }
}
