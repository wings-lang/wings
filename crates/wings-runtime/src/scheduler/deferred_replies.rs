use std::collections::HashMap;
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
            .reserve_checked(Resources {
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
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let entries = inner.by_owner.get_mut(&owner)?;
        let entry = entries.remove(&id)?;
        if entries.is_empty() {
            inner.by_owner.remove(&owner);
        }
        inner.count -= 1;
        Some(entry)
    }

    fn drain_owner(&self, owner: SchedulerPid) -> impl Iterator<Item = DeferredEntry> {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let entries = inner.by_owner.remove(&owner).unwrap_or_default();
        inner.count -= entries.len();
        entries.into_values()
    }

    pub(super) fn drain_all(&self) -> impl Iterator<Item = DeferredEntry> {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner.count = 0;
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
        for mut entry in self.deferred_replies.drain_owner(pid) {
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
}
