use std::mem::MaybeUninit;
use std::sync::atomic::Ordering;
use std::time::Duration;

use wings_abi::{
    DecodedEffectOp, EffectOp, EffectRequest, STATUS_CANCELLED, STATUS_INVALID_CONTROL, STATUS_OK,
    STATUS_REQUEST_REJECTED, STATUS_SEND_REJECTED, SUBMIT_REJECT_LOCAL_QUOTA, SUBMIT_REJECT_OTHER,
    SUBMIT_REJECT_TARGET_DEAD, ScalarContext, ValueType,
};

use super::super::*;
use super::FastRequestParams;
use super::thread_request_hint;

fn payload_valid(
    module: &ScalarModule,
    params: &[(String, ValueType)],
    args: &[i64],
    lists: &ListPayload,
    bytes: &BytePayload,
    budget: crate::MessageTransferBudget,
) -> bool {
    crate::message_values::validate_message_payload_with_budget(
        params,
        args,
        false,
        true,
        lists,
        bytes,
        module.manifest().schema_set(),
        budget,
    )
    .is_ok()
}

impl EffectSendTarget {
    fn reject_inline(
        &self,
        is_try: bool,
        output: &mut MaybeUninit<i64>,
        code: i64,
        non_try_status: u32,
    ) -> u32 {
        if self.shared.run_queues.closed.load(Ordering::Acquire) || self.mailbox.is_retired() {
            STATUS_CANCELLED
        } else if is_try {
            output.write(code);
            STATUS_OK
        } else {
            non_try_status
        }
    }

    /// # Safety
    /// `context` must point to the running actor's live `AotHeap` and `request`
    /// must carry valid ABI effect payload descriptors for `context`.
    pub(in crate::scheduler) unsafe fn try_actor_or_request_effect(
        &self,
        context: &mut ScalarContext,
        decoded: DecodedEffectOp,
        request: &EffectRequest,
        output: &mut MaybeUninit<i64>,
        budget: u64,
    ) -> Option<u32> {
        match decoded.op {
            EffectOp::SendActor => {
                // SAFETY: Caller upheld the `context`/`request` ABI validity contract.
                Some(unsafe {
                    self.execute_send_actor_inline(context, decoded, request, output, budget)
                })
            }
            EffectOp::Request | EffectOp::RequestActor => {
                // SAFETY: Caller upheld the `context`/`request` ABI validity contract.
                Some(unsafe {
                    self.execute_request_inline(context, decoded, request, output, budget)
                })
            }
            EffectOp::CancelRequest => Some(self.execute_cancel_inline(request, output)),
            _ => None,
        }
    }

