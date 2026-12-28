use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use wings_abi::{
    ChildRestart, MAX_SUPERVISOR_DEPTH, STATUS_FAILED, STATUS_INVALID_CONTROL, STATUS_OK,
    STATUS_SPAWN_REJECTED, ScalarContext, SupervisorSpec, SupervisorStrategy,
};

use super::*;
use crate::RestartPolicy;
use crate::supervision::RestartHistory;

pub(super) struct SupervisorNode {
    spec: SupervisorSpec,
    history: RestartHistory,
    children: Vec<Option<(SchedulerPid, i64)>>,
    dynamic_children: Vec<(SchedulerPid, i64)>,
    _charge: Reservation,
}

pub(super) struct SupervisorRestart {
    pub(super) supervisor: SchedulerPid,
    pub(super) siblings_to_stop: Vec<SchedulerPid>,
    pub(super) start_handlers: Vec<u16>,
}

#[derive(Default)]
pub(super) struct SupervisorCleanup {
    pub(super) children_to_stop: Vec<SchedulerPid>,
    pub(super) restarts: Vec<SupervisorRestart>,
    pub(super) escalate_supervisors: Vec<SchedulerPid>,
    pub(super) dropped_nodes: Vec<SupervisorNode>,
}

impl SupervisorCleanup {
    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.children_to_stop.is_empty()
            && self.restarts.is_empty()
            && self.escalate_supervisors.is_empty()
            && self.dropped_nodes.is_empty()
    }
}

#[derive(Default)]
pub(super) struct SupTree {
    supervisors: HashMap<SchedulerPid, SupervisorNode>,
    child_to_parent: HashMap<SchedulerPid, (SchedulerPid, usize)>,
    dynamic_to_parent: HashMap<SchedulerPid, SchedulerPid>,
    escalating: HashSet<SchedulerPid>,
}

impl SupTree {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn build_node(
        account: &ResourceAccount,
        spec: &SupervisorSpec,
    ) -> Result<SupervisorNode, String> {
        let policy = if spec.max_restarts == 0 {
            RestartPolicy::Never
        } else {
            RestartPolicy::OnFailure {
                max_restarts: spec.max_restarts as usize,
                within: Duration::from_millis(spec.within_ms),
            }
        };
        let history = RestartHistory::new(policy)?;
        let bytes = std::mem::size_of::<SupervisorNode>()
            + spec.children.len() * std::mem::size_of::<Option<(SchedulerPid, i64)>>()
            + (spec.max_restarts as usize) * std::mem::size_of::<Option<Instant>>();
        let charge = account.reserve(Resources {
            bytes: bytes as u64,
            ..Resources::default()
        })?;
        let mut children = Vec::new();
        children
            .try_reserve_exact(spec.children.len())
            .map_err(|err| err.to_string())?;
        children.resize(spec.children.len(), None);
        Ok(SupervisorNode {
            spec: spec.clone(),
            history,
            children,
            dynamic_children: Vec::new(),
            _charge: charge,
        })
    }

    pub(super) fn insert_supervisor(&mut self, pid: SchedulerPid, node: SupervisorNode) {
        self.supervisors.insert(pid, node);
    }

    pub(super) fn mark_escalating(&mut self, pid: SchedulerPid) {
        self.escalating.insert(pid);
    }

    pub(super) fn take_escalating(&mut self, pid: SchedulerPid) -> bool {
        self.escalating.remove(&pid)
    }

    pub(super) fn attach_child(
        &mut self,
        sup_pid: SchedulerPid,
        child_idx: usize,
        child_pid: SchedulerPid,
        child_cap: i64,
    ) -> Result<Option<SchedulerPid>, ()> {
        let Some(node) = self.supervisors.get_mut(&sup_pid) else {
            return Err(());
        };
        if child_idx >= node.children.len() {
            return Err(());
        }
        let displaced = node.children[child_idx].replace((child_pid, child_cap));
        if let Some((old_pid, _)) = displaced {
            self.child_to_parent.remove(&old_pid);
        }
        self.child_to_parent.insert(child_pid, (sup_pid, child_idx));
        Ok(displaced.map(|(old_pid, _)| old_pid))
    }

