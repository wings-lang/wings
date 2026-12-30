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
        let deadline = Instant::now() + Duration::from_secs(if round % 4 == 0 { 0 } else { 30 });
        let (mut request, publisher) = replies.start(deadline, &process, ValueType::Int).unwrap();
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
    let typed_val = TypedValue::List(vec![TypedValue::Buffer(TypedBuffer::String("ok".into()))]);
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
        req_inline, req_shared, req_typed, req_empty, mailbox, account, handle, scheduler, tenant,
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
        let lease = RecordReply::reserve_shared(&account, 0, module.shared_type_schemas()).unwrap();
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
