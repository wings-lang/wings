use std::collections::HashMap;
use std::sync::Mutex;

use wings_abi::ValueType;

use super::envelope::Reply;
use super::{SchedulerPid, Shared, SharedMailbox};
use crate::RequestOutcome;

pub(super) struct DeferredEntry {
    pub(super) owner: SchedulerPid,
    pub(super) reply: Reply,
    pub(super) reply_type: ValueType,
}

struct DeferredInner {
    next_id: u64,
    entries: HashMap<u64, DeferredEntry>,
    by_owner: HashMap<SchedulerPid, Vec<u64>>,
}

pub(super) struct DeferredReplyTable {
    inner: Mutex<DeferredInner>,
}

impl DeferredReplyTable {
    pub(super) fn new() -> Self {
        Self {
            inner: Mutex::new(DeferredInner {
                next_id: 1,
                entries: HashMap::new(),
                by_owner: HashMap::new(),
            }),
        }
    }

    pub(super) fn insert(
        &self,
        owner: SchedulerPid,
        reply: Reply,
        reply_type: ValueType,
    ) -> Option<u64> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let id = inner.next_id;
        inner.next_id = inner.next_id.checked_add(1)?;
        inner.entries.insert(
            id,
            DeferredEntry {
                owner,
                reply,
                reply_type,
            },
        );
        inner.by_owner.entry(owner).or_default().push(id);
        Some(id)
    }

    pub(super) fn take(&self, owner: SchedulerPid, id: u64) -> Option<DeferredEntry> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.entries.get(&id).is_none_or(|e| e.owner != owner) {
            return None;
        }
        let entry = inner.entries.remove(&id)?;
        if let Some(list) = inner.by_owner.get_mut(&owner) {
            list.retain(|&x| x != id);
            if list.is_empty() {
                inner.by_owner.remove(&owner);
            }
        }
        Some(entry)
    }

    pub(super) fn drain_owner(&self, owner: SchedulerPid) -> Vec<DeferredEntry> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ids) = inner.by_owner.remove(&owner) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(entry) = inner.entries.remove(&id) {
                out.push(entry);
            }
        }
        out
    }

    pub(super) fn drain_all(&self) -> Vec<DeferredEntry> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.by_owner.clear();
        inner.entries.drain().map(|(_, entry)| entry).collect()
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
        let taken = std::mem::replace(reply, Reply::NONE);
        let Some(id) = self.deferred_replies.insert(pid, taken, reply_type) else {
            *reply = taken;
            return (wings_abi::STATUS_REPLY_REJECTED, 0);
        };
        let Some(cap) = wings_abi::encode_reply_handle(self.identity, id) else {
            if let Some(entry) = self.deferred_replies.take(pid, id) {
                *reply = entry.reply;
            }
            return (wings_abi::STATUS_REPLY_REJECTED, 0);
        };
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