    pub(super) fn child_capability(&self, sup_pid: SchedulerPid, child_idx: usize) -> Option<i64> {
        self.supervisors
            .get(&sup_pid)
            .and_then(|node| node.children.get(child_idx))
            .and_then(|slot| slot.map(|(_, cap)| cap))
    }

    pub(super) fn dynamic_count(&self, sup_pid: SchedulerPid) -> Option<usize> {
        self.supervisors
            .get(&sup_pid)
            .map(|node| node.dynamic_children.len())
    }

    pub(super) fn has_dynamic_capacity(&self, sup_pid: SchedulerPid) -> bool {
        self.supervisors.get(&sup_pid).is_some_and(|node| {
            node.spec.dynamic.as_ref().is_some_and(|dyn_spec| {
                node.dynamic_children.len() < dyn_spec.max_children as usize
            })
        })
    }

    pub(super) fn attach_dynamic_child(
        &mut self,
        sup_pid: SchedulerPid,
        child_pid: SchedulerPid,
        child_cap: i64,
    ) -> Result<(), ()> {
        let Some(node) = self.supervisors.get_mut(&sup_pid) else {
            return Err(());
        };
        let Some(dyn_spec) = &node.spec.dynamic else {
            return Err(());
        };
        if node.dynamic_children.len() >= dyn_spec.max_children as usize {
            return Err(());
        }
        node.dynamic_children.push((child_pid, child_cap));
        self.dynamic_to_parent.insert(child_pid, sup_pid);
        Ok(())
    }

    pub(super) fn detach_dynamic_child(
        &mut self,
        sup_pid: SchedulerPid,
        child_pid: SchedulerPid,
    ) -> bool {
        if self.dynamic_to_parent.get(&child_pid) != Some(&sup_pid) {
            return false;
        }
        self.dynamic_to_parent.remove(&child_pid);
        if let Some(node) = self.supervisors.get_mut(&sup_pid) {
            node.dynamic_children.retain(|(p, _)| *p != child_pid);
        }
        true
    }