    unsafe fn execute_send_actor_inline(
        &self,
        context: &mut ScalarContext,
        decoded: DecodedEffectOp,
        request: &EffectRequest,
        output: &mut MaybeUninit<i64>,
        budget: u64,
    ) -> u32 {
        let is_try = decoded.is_try;
        let reject = |out: &mut MaybeUninit<i64>, code: i64| {
            self.reject_inline(is_try, out, code, STATUS_SEND_REJECTED)
        };
        if self.mailbox.is_retired()
            || self.mailbox.is_stopping()
            || self.shared.run_queues.closed.load(Ordering::Acquire)
        {
            return reject(output, SUBMIT_REJECT_OTHER);
        }
        let (actor_idx, h_idx) = wings_abi::decode_actor_handler(request.handler as usize);
        let Some(reg_mod) = self.shared.registered_module(actor_idx) else {
            return reject(output, SUBMIT_REJECT_OTHER);
        };
        let Some((slot, generation)) =
            wings_abi::decode_capability(self.shared.identity, request.target)
        else {
            return reject(output, SUBMIT_REJECT_TARGET_DEAD);
        };
        let Some(entry) = self.shared.fast_slots.get(slot) else {
            return reject(output, SUBMIT_REJECT_TARGET_DEAD);
        };
        let mut to_enqueue = None;
        let mut deliver = |target: &SharedMailbox, output: &mut MaybeUninit<i64>| -> u32 {
            let Ok(handler) = reg_mod.handler_by_index(h_idx) else {
                return reject(output, SUBMIT_REJECT_OTHER);
            };
            let schema = handler.schema();
            let export_target = Some(crate::aot_heap::ExportTarget::Params {
                params: &schema.parameters,
                schemas: reg_mod.manifest().schema_set(),
            });
            // SAFETY: `context` holds this actor's active `AotHeap` and valid `request` payload.
            let payload_res = unsafe {
                crate::aot_heap::AotHeap::sync_from_context_ptr(context);
                let res = crate::execution::copy_effect_payload_with_target(
                    context,
                    decoded,
                    request,
                    export_target,
                );
                crate::aot_heap::AotHeap::sync_to_context_ptr(context);
                res
            };
            let (arguments, lists, bytes, _) = match payload_res {
                Ok(p) => p,
                Err(status) => return status,
            };
            if target.is_stopping() || target.is_retired() {
                return reject(output, SUBMIT_REJECT_TARGET_DEAD);
            }
            if handler.fast_meta().is_system()
                || schema.reply.is_some()
                || !payload_valid(
                    &reg_mod,
                    &schema.parameters,
                    arguments.as_slice(),
                    &lists,
                    &bytes,
                    self.shared.config.transfer_budget,
                )
                || !Arc::ptr_eq(&target.inner.module.inner, &reg_mod.inner)
            {
                return reject(output, SUBMIT_REJECT_OTHER);
            }
            match self.shared.admit_and_push_fast(
                target,
                &handler,
                FastMessage {
                    arguments: arguments.as_slice(),
                    lists,
                    bytes,
                    budget,
                    reply: Reply::NONE,
                },
            ) {
                Ok(enqueue) => {
                    to_enqueue = enqueue;
                    output.write(0);
                    STATUS_OK
                }
                Err(None) => STATUS_CANCELLED,
                Err(Some(code)) => reject(output, code),
            }
        };
        let detach = (request.list_mask | request.bytes_mask | request.string_mask) != 0;
        let Some(status) = entry.with_mailbox_or_owned(
            generation,
            self.shared.fast_slot_contention(),
            detach,
            |target| deliver(target, output),
        ) else {
            return reject(output, SUBMIT_REJECT_TARGET_DEAD);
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
        context: &mut ScalarContext,
        decoded: DecodedEffectOp,
        request: &EffectRequest,
        output: &mut MaybeUninit<i64>,
        budget: u64,
    ) -> u32 {
        let is_try = decoded.is_try;
        if self.mailbox.is_retired()
            || self.mailbox.is_stopping()
            || self.shared.run_queues.closed.load(Ordering::Acquire)
        {
            return self.reject_inline(
                is_try,
                output,
                SUBMIT_REJECT_OTHER,
                STATUS_REQUEST_REJECTED,
            );
        }
        let resolved_target =
            self.resolve_export_target(decoded.op, request.target, request.handler as usize);
        let export_target = resolved_target.as_ref().and_then(|t| t.as_export_target());
        // SAFETY: `context` holds this actor's active `AotHeap` and valid `request` payload.
        let payload_res = unsafe {
            crate::aot_heap::AotHeap::sync_from_context_ptr(context);
            let res = crate::execution::copy_effect_payload_with_target(
                context,
                decoded,
                request,
                export_target,
            );
            crate::aot_heap::AotHeap::sync_to_context_ptr(context);
            res
        };
        let (arguments, lists, bytes, completion_ctx) = match payload_res {
            Ok(p) => p,
            Err(status) => return status,
        };
        let is_cross = decoded.op == EffectOp::RequestActor;
        let (status, cap) = self.shared.execute_request_fast(
            Some(self.worker_index),
            self.mailbox.inner.pid(),
            &self.mailbox,
            FastRequestParams {
                is_cross_actor: is_cross,
                is_try,
                target_cap: request.target,
                raw_handler: request.handler as usize,
                callback_idx: request.callback as usize,
                timeout_ms: request.timeout_ms,
                arguments,
                lists,
                bytes,
                completion_ctx,
                budget,
            },
        );
        if status == STATUS_OK {
            output.write(cap);
        }
        status
    }

    fn execute_cancel_inline(&self, request: &EffectRequest, output: &mut MaybeUninit<i64>) -> u32 {
        if request.count != 0
            || request.list_mask != 0
            || request.bytes_mask != 0
            || request.string_mask != 0
        {
            return STATUS_INVALID_CONTROL;
        }
        if self.mailbox.is_retired() || self.shared.run_queues.closed.load(Ordering::Acquire) {
            return STATUS_CANCELLED;
        }
        if self.mailbox.is_stopping() {
            return STATUS_REQUEST_REJECTED;
        }
        let status = self.shared.execute_cancel_fast(
            Some(self.worker_index),
            self.mailbox.inner.pid(),
            request.target,
        );
        if status == STATUS_OK {
            output.write(0);
        }
        status
    }
}

impl Shared {
    fn execute_cancel_fast(
        &self,
        worker_index: Option<usize>,
        pid: SchedulerPid,
        target_cap: i64,
    ) -> u32 {
        match self.requests.cancel_for_fast_delivery(pid, target_cap) {
            Ok((maybe_item, deadline_changed)) => {
                if let Some(item) = maybe_item {
                    self.deliver_ready_completion(worker_index, item);
                }
                if deadline_changed {
                    self.publish_next_deadline();
                }
                wings_abi::STATUS_OK
            }
            Err(_) => wings_abi::STATUS_REQUEST_REJECTED,
        }
    }
    pub(in crate::scheduler) fn execute_request_fast(
        &self,
        worker_index: Option<usize>,
        owner_pid: SchedulerPid,
        owner_mb: &SharedMailbox,
        params: FastRequestParams,
    ) -> (u32, i64) {
        let FastRequestParams {
            is_cross_actor,
            is_try,
            target_cap,
            raw_handler,
            callback_idx,
            timeout_ms,
            arguments,
            mut lists,
            mut bytes,
            completion_ctx,
            budget,
        } = params;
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
            (Some(cb_ty), Some(rep_ty)) => wings_abi::equivalent_types(
                owner_module.manifest().schema_set(),
                cb_ty,
                target_module.manifest().schema_set(),
                rep_ty,
            ),
            _ => false,
        };
        let valid_ctx = match (&callback.schema().context[..], completion_ctx.as_deref()) {
            ([], None) => true,
            (ctx_types, Some(ctx)) => crate::message_values::validate_context_payload_with_limit(
                ctx_types,
                ctx.arguments.as_slice(),
                &ctx.bytes,
                self.config.transfer_budget.max_bytes,
            )
            .is_ok(),
            _ => false,
        };
        if !valid_cb
            || !valid_ctx
            || !payload_valid(
                &target_module,
                &schema.parameters,
                arguments.as_slice(),
                &lists,
                &bytes,
                self.config.transfer_budget,
            )
        {
            return reject(SUBMIT_REJECT_OTHER);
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
            return reject(SUBMIT_REJECT_LOCAL_QUOTA);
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
            Some(ValueType::ListRef(_) | ValueType::MapRef(_) | ValueType::RecordRef(_)) => {
                ListPayload::max_overflow_bytes()
            }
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
                let key = RequestKey {
                    slot: req_index as u32,
                    generation: req_gen,
                };
                match self.admit_and_push_fast(
                    target_mb,
                    &handler,
                    FastMessage {
                        arguments: arguments.as_slice(),
                        lists: std::mem::take(&mut lists),
                        bytes: std::mem::take(&mut bytes),
                        budget,
                        reply: Reply::language(key),
                    },
                ) {
                    Ok(enqueue) => {
                        to_enqueue = enqueue;
                        Ok(())
                    }
                    Err(None) => Err((wings_abi::STATUS_CANCELLED, 0)),
                    Err(Some(code)) => Err(reject(code)),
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
        let decoded = effect.as_ref()?.operation;
        let base_op = decoded.op;
        let is_try = decoded.is_try;
        if matches!(base_op, EffectOp::Request | EffectOp::RequestActor) {
            let owner_mb = self.fast_slots.get(pid.slot as usize).and_then(|entry| {
                entry
                    .with_mailbox(pid.generation, self.fast_slot_contention(), |mb| {
                        (!mb.is_stopping() && !mb.is_retired()).then(|| mb.clone())
                    })
                    .flatten()
            })?;
            let eff = effect.take().expect("process effect");
            let params = FastRequestParams::from_process_effect(
                eff,
                base_op == EffectOp::RequestActor,
                is_try,
                budget,
            );
            return Some(self.execute_request_fast(None, pid, &owner_mb, params));
        }
        if base_op == EffectOp::CancelRequest {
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
                return Some((self.execute_cancel_fast(None, pid, target_cap), 0));
            }
        }
        None
    }
}
