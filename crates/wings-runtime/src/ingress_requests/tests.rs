use super::*;

#[test]
fn forwarding_holds_one_request_and_rolls_back_before_publication() {
    let limits = Resources {
        bytes: 1 << 20,
        requests: 1,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let registry = tenant.process(limits).unwrap();
    let room = tenant.process(limits).unwrap();
    let table = ReplyTable::new(&tenant, 1).unwrap();
    let handler = crate::tests::module().handler("Get").unwrap();
    let start = |deadline| {
        table
            .start_on(
                deadline,
                &registry,
                ValueType::Pid,
                0,
                None,
                Some((&handler, 32)),
            )
            .unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let (mut request, publisher) = start(deadline);
    assert_eq!(Arc::strong_count(&table), 2);
    let old = request.generation;
    let rejected = table.try_forward(0, old, &room, |_, steps| {
        assert_eq!(steps, 32);
        assert_eq!(runtime.used().requests, 1);
        None::<()>
    });
    assert_eq!(rejected, None);
    assert_eq!(room.used().requests, 0);
    assert_eq!(registry.used().requests, 1);
    publisher.complete(7);
    assert_eq!(request.try_take().unwrap(), Some(RequestOutcome::Reply(7)));
    assert_eq!(request.reply_type(), ValueType::Pid);
    for cancelled in [false, true] {
        let (mut request, publisher) = start(if cancelled { deadline } else { Instant::now() });
        if cancelled {
            request.cancel().unwrap();
        }
        let result = table.try_forward(0, request.generation, &room, |_, _| Some(()));
        assert_eq!(result, None);
        publisher.complete(8);
        let expected = if cancelled {
            RequestOutcome::Cancelled
        } else {
            RequestOutcome::TimedOut
        };
        assert_eq!(request.try_take().unwrap(), Some(expected));
        assert_eq!(runtime.used().requests, 0);
    }
    let (mut request, publisher) = start(deadline);
    let submit = |generation| table.try_forward(0, generation, &room, |_, _| Some(()));
    assert_eq!(submit(old), None);
    assert_eq!(submit(request.generation), Some(()));
    assert_eq!(submit(request.generation), None);
    assert_eq!(registry.used().requests, 0);
    assert_eq!(room.used().requests, 1);
    assert_eq!(tenant.used().requests, 1);
    request.cancel().unwrap();
    assert_eq!(request.try_take().unwrap(), Some(RequestOutcome::Cancelled));
    assert_eq!(request.reply_type(), ValueType::Int);
    assert_eq!(room.used().requests, 1);
    publisher.complete(9);
    assert_eq!(room.used().requests, 0);
    assert_eq!(runtime.used().requests, 0);
}

#[test]
fn unready_result_poll_does_not_lock_slots_and_reuse_clears_readiness() {
    let account = ResourceAccount::runtime(Resources {
        bytes: 8192,
        requests: 1,
        ..Resources::default()
    });
    let table = ReplyTable::new(&account, 1).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    for cancel in [false, true] {
        let (mut request, publisher) = table.start(deadline, &account, ValueType::Int).unwrap();
        assert!(!table.slots[0].is_ready(Ordering::Acquire));
        {
            let slot = table.slots[0].lock();
            assert!(slot.pending.as_ref().unwrap().outcome.is_none());
            assert_eq!(request.try_take().unwrap(), None);
        }
        if cancel {
            request.cancel().unwrap();
            assert!(table.slots[0].is_ready(Ordering::Acquire));
            assert_eq!(request.try_take().unwrap(), Some(RequestOutcome::Cancelled));
            assert_eq!(account.used().requests, 1);
            drop(publisher);
        } else {
            publisher.complete(17);
            assert!(table.slots[0].is_ready(Ordering::Acquire));
            assert_eq!(request.try_take().unwrap(), Some(RequestOutcome::Reply(17)));
        }
        assert!(request.try_take().is_err());
        assert_eq!(account.used().requests, 0);
    }
    drop(table);
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn observed_trace_survives_generation_retirement_and_slot_reuse() {
    let account = ResourceAccount::runtime(Resources {
        bytes: 1 << 20,
        requests: 1,
        ..Resources::default()
    });
    let config = crate::RequestTraceConfig::default()
        .with_targets(&[7])
        .unwrap();
    let table = ReplyTable::new_with_trace(&account, 1, Some(config)).unwrap();
    table.enable_request_trace();
    let (mut request, publisher) = table
        .start(
            Instant::now() + Duration::from_secs(60),
            &account,
            ValueType::Int,
        )
        .unwrap();
    table.select_request_trace(&request, &[7]);
    publisher.complete(17);
    assert_eq!(request.try_take().unwrap(), Some(RequestOutcome::Reply(17)));

    let snapshot = table.request_trace_snapshot().unwrap();
    assert_eq!(snapshot.requests.len(), 1);
    let phases = snapshot.requests[0]
        .events
        .iter()
        .map(|event| event.phase)
        .collect::<Vec<_>>();
    assert_eq!(phases, ["admission", "observed"]);

    let (mut reused, publisher) = table
        .start(
            Instant::now() + Duration::from_secs(60),
            &account,
            ValueType::Int,
        )
        .unwrap();
    assert_ne!(reused.generation, request.generation);
    table.select_request_trace(&reused, &[7]);
    publisher.complete(18);
    assert_eq!(reused.try_take().unwrap(), Some(RequestOutcome::Reply(18)));
    let snapshot = table.request_trace_snapshot().unwrap();
    assert_eq!(snapshot.requests.len(), 2);
    assert_eq!(snapshot.requests[0].label, 7);
    assert_eq!(snapshot.requests[0].generation, request.generation);
    assert_eq!(snapshot.requests[0].events.len(), 2);
    assert_eq!(snapshot.requests[1].generation, reused.generation);
    assert_eq!(snapshot.requests[1].events.len(), 2);
}

#[test]
fn unready_result_still_observes_deadline_and_retains_publisher_capacity() {
    let account = ResourceAccount::runtime(Resources {
        bytes: 8192,
        requests: 1,
        ..Resources::default()
    });
    let table = ReplyTable::new(&account, 1).unwrap();
    let (mut request, publisher) = table
        .start(Instant::now(), &account, ValueType::BytesRef)
        .unwrap();
    assert!(!table.slots[0].is_ready(Ordering::Acquire));
    assert_eq!(request.try_take().unwrap(), Some(RequestOutcome::TimedOut));
    assert_eq!(account.used().requests, 1);
    assert!(
        table
            .start(Instant::now(), &account, ValueType::Int)
            .is_err()
    );
    drop(publisher);
    assert_eq!(account.used().requests, 0);
    drop((request, table));
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn poll_uses_the_caller_clock_for_readiness_and_deadline() {
    let account = ResourceAccount::runtime(Resources {
        bytes: 8192,
        requests: 1,
        ..Resources::default()
    });
    let table = ReplyTable::new(&account, 1).unwrap();
    let now = Instant::now();
    {
        let (mut request, publisher) = table
            .start(now + Duration::from_secs(60), &account, ValueType::Int)
            .unwrap();
        // A caller-captured instant before both readiness and deadline: none.
        assert_eq!(request.poll(now).unwrap(), None);
        assert_eq!(request.wait(Duration::ZERO).unwrap(), None);
        publisher.complete(23);
        // Readiness wins regardless of the captured clock, and the result is
        // consumed exactly once; a later poll reports the consumed handle.
        assert_eq!(request.poll(now).unwrap(), Some(RequestOutcome::Reply(23)));
        assert!(request.poll(now).is_err());
        assert_eq!(account.used().requests, 0);
    }

    // A captured instant at or past the deadline takes the timed-out result.
    let due = Instant::now();
    let (mut request, publisher) = table.start(due, &account, ValueType::Int).unwrap();
    assert_eq!(request.poll(due).unwrap(), Some(RequestOutcome::TimedOut));
    // A timed-out slot keeps its admission until the publisher retires.
    assert_eq!(account.used().requests, 1);
    drop(publisher);
    assert_eq!(account.used().requests, 0);
    drop((request, table));
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn reply_segments_restore_free_bits_and_request_quota_on_denial() {
    let limit = Resources {
        bytes: 1 << 20,
        requests: 65,
        ..Resources::default()
    };
    let account = ResourceAccount::runtime(limit);
    let table = ReplyTable::new(&account, 65).unwrap();
    let baseline = account.used().bytes;
    let hold = account.reserve_bytes(limit.bytes - baseline).unwrap();
    let start = || {
        table.start(
            Instant::now() + Duration::from_secs(10),
            &account,
            ValueType::Int,
        )
    };
    let active: Vec<_> = (0..64).map(|_| start().unwrap()).collect();
    assert!(start().is_err());
    assert_eq!(account.used().requests, 64);
    assert_eq!(table.slots.allocated_segments(), 1);
    drop(hold);
    let tail = start().unwrap();
    assert_eq!(tail.0.slot, 64);
    assert_eq!(
        account.used().bytes,
        baseline + std::mem::size_of::<ReplySlot>() as u64
    );
    drop((tail, active));
    drop(table);
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn readiness_storage_is_admitted_before_allocation_at_each_tier() {
    let required = (std::mem::size_of::<ReplyTable>()
        + RequestTable::<ReplySlot>::directory_bytes(64)
        + 64 * std::mem::size_of::<ReplySlot>()
        + std::mem::size_of::<AlignedWord>()
        + 128usize.max(crate::native::sync::shared_bytes(1, 1))) as u64;
    for restricted in 0..3 {
        let limits = |level| Resources {
            bytes: required - u64::from(level == restricted),
            requests: 1,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits(0));
        let tenant = runtime.tenant(limits(1)).unwrap();
        let process = tenant.process(limits(2)).unwrap();
        assert!(ReplyTable::new(&process, 64).is_err());
        assert_eq!(runtime.used(), Resources::default());
    }
    let limits = Resources {
        bytes: required,
        requests: 1,
        ..Resources::default()
    };
    let account = ResourceAccount::runtime(limits);
    let table = ReplyTable::new(&account, 64).unwrap();
    assert_eq!(account.used().bytes, required);
    drop(table);
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn readiness_is_per_slot_and_concurrent_publication_is_consumed_once() {
    let account = ResourceAccount::runtime(Resources {
        bytes: 1 << 20,
        requests: 64,
        ..Resources::default()
    });
    let table = ReplyTable::new(&account, 64).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut requests = Vec::new();
    let mut publishers = Vec::new();
    for index in 0..64 {
        let (request, publisher) = table.start(deadline, &account, ValueType::Int).unwrap();
        assert_eq!(request.slot, index);
        requests.push(request);
        publishers.push(publisher);
    }
    let gate = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let gate = &gate;
        scope.spawn(move || {
            gate.wait();
            for (index, publisher) in publishers.into_iter().enumerate().rev() {
                publisher.complete(index as i64);
                std::thread::yield_now();
            }
        });
        let guards: Vec<_> = (0..table.slots.len())
            .map(|index| table.slots[index].lock())
            .collect();
        for request in &mut requests {
            assert_eq!(request.try_take().unwrap(), None);
        }
        drop(guards);
        gate.wait();
        for (index, request) in requests.iter_mut().enumerate() {
            loop {
                assert!(Instant::now() < deadline);
                if let Some(outcome) = request.try_take().unwrap() {
                    assert_eq!(outcome, RequestOutcome::Reply(index as i64));
                    assert!(request.try_take().is_err());
                    break;
                }
                std::thread::yield_now();
            }
        }
    });
    assert_eq!(account.used().requests, 0);
    drop((requests, table));
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn positive_deadline_wait_and_publication_respect_operation_bounds_and_reuse() {
    for complete in [false, true] {
        for late in [false, true] {
            let limits = Resources {
                bytes: 8192,
                requests: 1,
                ..Resources::default()
            };
            let account = ResourceAccount::runtime(limits);
            let table = ReplyTable::new(&account, 1).unwrap();
            for _ in 0..16 {
                let deadline = Instant::now() + Duration::from_millis(1);
                let (mut request, publisher) =
                    table.start(deadline, &account, ValueType::Int).unwrap();
                let race = std::sync::Barrier::new(2);
                let released = std::sync::Barrier::new(2);
                let (terminal, before, after, observed) = std::thread::scope(|scope| {
                    let race = &race;
                    let released = &released;
                    let producer = scope.spawn(move || {
                        race.wait();
                        if late {
                            while Instant::now() < deadline {
                                std::thread::yield_now();
                            }
                            released.wait();
                        }
                        let before = Instant::now();
                        if complete {
                            publisher.complete(7);
                        } else {
                            drop(publisher);
                        }
                        (before, Instant::now())
                    });
                    race.wait();
                    let terminal = request.wait(Duration::from_secs(1)).unwrap().unwrap();
                    let observed = Instant::now();
                    if late {
                        assert_eq!(terminal, RequestOutcome::TimedOut);
                        assert_eq!(account.used().requests, 1);
                        let before = account.used();
                        assert!(table.start(deadline, &account, ValueType::Int).is_err());
                        assert_eq!(account.used(), before);
                        released.wait();
                    }
                    let (before, after) = producer.join().unwrap();
                    (terminal, before, after, observed)
                });
                let published = if complete {
                    RequestOutcome::Reply(7)
                } else {
                    RequestOutcome::Failed
                };
                if after < deadline {
                    assert_eq!(terminal, published);
                } else if before >= deadline {
                    assert_eq!(terminal, RequestOutcome::TimedOut);
                } else {
                    assert!(terminal == published || terminal == RequestOutcome::TimedOut);
                }
                if terminal == RequestOutcome::TimedOut {
                    assert!(observed >= deadline);
                }
                assert!(request.try_take().is_err());
                assert!(request.cancel().is_err());
                assert_eq!(account.used().requests, 0);
                let (mut next, publisher) = table
                    .start(
                        Instant::now() + Duration::from_secs(60),
                        &account,
                        ValueType::Int,
                    )
                    .unwrap();
                assert_eq!(next.try_take().unwrap(), None);
                publisher.complete(11);
                assert_eq!(next.try_take().unwrap(), Some(RequestOutcome::Reply(11)));
                assert_eq!(account.used().requests, 0);
            }
            drop(table);
            assert_eq!(account.used(), Resources::default());
        }
    }
}

#[test]
fn positive_deadline_cancel_publication_races_keep_a_legal_first_terminal() {
    let limits = Resources {
        bytes: 8192,
        requests: 1,
        ..Resources::default()
    };
    let account = ResourceAccount::runtime(limits);
    let table = ReplyTable::new(&account, 1).unwrap();
    for late in [false, true] {
        for _ in 0..32 {
            let deadline = Instant::now() + Duration::from_millis(1);
            let (mut request, publisher) = table.start(deadline, &account, ValueType::Int).unwrap();
            let race = std::sync::Barrier::new(2);
            let (
                terminal,
                published_before,
                published_after,
                cancelled_before,
                cancelled_after,
                observed,
            ) = std::thread::scope(|scope| {
                let race = &race;
                let producer = scope.spawn(move || {
                    race.wait();
                    if late {
                        while Instant::now() < deadline {
                            std::thread::yield_now();
                        }
                    }
                    let before = Instant::now();
                    publisher.complete(7);
                    (before, Instant::now())
                });
                race.wait();
                if late {
                    while Instant::now() < deadline {
                        std::thread::yield_now();
                    }
                }
                let cancelled_before = Instant::now();
                request.cancel().unwrap();
                let cancelled_after = Instant::now();
                let terminal = request.try_take().unwrap().unwrap();
                let observed = Instant::now();
                let (published_before, published_after) = producer.join().unwrap();
                (
                    terminal,
                    published_before,
                    published_after,
                    cancelled_before,
                    cancelled_after,
                    observed,
                )
            });
            match terminal {
                RequestOutcome::Reply(7) => assert!(published_before < deadline),
                RequestOutcome::Cancelled => assert!(cancelled_before < deadline),
                RequestOutcome::TimedOut => assert!(observed >= deadline),
                unexpected => panic!("unexpected terminal: {unexpected:?}"),
            }
            if published_after < deadline && published_after < cancelled_before {
                assert_eq!(terminal, RequestOutcome::Reply(7));
            }
            if cancelled_after < deadline && cancelled_after < published_before {
                assert_eq!(terminal, RequestOutcome::Cancelled);
            }
            if published_before >= deadline && cancelled_before >= deadline {
                assert_eq!(terminal, RequestOutcome::TimedOut);
            }
            assert!(request.try_take().is_err());
            assert!(request.cancel().is_err());
            assert_eq!(account.used().requests, 0);
        }
    }
    drop(table);
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn concurrent_result_cancel_publish_and_drop_keep_one_terminal_and_release_each_slot() {
    for expired in [false, true] {
        for complete in [false, true] {
            let limits = Resources {
                bytes: 8192,
                requests: 1,
                ..Resources::default()
            };
            let account = ResourceAccount::runtime(limits);
            let table = ReplyTable::new(&account, 1).unwrap();
            for _ in 0..16 {
                let deadline = Instant::now()
                    + if expired {
                        Duration::ZERO
                    } else {
                        Duration::from_secs(60)
                    };
                let (mut request, publisher) =
                    table.start(deadline, &account, ValueType::Int).unwrap();
                let race = std::sync::Barrier::new(2);
                let terminal = std::thread::scope(|scope| {
                    let race = &race;
                    let producer = scope.spawn(move || {
                        race.wait();
                        if complete {
                            publisher.complete(7);
                        } else {
                            drop(publisher);
                        }
                    });
                    race.wait();
                    request.cancel().unwrap();
                    let terminal = request.try_take().unwrap().unwrap();
                    assert!(request.try_take().is_err());
                    assert!(request.cancel().is_err());
                    producer.join().unwrap();
                    terminal
                });
                if expired {
                    assert_eq!(terminal, RequestOutcome::TimedOut);
                } else if complete {
                    assert!(matches!(
                        terminal,
                        RequestOutcome::Cancelled | RequestOutcome::Reply(7)
                    ));
                } else {
                    assert!(matches!(
                        terminal,
                        RequestOutcome::Cancelled | RequestOutcome::Failed
                    ));
                }
                assert_eq!(account.used().requests, 0);
                let (mut next, publisher) = table
                    .start(
                        Instant::now() + Duration::from_secs(60),
                        &account,
                        ValueType::Int,
                    )
                    .unwrap();
                assert_eq!(next.try_take().unwrap(), None);
                publisher.complete(11);
                assert_eq!(next.try_take().unwrap(), Some(RequestOutcome::Reply(11)));
                assert_eq!(account.used().requests, 0);
            }
            drop(table);
            assert_eq!(account.used(), Resources::default());
        }
    }
}

#[test]
fn shared_results_charge_original_process_and_reject_foreign_paths_and_types() {
    let limits = Resources {
        bytes: 1 << 20,
        requests: 4,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let first = tenant.process_accounted(limits).unwrap();
    let second = tenant.process_accounted(limits).unwrap();
    let other_tenant = runtime.tenant_accounted(limits).unwrap();
    let foreign = other_tenant.process_accounted(limits).unwrap();
    let table = ReplyTable::new(&tenant, 2).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let baseline = runtime.used();
    assert!(table.start(deadline, &foreign, ValueType::Int).is_err());
    assert!(table.start(deadline, &first, ValueType::RequestId).is_err());
    assert_eq!(runtime.used(), baseline);
    let (mut one, publisher_one) = table.start(deadline, &first, ValueType::Bool).unwrap();
    let (mut two, publisher_two) = table.start(deadline, &second, ValueType::Int).unwrap();
    assert_eq!(first.used().requests, 1);
    assert_eq!(second.used().requests, 1);
    let full = runtime.used();
    assert!(table.start(deadline, &first, ValueType::Unit).is_err());
    assert_eq!(runtime.used(), full);
    one.cancel().unwrap();
    assert_eq!(one.try_take().unwrap(), Some(RequestOutcome::Cancelled));
    assert_eq!(first.used().requests, 1);
    assert!(table.start(deadline, &second, ValueType::Unit).is_err());
    drop(publisher_one);
    assert_eq!(first.used().requests, 0);
    publisher_two.complete(7);
    assert_eq!(two.try_take().unwrap(), Some(RequestOutcome::Reply(7)));
    assert_eq!(second.used().requests, 0);
    drop((
        one,
        two,
        table,
        first,
        second,
        foreign,
        tenant,
        other_tenant,
    ));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn shared_results_respect_each_tier_request_admission_without_partial_slots() {
    for level in 0..3 {
        let limits = Resources {
            bytes: 1 << 20,
            requests: 1,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let account = tenant.process_accounted(limits).unwrap();
        let levels = [&runtime, &tenant, &account];
        let table = ReplyTable::new(&tenant, 1).unwrap();
        let guard = levels[level]
            .reserve(Resources {
                requests: 1,
                ..Resources::default()
            })
            .unwrap();
        let baseline = levels.map(ResourceAccount::used);
        let deadline = Instant::now() + Duration::from_secs(60);
        assert!(table.start(deadline, &account, ValueType::Int).is_err());
        assert_eq!(levels.map(ResourceAccount::used), baseline);
        drop(guard);
        let (mut result, publisher) = table.start(deadline, &account, ValueType::Int).unwrap();
        publisher.complete(3);
        assert_eq!(result.try_take().unwrap(), Some(RequestOutcome::Reply(3)));
        assert_eq!(account.used().requests, 0);
        drop((result, table, account, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn retired_generation_never_wraps_and_old_publisher_cannot_finish_reused_slot() {
    let limits = Resources {
        bytes: 8192,
        requests: 2,
        ..Resources::default()
    };
    let account = ResourceAccount::runtime(limits);
    let table = ReplyTable::new(&account, 1).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let (mut first, old) = table.start(deadline, &account, ValueType::Int).unwrap();
    table.finish(old.slot as usize, old.generation, RequestOutcome::Reply(1));
    assert_eq!(first.try_take().unwrap(), Some(RequestOutcome::Reply(1)));
    let (mut second, publisher) = table.start(deadline, &account, ValueType::Int).unwrap();
    drop(old);
    assert_eq!(second.try_take().unwrap(), None);
    publisher.complete(2);
    assert_eq!(second.try_take().unwrap(), Some(RequestOutcome::Reply(2)));
    table.slots[0].lock().generation = u32::MAX;
    let (mut last, publisher) = table.start(deadline, &account, ValueType::Int).unwrap();
    publisher.complete(3);
    assert_eq!(last.try_take().unwrap(), Some(RequestOutcome::Reply(3)));
    assert!(table.start(deadline, &account, ValueType::Int).is_err());
    drop((first, second, last, table));
    assert_eq!(account.used(), Resources::default());
}

#[cfg(unix)]
#[test]
fn prebound_replies_only_wake_the_current_shard_on_slot_reuse() {
    use std::os::{fd::AsRawFd, unix::net::UnixDatagram};
    let account = ResourceAccount::runtime(Resources {
        bytes: 16384,
        requests: 1,
        ..Resources::default()
    });
    let table = ReplyTable::new(&account, 1).unwrap();
    let mut writes = [0_u64; 2];
    let sockets = [0, 1].map(|shard| {
        let (reader, writer) = UnixDatagram::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        writer.set_nonblocking(true).unwrap();
        table.set_reactor_wake_fd_shard(shard, writer.as_raw_fd());
        (reader, writer)
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    for shard in [1, 0, 1] {
        for outcome in [
            RequestOutcome::Reply(7),
            RequestOutcome::Failed,
            RequestOutcome::Cancelled,
        ] {
            let (mut request, publisher) = table
                .start_on(deadline, &account, ValueType::Int, shard, None, None)
                .unwrap();
            match outcome {
                RequestOutcome::Reply(value) => publisher.complete(value),
                RequestOutcome::Failed => drop(publisher),
                RequestOutcome::Cancelled => {
                    request.cancel().unwrap();
                    drop(publisher);
                }
                _ => unreachable!(),
            }
            writes[usize::from(shard)] += 1;
            assert_eq!(table.wake_writes(), writes[0] + writes[1]);
            for (index, (reader, _)) in sockets.iter().enumerate() {
                let wake = &table.reactor_wakes[index];
                assert_eq!(wake.writes.load(Ordering::Relaxed), writes[index]);
                assert_eq!(wake.writers.load(Ordering::SeqCst), 0);
                if index == usize::from(shard) {
                    assert_eq!(reader.recv(&mut [0]).unwrap(), 1);
                    table.ack_reactor_wake_shard(index);
                    assert!(table.arm_reactor_wait(index));
                }
                assert_eq!(
                    reader.recv(&mut [0]).unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
            }
            assert_eq!(request.try_take().unwrap(), Some(outcome));
            assert_eq!(account.used().requests, 0);
        }
    }
    for shard in 0..sockets.len() {
        table.set_reactor_wake_fd_shard(shard, -1);
    }
}

#[cfg(unix)]
#[test]
fn non_scalar_finish_and_abandon_notify_reactor_wake_fd_immediately() {
    let limits = Resources {
        bytes: 16384,
        processes: 4,
        requests: 4,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let table = ReplyTable::new(&tenant, 2).unwrap();
    let mut fds = [-1; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    table.set_reactor_wake_fd_shard(0, fds[1]);

    // 1. Slow-path `finish` (e.g. non-scalar string/list/record or Failed) wakes pipe.
    let (mut req1, pub1) = table
        .start(
            Instant::now() + Duration::from_secs(10),
            &account,
            ValueType::ListRef,
        )
        .unwrap();
    let list_reply = crate::IntListReply::copy(&account, &[10, 20]).unwrap();
    table.complete(
        pub1.slot,
        pub1.generation,
        RequestOutcome::ReplyList(list_reply),
    );
    drop(pub1);
    let mut byte = 0u8;
    assert_eq!(
        unsafe { libc::read(fds[0], std::ptr::from_mut(&mut byte).cast(), 1) },
        1
    );
    table.ack_reactor_wake_shard(0);
    assert!(table.arm_reactor_wait(0));
    assert!(matches!(
        req1.try_take().unwrap(),
        Some(RequestOutcome::ReplyList(_))
    ));

    // 2. Abandon also wakes reactor pipe immediately.
    let (mut req2, pub2) = table
        .start(
            Instant::now() + Duration::from_secs(10),
            &account,
            ValueType::Int,
        )
        .unwrap();
    table.abandon(pub2.slot, pub2.generation);
    drop(pub2);
    assert_eq!(
        unsafe { libc::read(fds[0], std::ptr::from_mut(&mut byte).cast(), 1) },
        1
    );
    table.ack_reactor_wake_shard(0);
    assert_eq!(req2.try_take().unwrap(), Some(RequestOutcome::Failed));
    table.notify_reactor_shard(0);
    assert!(!table.arm_reactor_wait(0));
    assert_eq!(table.wake_writes(), 2);
    table.ack_reactor_wake_shard(0);
    assert!(table.arm_reactor_wait(0));

    table.set_reactor_wake_fd_shard(0, -1);
    unsafe {
        libc::close(fds[0]);
        libc::close(fds[1]);
    }
    drop((req1, req2, table, account, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[cfg(unix)]
#[test]
fn reactor_ready_queue_records_slots_and_marks_overflow() {
    let limits = Resources {
        bytes: 1 << 20,
        processes: 4,
        requests: (REACTOR_READY_QUEUE_CAP + 8) as u64,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let total = REACTOR_READY_QUEUE_CAP + 4;
    let table = ReplyTable::new(&tenant, total).unwrap();
    let mut fds = [-1; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    table.set_reactor_wake_fd_shard(0, fds[1]);

    let deadline = Instant::now() + Duration::from_secs(10);
    let (mut req, pub0) = table.start(deadline, &account, ValueType::Int).unwrap();
    let expected_slot = req.slot();
    table.complete(pub0.slot, pub0.generation, RequestOutcome::Reply(42));
    std::mem::forget(pub0);
    let mut ready = [0u16; REACTOR_READY_QUEUE_CAP];
    let (count, overflow) = table.drain_ready_slots(0, &mut ready);
    assert_eq!(count, 1);
    assert!(!overflow);
    assert_eq!(ready[0], expected_slot);
    assert_eq!(req.try_take().unwrap(), Some(RequestOutcome::Reply(42)));

    // Overflow the bounded queue and verify overflow flag triggers scan fallback.
    let mut pending = Vec::with_capacity(total);
    for idx in 0..total {
        let (r, p) = table.start(deadline, &account, ValueType::Int).unwrap();
        table.complete(p.slot, p.generation, RequestOutcome::Reply(idx as i64));
        std::mem::forget(p);
        pending.push(r);
    }
    let (count, overflow) = table.drain_ready_slots(0, &mut ready);
    assert_eq!(count, REACTOR_READY_QUEUE_CAP);
    assert!(overflow);
    for (idx, mut r) in pending.into_iter().enumerate() {
        assert_eq!(
            r.try_take().unwrap(),
            Some(RequestOutcome::Reply(idx as i64))
        );
    }

    table.set_reactor_wake_fd_shard(0, -1);
    unsafe {
        libc::close(fds[0]);
        libc::close(fds[1]);
    }
    drop((req, table, account, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn stale_scalar_completion_cannot_overwrite_reused_slot_value() {
    let account = ResourceAccount::runtime(Resources {
        bytes: 8192,
        requests: 2,
        ..Resources::default()
    });
    let table = ReplyTable::new(&account, 1).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);

    // Generation 1 completes and frees slot 0.
    let (mut req1, pub1) = table.start(deadline, &account, ValueType::Int).unwrap();
    let stale_slot = pub1.slot;
    let stale_gen = pub1.generation;
    pub1.complete(111);
    assert_eq!(req1.try_take().unwrap(), Some(RequestOutcome::Reply(111)));

    // Generation 2 reuses slot 0 and publishes its own scalar reply.
    let (mut req2, pub2) = table.start(deadline, &account, ValueType::Int).unwrap();
    assert_eq!(req2.slot, stale_slot as usize);
    assert_ne!(req2.generation, stale_gen);
    pub2.complete(222);

    // A lagging scalar completion for generation 1 arrives before req2 reads
    // `scalar_value`; it must never overwrite generation 2's reply value.
    table.complete(stale_slot, stale_gen, RequestOutcome::Reply(999));
    assert_eq!(req2.try_take().unwrap(), Some(RequestOutcome::Reply(222)));

    drop((req1, req2, table));
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn seeded_request_lifecycle_replay_matches_tla_safety_invariants() {
    // Deterministic seeded replay of AskLifecycle.tla transitions:
    // Allocate -> (Publish | Cancel | Timeout | Drop | StalePublish) -> Retire.
    // Verifies NoStaleOverwrite, AtMostOnceCommit, and QuiescentNoLeaks across
    // repeated slot generations, and asserts identical outcome sequences on replay.
    fn run_seed(seed: u64) -> Vec<(u32, u8)> {
        let limits = Resources {
            bytes: 1 << 20,
            requests: 4,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let process = tenant.process(limits).unwrap();
        let table = ReplyTable::new(&tenant, 1).unwrap();
        let mut state = seed;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state >> 32
        };
        let mut history = Vec::new();
        let mut stale: Option<(u16, u32)> = None;
        for step in 0..64i64 {
            let action = (next() % 5) as u8;
            let deadline = if action == 2 {
                Instant::now()
            } else {
                Instant::now() + Duration::from_secs(30)
            };
            let (mut req, publisher) = table.start(deadline, &process, ValueType::Int).unwrap();
            let (slot, generation) = (publisher.slot, publisher.generation);
            assert_eq!(process.used().requests, 1);

            // Inject stale-generation publication from previous round (NoStaleOverwrite).
            if let Some((old_slot, old_gen)) = stale {
                table.complete(old_slot, old_gen, RequestOutcome::Reply(-999));
            }

            let tag = match action {
                0 => {
                    publisher.complete(step);
                    assert_eq!(req.try_take().unwrap(), Some(RequestOutcome::Reply(step)));
                    assert!(req.try_take().is_err());
                    0
                }
                1 => {
                    req.cancel().unwrap();
                    assert_eq!(req.try_take().unwrap(), Some(RequestOutcome::Cancelled));
                    publisher.complete(step);
                    1
                }
                2 => {
                    assert_eq!(req.try_take().unwrap(), Some(RequestOutcome::TimedOut));
                    drop(publisher);
                    2
                }
                3 => {
                    drop(publisher);
                    assert_eq!(req.try_take().unwrap(), Some(RequestOutcome::Failed));
                    3
                }
                _ => {
                    drop(req);
                    publisher.complete(step);
                    4
                }
            };
            history.push((generation, tag));
            stale = Some((slot, generation));
            // QuiescentNoLeaks: after both caller and publisher close, charges are zero.
            assert_eq!(process.used().requests, 0);
            assert_eq!(runtime.used().requests, 0);
        }
        drop((table, process, tenant));
        assert_eq!(runtime.used(), Resources::default());
        history
    }

    let first = run_seed(0x5eed_cafe_1234);
    let replay = run_seed(0x5eed_cafe_1234);
    assert_eq!(first, replay, "same seed must replay identical transitions");
    let other = run_seed(0xdead_beef_5678);
    assert_ne!(
        first, other,
        "distinct seeds must explore distinct schedules"
    );
}