    pub(super) fn on_actor_retire(
        &mut self,
        pid: SchedulerPid,
        exit_reason: i64,
        closed: bool,
        now: Instant,
    ) -> SupervisorCleanup {
        let mut cleanup = SupervisorCleanup::default();
        self.escalating.remove(&pid);

        if let Some(mut node) = self.supervisors.remove(&pid) {
            for (child_pid, _) in node.dynamic_children.drain(..).rev() {
                self.dynamic_to_parent.remove(&child_pid);
                cleanup.children_to_stop.push(child_pid);
            }
            for (child_pid, _) in node.children.drain(..).rev().flatten() {
                self.child_to_parent.remove(&child_pid);
                cleanup.children_to_stop.push(child_pid);
            }
            cleanup.dropped_nodes.push(node);
        }

        if let Some(parent_pid) = self.dynamic_to_parent.remove(&pid)
            && let Some(parent) = self.supervisors.get_mut(&parent_pid)
        {
            parent.dynamic_children.retain(|(p, _)| *p != pid);
            if !closed && let Some(dyn_spec) = &parent.spec.dynamic {
                let counts_as_failure = match dyn_spec.restart {
                    ChildRestart::Temporary => false,
                    ChildRestart::Transient => exit_reason != 0,
                    ChildRestart::Permanent => true,
                };
                if counts_as_failure {
                    if parent.history.admit(now) {
                        parent.history.record(now);
                    } else {
                        cleanup.escalate_supervisors.push(parent_pid);
                    }
                }
            }
        }

        if let Some((parent_pid, child_idx)) = self.child_to_parent.remove(&pid)
            && let Some(parent) = self.supervisors.get_mut(&parent_pid)
        {
            if parent
                .children
                .get(child_idx)
                .is_some_and(|slot| slot.is_some_and(|(p, _)| p == pid))
            {
                parent.children[child_idx] = None;
            }
            if closed {
                return cleanup;
            }
            let should_restart = match parent.spec.children[child_idx].restart {
                ChildRestart::Temporary => false,
                ChildRestart::Transient => exit_reason != 0,
                ChildRestart::Permanent => true,
            };
            if !should_restart {
                return cleanup;
            }
            if parent.history.admit(now) {
                parent.history.record(now);
                match parent.spec.strategy {
                    SupervisorStrategy::OneForOne => {
                        let start_handler = parent.spec.children[child_idx].start_handler;
                        cleanup.restarts.push(SupervisorRestart {
                            supervisor: parent_pid,
                            siblings_to_stop: Vec::new(),
                            start_handlers: vec![start_handler],
                        });
                    }
                    SupervisorStrategy::OneForAll => {
                        let mut siblings_to_stop = Vec::new();
                        for slot in parent.children.iter_mut().rev() {
                            if let Some((sib_pid, _)) = slot.take() {
                                self.child_to_parent.remove(&sib_pid);
                                siblings_to_stop.push(sib_pid);
                            }
                        }
                        let start_handlers = parent
                            .spec
                            .children
                            .iter()
                            .filter(|c| c.restart != ChildRestart::Temporary)
                            .map(|c| c.start_handler)
                            .collect();
                        cleanup.restarts.push(SupervisorRestart {
                            supervisor: parent_pid,
                            siblings_to_stop,
                            start_handlers,
                        });
                    }
                    SupervisorStrategy::RestForOne => {
                        let mut siblings_to_stop = Vec::new();
                        for slot in parent.children[child_idx + 1..].iter_mut().rev() {
                            if let Some((sib_pid, _)) = slot.take() {
                                self.child_to_parent.remove(&sib_pid);
                                siblings_to_stop.push(sib_pid);
                            }
                        }
                        let start_handlers = parent.spec.children[child_idx..]
                            .iter()
                            .enumerate()
                            .filter(|(offset, c)| {
                                *offset == 0 || c.restart != ChildRestart::Temporary
                            })
                            .map(|(_, c)| c.start_handler)
                            .collect();
                        cleanup.restarts.push(SupervisorRestart {
                            supervisor: parent_pid,
                            siblings_to_stop,
                            start_handlers,
                        });
                    }
                }
            } else {
                cleanup.escalate_supervisors.push(parent_pid);
            }
        }

        cleanup
    }

    pub(super) fn drain_all(&mut self) -> Vec<SupervisorNode> {
        self.child_to_parent.clear();
        self.dynamic_to_parent.clear();
        self.escalating.clear();
        self.supervisors.drain().map(|(_, node)| node).collect()
    }
}

struct SupBootContext<'a> {
    shared: &'a Shared,
    sup_pid: SchedulerPid,
    sup_mailbox: &'a SharedMailbox,
    sup_capability: i64,
    depth: usize,
    error: Option<String>,
}

