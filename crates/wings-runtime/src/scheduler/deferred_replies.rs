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

    pub(super) fn peek_reply_type(&self, owner: SchedulerPid, id: u64) -> Option<ValueType> {
        if self.active.load(Ordering::Acquire) == 0 {
            return None;
        }
        let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner
            .by_owner
            .get(&owner)
            .and_then(|entries| entries.get(&id))
            .map(|entry| entry.reply_type)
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
                let mut nodes = 0usize;
                let mut total_bytes = 0usize;
                if let Some(typed) = lists.typed.take()
                    && let Some(val) = typed.get(0).cloned()
                    && val
                        .validate_against_budget(
                            entry.reply_type,
                            mailbox.inner.module.manifest().schema_set(),
                            0,
                            &mut nodes,
                            &mut total_bytes,
                            self.config.transfer_budget,
                        )
                        .is_ok()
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
mod tests;
