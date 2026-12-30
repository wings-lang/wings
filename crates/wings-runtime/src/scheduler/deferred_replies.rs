use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use wings_abi::ValueType;

use super::envelope::Reply;
use super::{SchedulerPid, Shared, SharedMailbox};
use crate::{RequestOutcome, Reservation, ResourceAccount, Resources};

pub(super) struct DeferredEntry {
    pub(super) reply: Reply,
    reply_type: ValueType,
    _charge: Reservation,
}

struct DeferredInner {
    next_id: u64,
    count: usize,
    by_owner: HashMap<SchedulerPid, HashMap<u64, DeferredEntry>>,
}

pub(super) struct DeferredReplyTable {
    limit: usize,
    /// Mirrors `inner.count` under the mutex with Release stores so empty-table
    /// lookups (`take`, `drain_owner`, `drain_all`, `pending_count`) return in
    /// one atomic Acquire load without touching the mutex.
    active: AtomicUsize,
    inner: Mutex<DeferredInner>,
}

#[derive(Clone)]
pub(crate) struct DeferredCancel {
    table: Arc<DeferredReplyTable>,
    owner: SchedulerPid,
    id: u64,
}

impl DeferredCancel {
    pub(crate) fn cancel(&self) {
        self.table.take(self.owner, self.id);
    }
}

