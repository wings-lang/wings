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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn complete_deferred_reply(
        &self,
        pid: SchedulerPid,
        mailbox: &SharedMailbox,
        worker_index: Option<usize>,
        handle_cap: i64,
        arguments: &[i64],
        mut lists: crate::message_values::ListPayload,
        bytes: crate::message_values::BytePayload,
    ) -> (u32, i64) {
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
            ValueType::BytesRef => match crate::BytesReply::from_payload(account, bytes) {
                Ok(val) => RequestOutcome::ReplyBytes(val),
                Err(_) => RequestOutcome::Failed,
            },
            ValueType::StringRef | ValueType::JsonRef => {
                match crate::StringReply::from_validated_payload(account, bytes) {
                    Ok(val) => RequestOutcome::ReplyString(val),
                    Err(_) => RequestOutcome::Failed,
                }
            }
            ValueType::ListRef => {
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
            ValueType::TypedListRef(_) | ValueType::MapRef(_) => {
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
}