unsafe extern "C" fn sup_boot_effect_call(
    context: *mut ScalarContext,
    request: *const wings_abi::EffectRequest,
    output: *mut i64,
) -> u32 {
    if context.is_null() || request.is_null() || output.is_null() {
        return STATUS_INVALID_CONTROL;
    }
    // SAFETY: Invoked synchronously by `run_supervisor_start_direct` with valid ABI pointers;
    // `context.data` points to the caller's live stack `SupBootContext` and `output` is writable.
    let (context, request, output) = unsafe {
        (
            &mut *context,
            &*request,
            &mut *output.cast::<std::mem::MaybeUninit<i64>>(),
        )
    };
    if context.data.is_null() {
        return STATUS_INVALID_CONTROL;
    }
    // SAFETY: Non-null `context.data` points exclusively to `boot_ctx` on `boot_supervisor`'s stack.
    let boot = unsafe { &mut *context.data.cast::<SupBootContext<'_>>() };
    let Ok(decoded) = wings_abi::DecodedEffectOp::try_from(request.operation) else {
        return STATUS_INVALID_CONTROL;
    };
    match decoded.op {
        wings_abi::EffectOp::SelfPid => {
            if request.count != 0
                || request.list_mask != 0
                || request.bytes_mask != 0
                || request.string_mask != 0
            {
                return STATUS_INVALID_CONTROL;
            }
            output.write(boot.sup_capability);
            STATUS_OK
        }
        wings_abi::EffectOp::SuperviseSpawn => {
            // SAFETY: `context` carries the supervisor's active `AotHeap` pointer and valid `request` payload.
            let payload_res = unsafe {
                crate::aot_heap::AotHeap::sync_from_context_ptr(context);
                let res = crate::execution::copy_effect_payload(context, decoded, request);
                crate::aot_heap::AotHeap::sync_to_context_ptr(context);
                res
            };
            let (arguments, lists, bytes, _) = match payload_res {
                Ok(payload) => payload,
                Err(status) => return status,
            };
            match boot.shared.execute_supervise_spawn_at_depth(
                boot.sup_pid,
                boot.sup_mailbox,
                request.handler as usize,
                spawn::SpawnInitArgs {
                    arguments: arguments.as_slice(),
                    lists: &lists,
                    bytes: &bytes,
                },
                boot.depth + 1,
            ) {
                Ok(()) => {
                    output.write(0);
                    STATUS_OK
                }
                Err(err) => {
                    boot.error = Some(err);
                    STATUS_SPAWN_REJECTED
                }
            }
        }
        _ => STATUS_INVALID_CONTROL,
    }
}

impl Shared {
    pub(super) fn boot_supervisor(
        &self,
        sup_pid: SchedulerPid,
        sup_mailbox: &SharedMailbox,
        sup_capability: i64,
        spec: &SupervisorSpec,
        depth: usize,
    ) -> Result<(), String> {
        if depth > MAX_SUPERVISOR_DEPTH {
            return Err(format!(
                "supervisor nesting exceeds maximum depth {MAX_SUPERVISOR_DEPTH}"
            ));
        }
        let image = {
            let mut exec = sup_mailbox.exec_lock();
            exec.take_claimed_image(
                &sup_mailbox.inner.account,
                &sup_mailbox.inner.module,
                sup_mailbox.inner.heap_records,
            )
            .ok_or_else(|| String::from("supervisor image missing during boot"))?
        };
        let mut process = image
            .attach_trusted_scheduled(&sup_mailbox.inner.module, &sup_mailbox.inner.account)?;
        let mut boot_error: Option<String> = None;
        for child in &spec.children {
            if self.run_queues.closed.load(Ordering::Acquire) || sup_mailbox.is_stopping() {
                boot_error = Some(crate::RuntimeError::SchedulerClosed.into());
                break;
            }
            let mut boot_ctx = SupBootContext {
                shared: self,
                sup_pid,
                sup_mailbox,
                sup_capability,
                depth,
                error: None,
            };
            let res = crate::execution::run_supervisor_start_direct(
                &mut process,
                usize::from(child.start_handler),
                sup_mailbox.inner.cancellation_word(),
                sup_boot_effect_call,
                std::ptr::from_mut(&mut boot_ctx).cast(),
            );
            if let Err(err) = res {
                boot_error = Some(boot_ctx.error.unwrap_or(err));
                break;
            }
        }
        let committed_state =
            (!process.module().manifest().state.is_reference()).then_some(process.state);
        {
            let mut exec = sup_mailbox.exec_lock();
            exec.set_committed_state(committed_state);
            exec.put_claimed_image(mailbox::ClaimedImage::from_detached(process.detach()));
        }
        if let Some(err) = boot_error {
            self.abort_failed_supervisor(sup_pid);
            return Err(err);
        }
        Ok(())
    }

    fn abort_failed_supervisor(&self, sup_pid: SchedulerPid) {
        if let Some(cleanup) = self.stop_actor_internal(sup_pid, i64::from(STATUS_FAILED), true) {
            self.process_supervisor_cleanup(cleanup);
        }
    }

    pub(super) fn execute_supervise_spawn(
        &self,
        sup_pid: SchedulerPid,
        parent: &SharedMailbox,
        encoded_handler: usize,
        arguments: &[i64],
        lists: &ListPayload,
        bytes: &BytePayload,
    ) -> Result<(), String> {
        self.execute_supervise_spawn_at_depth(
            sup_pid,
            parent,
            encoded_handler,
            spawn::SpawnInitArgs {
                arguments,
                lists,
                bytes,
            },
            0,
        )
    }

    pub(super) fn execute_supervise_spawn_at_depth(
        &self,
        sup_pid: SchedulerPid,
        parent: &SharedMailbox,
        encoded_handler: usize,
        init: spawn::SpawnInitArgs<'_>,
        depth: usize,
    ) -> Result<(), String> {
        if self.run_queues.closed.load(Ordering::Acquire)
            || parent.is_stopping()
            || parent.is_retired()
        {
            return Err(crate::RuntimeError::SchedulerClosed.into());
        }
        let (actor_idx, child_idx) = wings_abi::decode_actor_handler(encoded_handler);
        let Some(spec) = parent.inner.module.manifest().supervisor.as_ref() else {
            return Err("SuperviseSpawn requires a supervisor module".into());
        };
        let Some(child_spec) = spec.children.get(child_idx) else {
            return Err("supervisor child index out of range".into());
        };
        let target_mod = self
            .registered_module(actor_idx)
            .ok_or_else(|| String::from("supervisor child module is not registered"))?;
        if target_mod.manifest().process != child_spec.actor {
            return Err("supervisor child actor does not match manifest spec".into());
        }
        let (child_pid, child_cap) =
            self.spawn_child_with_args_at_depth(&target_mod, parent, init, depth)?;
        let attach_res = {
            let mut state = self.lock();
            if state.closed
                || state
                    .actor(self.identity, sup_pid)
                    .map_or(true, |actor| actor.mailbox.is_stopping())
            {
                Err(())
            } else {
                state
                    .sup_tree
                    .attach_child(sup_pid, child_idx, child_pid, child_cap)
            }
        };
        match attach_res {
            Ok(displaced) => {
                if let Some(old_pid) = displaced
                    && let Some(cleanup) = self.stop_actor_internal(old_pid, 0, false)
                {
                    self.process_supervisor_cleanup(cleanup);
                }
                Ok(())
            }
            Err(()) => {
                if let Some(cleanup) = self.stop_actor_internal(child_pid, 0, false) {
                    self.process_supervisor_cleanup(cleanup);
                }
                Err("supervisor stopped before child could be attached".into())
            }
        }
    }

    pub(super) fn process_supervisor_cleanup(&self, initial: SupervisorCleanup) {
        if initial.is_empty() {
            return;
        }
        let mut stops = VecDeque::new();
        let mut restarts = VecDeque::new();
        let mut escalations = VecDeque::new();
        let push_cleanup = |cleanup: SupervisorCleanup,
                            stops: &mut VecDeque<SchedulerPid>,
                            restarts: &mut VecDeque<SupervisorRestart>,
                            escalations: &mut VecDeque<SchedulerPid>| {
            stops.extend(cleanup.children_to_stop);
            restarts.extend(cleanup.restarts);
            escalations.extend(cleanup.escalate_supervisors);
            drop(cleanup.dropped_nodes);
        };
        push_cleanup(initial, &mut stops, &mut restarts, &mut escalations);

        while !stops.is_empty() || !escalations.is_empty() || !restarts.is_empty() {
            while let Some(child_pid) = stops.pop_front() {
                if let Some(next) = self.stop_actor_internal(child_pid, 0, false) {
                    push_cleanup(next, &mut stops, &mut restarts, &mut escalations);
                }
            }
            while let Some(sup_pid) = escalations.pop_front() {
                if let Some(next) =
                    self.stop_actor_internal(sup_pid, i64::from(STATUS_FAILED), true)
                {
                    push_cleanup(next, &mut stops, &mut restarts, &mut escalations);
                }
            }
            if let Some(restart) = restarts.pop_front() {
                for sib_pid in restart.siblings_to_stop {
                    if let Some(next) = self.stop_actor_internal(sib_pid, 0, false) {
                        push_cleanup(next, &mut stops, &mut restarts, &mut escalations);
                    }
                }
                for start_handler in restart.start_handlers {
                    if !self.enqueue_supervisor_start(restart.supervisor, start_handler) {
                        escalations.push_back(restart.supervisor);
                        break;
                    }
                }
            }
        }
    }
}