impl DeferredReplyTable {
    pub(super) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            active: AtomicUsize::new(0),
            inner: Mutex::new(DeferredInner {
                next_id: 1,
                count: 0,
                by_owner: HashMap::new(),
            }),
        })
    }

    pub(super) fn insert(
        self: &Arc<Self>,
        owner: SchedulerPid,
        account: &ResourceAccount,
        reply: Reply,
        reply_type: ValueType,
    ) -> Option<(i64, DeferredCancel)> {
        let charge = account
            .reserve(Resources {
                requests: 1,
                bytes: (std::mem::size_of::<DeferredCancel>()
                    + std::mem::size_of::<(u64, DeferredEntry)>()
                    + std::mem::size_of::<(SchedulerPid, HashMap<u64, DeferredEntry>)>())
                    as u64,
                ..Resources::default()
            })
            .ok()?;
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if inner.count >= self.limit {
            return None;
        }
        let id = inner.next_id;
        let cap = wings_abi::encode_reply_handle(owner.scheduler, id)?;
        if let Some(entries) = inner.by_owner.get_mut(&owner) {
            entries.try_reserve(1).ok()?;
        } else {
            let mut entries = HashMap::new();
            entries.try_reserve(1).ok()?;
            inner.by_owner.try_reserve(1).ok()?;
            inner.by_owner.insert(owner, entries);
        }
        inner.by_owner.get_mut(&owner)?.insert(
            id,
            DeferredEntry {
                reply,
                reply_type,
                _charge: charge,
            },
        );
        inner.next_id += 1;
        inner.count += 1;
        self.active.store(inner.count, Ordering::Release);
        Some((
            cap,
            DeferredCancel {
                table: self.clone(),
                owner,
                id,
            },
        ))
    }

    pub(super) fn take(&self, owner: SchedulerPid, id: u64) -> Option<DeferredEntry> {
        if self.active.load(Ordering::Acquire) == 0 {
            return None;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let entries = inner.by_owner.get_mut(&owner)?;
        let entry = entries.remove(&id)?;
        if entries.is_empty() {
            inner.by_owner.remove(&owner);
        }
        inner.count -= 1;
        self.active.store(inner.count, Ordering::Release);
        Some(entry)
    }

    fn drain_owner(&self, owner: SchedulerPid) -> Option<HashMap<u64, DeferredEntry>> {
        if self.active.load(Ordering::Acquire) == 0 {
            return None;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let entries = inner.by_owner.remove(&owner)?;
        inner.count -= entries.len();
        self.active.store(inner.count, Ordering::Release);
        Some(entries)
    }

    pub(super) fn pending_count(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    pub(super) fn drain_all(&self) -> impl Iterator<Item = DeferredEntry> {
        if self.active.load(Ordering::Acquire) == 0 {
            return HashMap::new().into_values().flat_map(HashMap::into_values);
        }
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner.count = 0;
        self.active.store(0, Ordering::Release);
        std::mem::take(&mut inner.by_owner)
            .into_values()
            .flat_map(HashMap::into_values)
    }
}

impl Shared {
    pub(super) fn defer_active_reply(
        &self,
        pid: SchedulerPid,
        mailbox: &SharedMailbox,
        handler: usize,
        reply: &mut Reply,
    ) -> (u32, i64) {
        if !reply.is_some() {
            return (wings_abi::STATUS_REPLY_REJECTED, 0);
        }
        let Some(reply_type) = mailbox
            .inner
            .module
            .manifest()
            .handlers
            .get(handler)
            .and_then(|h| h.reply)
        else {
            return (wings_abi::STATUS_REPLY_REJECTED, 0);
        };
        let Some((cap, cancel)) =
            self.deferred_replies
                .insert(pid, &mailbox.inner.account, *reply, reply_type)
        else {
            return (wings_abi::STATUS_REPLY_REJECTED, 0);
        };
        let mut taken = std::mem::replace(reply, Reply::NONE);
        let attached = if let Some(key) = taken.take_language() {
            self.requests.attach_deferred(key, cancel.clone())
        } else if let Some((slot, generation)) = taken.external_parts() {
            self.replies
                .attach_deferred(slot, generation, cancel.clone())
        } else {
            false
        };
        if !attached {
            cancel.cancel();
            taken.abandon_external(&self.replies);
        }
        (wings_abi::STATUS_OK, cap)
    }
}

pub(super) struct DeferredReplyPayload<'a> {
    pub arguments: &'a [i64],
    pub lists: crate::message_values::ListPayload,
    pub bytes: crate::message_values::BytePayload,
    pub record: Option<crate::RecordReply>,
}

impl Shared {
    pub(super) fn complete_deferred_reply(
        &self,
        pid: SchedulerPid,
        mailbox: &SharedMailbox,
        worker_index: Option<usize>,
        handle_cap: i64,
        payload: DeferredReplyPayload<'_>,
    ) -> (u32, i64) {
        let DeferredReplyPayload {
            arguments,
            mut lists,
            bytes,
            record,
        } = payload;
        let Some(id) = wings_abi::decode_reply_handle(self.identity, handle_cap) else {
            return (wings_abi::STATUS_OK, 0);
        };
        let Some(mut entry) = self.deferred_replies.take(pid, id) else {
            return (wings_abi::STATUS_OK, 0);
        };
        let account = &mailbox.inner.account;
        let outcome = match entry.reply_type {
            ValueType::Int
            | ValueType::Float
            | ValueType::Bool
            | ValueType::Unit
            | ValueType::Pid => {
                let raw = arguments.first().copied().unwrap_or(0);
                RequestOutcome::Reply(raw)
            }
            ValueType::BytesRef => match crate::BytesReply::from_payload_bounded(
                account,
                bytes,
                self.config.transfer_budget.max_bytes,
            ) {
                Ok(val) => RequestOutcome::ReplyBytes(val),
                Err(_) => RequestOutcome::Failed,
            },
            ValueType::StringRef | ValueType::JsonRef => {
                match crate::StringReply::from_validated_payload_bounded(
                    account,
                    bytes,
                    self.config.transfer_budget.max_bytes,
                ) {
                    Ok(val) => RequestOutcome::ReplyString(val),
                    Err(_) => RequestOutcome::Failed,
                }
            }
            ValueType::ListRef(_)
                if mailbox
                    .inner
                    .module
                    .manifest()
                    .schema_set()
                    .is_int_list(entry.reply_type) =>
            {
                let copied = if let Some(shared) = &lists.shared_ints {
                    let mut vals = [0i64; crate::message_values::MAX_LIST_ELEMENTS];
                    let len = shared.len as usize;
                    crate::heap::decode_int_slice_all(
                        &shared.data,
                        shared.start as usize,
                        len,
                        &mut vals[..len],
                    );
                    crate::IntListReply::copy(account, &vals[..len])
                } else {
                    crate::IntListReply::copy(account, lists.values.as_slice())
                };
                match copied {
                    Ok(val) => RequestOutcome::ReplyList(val),
                    Err(_) => RequestOutcome::Failed,
                }
            }
            ValueType::ListRef(_) => {
                let typed_val = if let Some(typed) = lists.typed.take() {
                    typed.get(0).cloned()
                } else if let Some(shared) = lists.shared_ints.take() {
                    Some(crate::message_values::TypedValue::SharedIntList(
                        crate::message_values::SharedIntSlice {
                            data: shared.data,
                            start: shared.start,
                            len: shared.len,
                        },
                    ))
                } else if (lists.mask & 1) != 0 {
                    Some(crate::message_values::TypedValue::IntList(
                        lists.values.as_slice().to_vec(),
                    ))
                } else {
                    None
                };
                if let Some(val) = typed_val {
                    match crate::TypedListReply::new(account, val) {
                        Ok(val) => RequestOutcome::ReplyTypedList(val),
                        Err(_) => RequestOutcome::Failed,
                    }
                } else {
                    RequestOutcome::Failed
                }
            }
            ValueType::MapRef(_) => {
                if let Some(typed) = lists.typed.take()
                    && let Some(val) = typed.get(0).cloned()
                {
                    match crate::TypedListReply::new(account, val) {
                        Ok(val) => RequestOutcome::ReplyTypedList(val),
                        Err(_) => RequestOutcome::Failed,
                    }
                } else {
                    RequestOutcome::Failed
                }
            }
            ValueType::RecordRef(expected_schema) => match record {
                Some(val)
                    if wings_abi::equivalent_types(
                        val.schema_set(),
                        ValueType::RecordRef(val.root_schema()),
                        mailbox.inner.module.manifest().schema_set(),
                        ValueType::RecordRef(expected_schema),
                    ) =>
                {
                    RequestOutcome::ReplyRecord(val)
                }
                _ => RequestOutcome::Failed,
            },
            _ => RequestOutcome::Failed,
        };
        entry
            .reply
            .complete_fast(self, mailbox, worker_index, outcome);
        (wings_abi::STATUS_OK, 1)
    }

    pub(super) fn fail_deferred_for_owner(&self, pid: SchedulerPid, mailbox: &SharedMailbox) {
        let Some(entries) = self.deferred_replies.drain_owner(pid) else {
            return;
        };
        for mut entry in entries.into_values() {
            entry
                .reply
                .complete_fast(self, mailbox, None, RequestOutcome::Failed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingress_requests::ReplyTable;
    use std::time::{Duration, Instant};

    #[test]
    fn deferred_replies_keep_the_original_caller_in_either_order() {
        let limits = Resources {
            bytes: 1 << 20,
            requests: 4,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let process = tenant.process(limits).unwrap();
        let replies = ReplyTable::new(&tenant, 2).unwrap();
        let deferred = DeferredReplyTable::new(2);
        let owner = SchedulerPid {
            scheduler: 1,
            slot: 1,
            generation: 1,
        };
        let start = || {
            let (request, publisher) = replies
                .start(
                    Instant::now() + Duration::from_secs(5),
                    &process,
                    ValueType::Int,
                )
                .unwrap();
            let reply = Reply::external(publisher);
            let (slot, generation) = reply.external_parts().unwrap();
            let (_, token) = deferred
                .insert(owner, &process, reply, ValueType::Int)
                .unwrap();
            let id = token.id;
            assert!(replies.attach_deferred(slot, generation, token));
            (request, id)
        };
        for order in [[0, 1], [1, 0]] {
            let mut calls = [start(), start()];
            for index in order {
                let id = calls[index].1;
                assert!(
                    deferred
                        .take(
                            SchedulerPid {
                                generation: 2,
                                ..owner
                            },
                            id
                        )
                        .is_none()
                );
                let entry = deferred.take(owner, id).unwrap();
                let (slot, generation) = entry.reply.external_parts().unwrap();
                replies.complete(slot, generation, RequestOutcome::Reply(17 + index as i64));
                assert!(deferred.take(owner, id).is_none());
            }
            for (index, (request, _)) in calls.iter_mut().enumerate() {
                assert_eq!(
                    request.try_take().unwrap(),
                    Some(RequestOutcome::Reply(17 + index as i64))
                );
            }
            assert_eq!(runtime.used().requests, 0);
        }
    }

    #[test]
    fn deferred_ingress_reuses_one_slot_and_refunds_all_levels() {
        let limits = Resources {
            bytes: 1 << 20,
            requests: 4,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let process = tenant.process(limits).unwrap();
        let replies = ReplyTable::new(&tenant, 1).unwrap();
        let deferred = DeferredReplyTable::new(1);
        let owner = SchedulerPid {
            scheduler: 1,
            slot: 1,
            generation: 1,
        };
        let usage = || [process.used(), tenant.used(), runtime.used()];
        let mut previous = None;
        for round in 0..32 {
            let deadline =
                Instant::now() + Duration::from_secs(if round % 4 == 0 { 0 } else { 30 });
            let (mut request, publisher) =
                replies.start(deadline, &process, ValueType::Int).unwrap();
            let reply = Reply::external(publisher);
            let (slot, generation) = reply.external_parts().unwrap();
            let baseline = usage();
            let (cap, cancel) = deferred
                .insert(owner, &process, reply, ValueType::Int)
                .unwrap();
            let id = wings_abi::decode_reply_handle(1, cap).unwrap();
            if let Some(stale) = previous {
                assert!(deferred.take(owner, stale).is_none());
            }
            previous = Some(id);
            assert!(
                deferred
                    .insert(owner, &process, reply, ValueType::Int)
                    .is_none()
            );
            assert!(replies.attach_deferred(slot, generation, cancel));
            assert_eq!(runtime.used().requests, 2);
            match round % 4 {
                0 => assert_eq!(request.try_take().unwrap(), Some(RequestOutcome::TimedOut)),
                1 => {
                    request.cancel().unwrap();
                    assert_eq!(usage(), baseline);
                    assert_eq!(request.try_take().unwrap(), Some(RequestOutcome::Cancelled));
                }
                2 => drop(request),
                _ => {
                    drop(deferred.take(owner, id).unwrap());
                    replies.complete(slot, generation, RequestOutcome::Reply(round));
                    assert_eq!(
                        request.try_take().unwrap(),
                        Some(RequestOutcome::Reply(round))
                    );
                }
            }
            let inner = deferred.inner.lock().unwrap();
            assert!(inner.by_owner.is_empty());
            assert_eq!(inner.count, 0);
            for (after, before) in usage().into_iter().zip(baseline) {
                assert_eq!(after.requests, 0);
                assert_eq!(after.bytes, before.bytes);
            }
        }
    }

    #[test]
    fn holder_drain_fails_pending_preserves_timed_out_or_cancelled_and_refunds_holder() {
        let limits = Resources {
            bytes: 1 << 20,
            requests: 8,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let caller = tenant.process(limits).unwrap();
        let holder = tenant.process(limits).unwrap();
        let replies = ReplyTable::new(&tenant, 4).unwrap();
        let deferred = DeferredReplyTable::new(4);
        let owner = SchedulerPid {
            scheduler: 1,
            slot: 2,
            generation: 1,
        };
        let holder_baseline = [holder.used(), tenant.used(), runtime.used()];

        // 1. Pending request stays open until holder exits.
        let (mut pending_req, pub_pending) = replies
            .start(
                Instant::now() + Duration::from_secs(30),
                &caller,
                ValueType::Int,
            )
            .unwrap();
        let pending_reply = Reply::external(pub_pending);
        let (p_slot, p_gen) = pending_reply.external_parts().unwrap();
        let (_, p_cancel) = deferred
            .insert(owner, &holder, pending_reply, ValueType::Int)
            .unwrap();
        assert!(replies.attach_deferred(p_slot, p_gen, p_cancel));

        // 2. Request that times out before holder exits.
        let (mut timeout_req, pub_timeout) = replies
            .start(Instant::now(), &caller, ValueType::Int)
            .unwrap();
        let timeout_reply = Reply::external(pub_timeout);
        let (t_slot, t_gen) = timeout_reply.external_parts().unwrap();
        let (_, t_cancel) = deferred
            .insert(owner, &holder, timeout_reply, ValueType::Int)
            .unwrap();
        assert!(replies.attach_deferred(t_slot, t_gen, t_cancel));
        assert_eq!(
            timeout_req.try_take().unwrap(),
            Some(RequestOutcome::TimedOut)
        );

        // 3. Request that is cancelled before holder exits.
        let (mut cancel_req, pub_cancel) = replies
            .start(
                Instant::now() + Duration::from_secs(30),
                &caller,
                ValueType::Int,
            )
            .unwrap();
        let cancel_reply = Reply::external(pub_cancel);
        let (c_slot, c_gen) = cancel_reply.external_parts().unwrap();
        let (_, c_cancel) = deferred
            .insert(owner, &holder, cancel_reply, ValueType::Int)
            .unwrap();
        assert!(replies.attach_deferred(c_slot, c_gen, c_cancel));
        cancel_req.cancel().unwrap();
        assert_eq!(
            cancel_req.try_take().unwrap(),
            Some(RequestOutcome::Cancelled)
        );

        // Only the still-pending deferred handle remains charged to the holder.
        assert_eq!(deferred.pending_count(), 1);
        assert_eq!(holder.used().requests, 1);
        assert!(holder.used().bytes > holder_baseline[0].bytes);

        // Holder exits: drain_owner fails only pending entries and releases all holder charges.
        let drained: Vec<_> = deferred
            .drain_owner(owner)
            .into_iter()
            .flat_map(HashMap::into_values)
            .collect();
        assert_eq!(drained.len(), 1);
        assert_eq!(deferred.pending_count(), 0);
        assert!(deferred.drain_owner(owner).is_none());
        assert!(deferred.take(owner, 1).is_none());
        assert_eq!(deferred.drain_all().count(), 0);
        for entry in drained {
            let (slot, generation) = entry.reply.external_parts().unwrap();
            replies.complete(slot, generation, RequestOutcome::Failed);
        }
        assert_eq!(
            pending_req.try_take().unwrap(),
            Some(RequestOutcome::Failed)
        );
        assert!(timeout_req.try_take().is_err());
        assert!(cancel_req.try_take().is_err());

        // Holder holds zero deferred request or byte charges; table is empty.
        assert_eq!(holder.used(), holder_baseline[0]);
        assert_eq!(holder.used().requests, 0);
        assert_eq!(holder.used().bytes, 0);
        {
            let inner = deferred.inner.lock().unwrap();
            assert!(inner.by_owner.is_empty());
            assert_eq!(inner.count, 0);
        }
        drop((
            pending_req,
            timeout_req,
            cancel_req,
            replies,
            deferred,
            caller,
            holder,
            tenant,
        ));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn deferred_list_replies_route_int_lists_to_reply_list_and_typed_lists_to_reply_typed_list() {
        use crate::message_values::{
            BytePayload, ListPayload, SharedIntList, TypedBuffer, TypedListPayload, TypedValue,
        };
        use crate::{Scheduler, SchedulerConfig};
        let limits = Resources {
            bytes: 32 << 20,
            processes: 4,
            messages: 8,
            requests: 8,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 2,
                requests: 4,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let mut module = super::super::tests::module();
        {
            let data = Arc::get_mut(&mut module.inner).unwrap();
            data.manifest.schemas.lists = vec![ValueType::StringRef, ValueType::Int];
            data.manifest.validate().unwrap();
        }
        let owner = handle.spawn_with_heap(&module, limits, 4).unwrap();
        let mailbox: SharedMailbox = (*handle
            .shared
            .lock()
            .actor(handle.shared.identity, owner)
            .unwrap()
            .mailbox)
            .clone();
        let account = mailbox.inner.account.clone();

        // 1. `[int]` at non-zero index (`ListRef(1)`) via inline values -> ReplyList.
        let (mut req_inline, pub_inline) = handle
            .shared
            .replies
            .start(
                Instant::now() + Duration::from_secs(30),
                &account,
                ValueType::ListRef(1),
            )
            .unwrap();
        let reply_inline = Reply::external(pub_inline);
        let (slot, generation) = reply_inline.external_parts().unwrap();
        let (cap_inline, cancel_inline) = handle
            .shared
            .deferred_replies
            .insert(owner, &account, reply_inline, ValueType::ListRef(1))
            .unwrap();
        assert!(
            handle
                .shared
                .replies
                .attach_deferred(slot, generation, cancel_inline)
        );
        let mut inline_lists = ListPayload {
            mask: 1,
            ..ListPayload::default()
        };
        inline_lists.values.try_extend(&[10, -20, 30]).unwrap();
        assert_eq!(
            handle.shared.complete_deferred_reply(
                owner,
                &mailbox,
                None,
                cap_inline,
                DeferredReplyPayload {
                    arguments: &[ListPayload::encode(0, 3)],
                    lists: inline_lists,
                    bytes: BytePayload::default(),
                    record: None,
                },
            ),
            (wings_abi::STATUS_OK, 1)
        );
        match req_inline.try_take().unwrap() {
            Some(RequestOutcome::ReplyList(reply)) => assert_eq!(reply.as_slice(), &[10, -20, 30]),
            other => panic!("expected ReplyList for inline [int], got {other:?}"),
        }

        // 2. `[int]` at non-zero index (`ListRef(1)`) via shared_ints -> ReplyList.
        let (mut req_shared, pub_shared) = handle
            .shared
            .replies
            .start(
                Instant::now() + Duration::from_secs(30),
                &account,
                ValueType::ListRef(1),
            )
            .unwrap();
        let reply_shared = Reply::external(pub_shared);
        let (slot, generation) = reply_shared.external_parts().unwrap();
        let (cap_shared, cancel_shared) = handle
            .shared
            .deferred_replies
            .insert(owner, &account, reply_shared, ValueType::ListRef(1))
            .unwrap();
        assert!(
            handle
                .shared
                .replies
                .attach_deferred(slot, generation, cancel_shared)
        );
        let shared_lists = ListPayload {
            mask: 1,
            shared_ints: Some(SharedIntList {
                data: crate::heap::encode_int_slice(&[7, 8, 9, 10]),
                start: 1,
                len: 2,
                arg_index: 0,
            }),
            ..ListPayload::default()
        };
        assert_eq!(
            handle.shared.complete_deferred_reply(
                owner,
                &mailbox,
                None,
                cap_shared,
                DeferredReplyPayload {
                    arguments: &[ListPayload::encode(0, 2)],
                    lists: shared_lists,
                    bytes: BytePayload::default(),
                    record: None,
                },
            ),
            (wings_abi::STATUS_OK, 1)
        );
        match req_shared.try_take().unwrap() {
            Some(RequestOutcome::ReplyList(reply)) => assert_eq!(reply.as_slice(), &[8, 9]),
            other => panic!("expected ReplyList for shared [int], got {other:?}"),
        }

        // 3. `[str]` (`ListRef(0)`) via typed payload -> ReplyTypedList.
        let (mut req_typed, pub_typed) = handle
            .shared
            .replies
            .start(
                Instant::now() + Duration::from_secs(30),
                &account,
                ValueType::ListRef(0),
            )
            .unwrap();
        let reply_typed = Reply::external(pub_typed);
        let (slot, generation) = reply_typed.external_parts().unwrap();
        let (cap_typed, cancel_typed) = handle
            .shared
            .deferred_replies
            .insert(owner, &account, reply_typed, ValueType::ListRef(0))
            .unwrap();
        assert!(
            handle
                .shared
                .replies
                .attach_deferred(slot, generation, cancel_typed)
        );
        let typed_val =
            TypedValue::List(vec![TypedValue::Buffer(TypedBuffer::String("ok".into()))]);
        let typed_lists = ListPayload {
            mask: 1,
            typed: Some(Box::new(
                TypedListPayload::from_entries(&account, vec![(0, typed_val)]).unwrap(),
            )),
            ..ListPayload::default()
        };
        assert_eq!(
            handle.shared.complete_deferred_reply(
                owner,
                &mailbox,
                None,
                cap_typed,
                DeferredReplyPayload {
                    arguments: &[ListPayload::encode(0, 0)],
                    lists: typed_lists,
                    bytes: BytePayload::default(),
                    record: None,
                },
            ),
            (wings_abi::STATUS_OK, 1)
        );
        match req_typed.try_take().unwrap() {
            Some(RequestOutcome::ReplyTypedList(reply)) => assert_eq!(reply.len(), 1),
            other => panic!("expected ReplyTypedList for [str], got {other:?}"),
        }

        // 4. Empty `[str]` (`ListRef(0)`) via empty scalar payload -> ReplyTypedList (len 0).
        let (mut req_empty, pub_empty) = handle
            .shared
            .replies
            .start(
                Instant::now() + Duration::from_secs(30),
                &account,
                ValueType::ListRef(0),
            )
            .unwrap();
        let reply_empty = Reply::external(pub_empty);
        let (slot, generation) = reply_empty.external_parts().unwrap();
        let (cap_empty, cancel_empty) = handle
            .shared
            .deferred_replies
            .insert(owner, &account, reply_empty, ValueType::ListRef(0))
            .unwrap();
        assert!(
            handle
                .shared
                .replies
                .attach_deferred(slot, generation, cancel_empty)
        );
        let empty_lists = ListPayload {
            mask: 1,
            ..ListPayload::default()
        };
        assert_eq!(
            handle.shared.complete_deferred_reply(
                owner,
                &mailbox,
                None,
                cap_empty,
                DeferredReplyPayload {
                    arguments: &[ListPayload::encode(0, 0)],
                    lists: empty_lists,
                    bytes: BytePayload::default(),
                    record: None,
                },
            ),
            (wings_abi::STATUS_OK, 1)
        );
        match req_empty.try_take().unwrap() {
            Some(RequestOutcome::ReplyTypedList(reply)) => assert!(reply.is_empty()),
            other => panic!("expected ReplyTypedList for empty [str], got {other:?}"),
        }

        drop((
            req_inline, req_shared, req_typed, req_empty, mailbox, account, handle, scheduler,
            tenant,
        ));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn deferred_record_reply_delivers_payload_and_cleans_up_on_cancel_or_replay() {
        use crate::host::values::HostMessage;
        use crate::message_values::{BytePayload, ListPayload};
        use crate::{RecordReply, Scheduler, SchedulerConfig};
        use wings_abi::RecordSchema;

        let limits = Resources {
            bytes: 32 << 20,
            processes: 4,
            messages: 8,
            requests: 8,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 2,
                requests: 4,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let mut module = super::super::tests::module();
        {
            let data = Arc::get_mut(&mut module.inner).unwrap();
            data.manifest.schemas.records = vec![RecordSchema {
                name: "Pair".into(),
                fields: vec![("a".into(), ValueType::Int), ("b".into(), ValueType::Bool)],
            }];
            data.manifest.validate().unwrap();
        }
        let owner = handle.spawn_with_heap(&module, limits, 4).unwrap();
        let mailbox: SharedMailbox = (*handle
            .shared
            .lock()
            .actor(handle.shared.identity, owner)
            .unwrap()
            .mailbox)
            .clone();
        let account = mailbox.inner.account.clone();
        let make_record = |a: i64, b: bool| {
            let lease =
                RecordReply::reserve_shared(&account, 0, module.shared_type_schemas()).unwrap();
            let mut arguments = [0i64; 64];
            arguments[0] = a;
            arguments[1] = i64::from(b);
            let msg = HostMessage {
                arguments,
                count: 2,
                lists: ListPayload::default(),
                bytes: BytePayload::default(),
            };
            RecordReply::from_parts(lease, msg).unwrap()
        };
        let start_deferred = || {
            let (req, pub_handle) = handle
                .shared
                .replies
                .start(
                    Instant::now() + Duration::from_secs(30),
                    &account,
                    ValueType::RecordRef(0),
                )
                .unwrap();
            let reply = Reply::external(pub_handle);
            let (slot, generation) = reply.external_parts().unwrap();
            let (cap, cancel) = handle
                .shared
                .deferred_replies
                .insert(owner, &account, reply, ValueType::RecordRef(0))
                .unwrap();
            assert!(
                handle
                    .shared
                    .replies
                    .attach_deferred(slot, generation, cancel)
            );
            (req, cap)
        };
        let complete_record = |cap: i64, rec: RecordReply| {
            handle.shared.complete_deferred_reply(
                owner,
                &mailbox,
                None,
                cap,
                DeferredReplyPayload {
                    arguments: &[],
                    lists: ListPayload::default(),
                    bytes: BytePayload::default(),
                    record: Some(rec),
                },
            )
        };

        // 1. Successful deferred record reply + replay returns 0.
        let (mut req_ok, cap_ok) = start_deferred();
        assert_eq!(
            complete_record(cap_ok, make_record(42, true)),
            (wings_abi::STATUS_OK, 1)
        );
        assert_eq!(
            complete_record(cap_ok, make_record(99, false)),
            (wings_abi::STATUS_OK, 0)
        );
        match req_ok.try_take().unwrap() {
            Some(RequestOutcome::ReplyRecord(rec)) => {
                assert_eq!(rec.schema().name, "Pair");
                assert_eq!(rec.leaf_types(), &[ValueType::Int, ValueType::Bool]);
            }
            other => panic!("expected ReplyRecord, got {other:?}"),
        }

        // 2. Cancelled before reply: handle removed and late record payload dropped cleanly.
        let (mut req_cancel, cap_cancel) = start_deferred();
        req_cancel.cancel().unwrap();
        assert_eq!(
            req_cancel.try_take().unwrap(),
            Some(RequestOutcome::Cancelled)
        );
        assert_eq!(handle.shared.deferred_replies.pending_count(), 0);
        assert_eq!(
            complete_record(cap_cancel, make_record(7, false)),
            (wings_abi::STATUS_OK, 0)
        );

        drop((
            req_ok, req_cancel, mailbox, account, handle, scheduler, module, tenant,
        ));
        assert_eq!(runtime.used(), Resources::default());
    }
}
