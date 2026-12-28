use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use wings_abi::{CONTROL_CANCELLED, CONTROL_YIELD_REQUESTED, StatusCode};

use crate::compact_ptr::{AtomicOnceBox, TaggedBox2};
use crate::control_flag::{ControlFlag, ControlMirrorGuard, FlagWord};
use crate::error::check_status;
use crate::lazy_table::{LAZY_SEGMENT_LEN, LazyTable, RequestTable};
use crate::request_trace::{
    PHASE_ADMISSION, PHASE_ENVELOPE_POP, PHASE_MAILBOX_PUBLISH, PHASE_OBSERVED,
    PHASE_READY_ENQUEUE, PHASE_READY_NOOP, PHASE_REPLY_PUBLISH, PHASE_SEND_RETURN,
    PHASE_SLICE_BEGIN, PHASE_SLICE_END, RequestTrace, RequestTraceConfig,
};
use crate::supervision::RestartHistory;
use crate::timer::SharedDeadlineTimer;
use crate::{PreemptionToken, ResourceAccount, Resources, RestartPolicy};

fn make_account(bytes: u64) -> ResourceAccount {
    let lim = Resources {
        bytes,
        processes: 16,
        messages: 16,
        requests: 16,
    };
    ResourceAccount::runtime(lim).tenant(lim).unwrap()
}

#[test]
fn check_status_maps_every_abi_status_code_and_rejects_unknown() {
    assert!(check_status(StatusCode::Ok.as_u32()).is_ok());
    for raw in 1..=19u32 {
        let msg = check_status(raw).unwrap_err();
        assert!(!msg.is_empty(), "empty message for status {raw}");
        assert!(!msg.starts_with("unknown"), "unexpected unknown for {raw}");
    }
    let unknown = check_status(20).unwrap_err();
    assert!(unknown.contains("unknown scalar ABI status 20"));
    assert!(check_status(u32::MAX).unwrap_err().contains("unknown"));
}

#[test]
fn restart_history_validates_policy_bounds_and_never_mode() {
    let never = RestartHistory::new(RestartPolicy::Never).unwrap();
    assert!(!never.enabled());

    assert!(
        RestartHistory::new(RestartPolicy::OnFailure {
            max_restarts: 0,
            within: Duration::from_secs(1),
        })
        .is_err()
    );
    assert!(
        RestartHistory::new(RestartPolicy::OnFailure {
            max_restarts: 65,
            within: Duration::from_secs(1),
        })
        .is_err()
    );
    assert!(
        RestartHistory::new(RestartPolicy::OnFailure {
            max_restarts: 1,
            within: Duration::ZERO,
        })
        .is_err()
    );
    assert!(
        RestartHistory::new(RestartPolicy::OnFailure {
            max_restarts: 1,
            within: Duration::MAX,
        })
        .is_err()
    );

    let mut hist = RestartHistory::new(RestartPolicy::OnFailure {
        max_restarts: 64,
        within: Duration::from_secs(5),
    })
    .unwrap();
    assert!(hist.enabled());
    let t0 = Instant::now();
    for i in 0..64 {
        assert!(hist.admit(t0 + Duration::from_millis(i)));
        hist.record(t0 + Duration::from_millis(i));
    }
    assert!(!hist.admit(t0 + Duration::from_secs(4)));
    assert!(hist.admit(t0 + Duration::from_secs(5)));
}

#[test]
fn tagged_box2_and_atomic_once_box_cover_mut_clear_and_repeated_swaps() {
    struct Item {
        drops: Arc<AtomicUsize>,
    }
    impl Drop for Item {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    let drops_a = Arc::new(AtomicUsize::new(0));
    let drops_b = Arc::new(AtomicUsize::new(0));
    let mut tb = TaggedBox2::<Item, Item>::empty();
    tb.clear(); // idempotent on empty
    assert!(tb.as_first_mut().is_none());

    for _ in 0..5u64 {
        tb.set_first(Some(Box::new(Item {
            drops: drops_a.clone(),
        })));
        tb.set_second(Box::new(Item {
            drops: drops_b.clone(),
        }));
    }
    assert_eq!(drops_a.load(Ordering::Relaxed), 5);
    assert_eq!(drops_b.load(Ordering::Relaxed), 4);
    tb.set_first(None);
    assert!(tb.is_empty());
    assert_eq!(drops_b.load(Ordering::Relaxed), 5);

    let mut once = AtomicOnceBox::<u64>::empty();
    assert!(once.get_mut().is_none());
    let (_, won) = once.get_or_try_init::<()>(|| Ok(Box::new(11))).unwrap();
    assert!(won);
    *once.get_mut().unwrap() = 22;
    assert_eq!(once.get(), Some(&22));
    let (v, won_again) = once.get_or_try_init::<()>(|| Ok(Box::new(99))).unwrap();
    assert!(!won_again);
    assert_eq!(*v, 22);
}

#[test]
fn flag_word_transitions_through_multi_single_empty_and_presignalled_attach() {
    let fw = FlagWord::with_aux(0x1234);
    assert_eq!(fw.aux(), 0x1234);
    assert_eq!(fw.as_atomic().load(Ordering::Relaxed), 0);

    // Pre-signalled flag immediately propagates to newly attached mirror.
    let cancel = ControlFlag::default();
    let preempt = ControlFlag::default();
    cancel.signal(CONTROL_CANCELLED);

    let t1 = AtomicU32::new(0);
    let t2 = AtomicU32::new(0);
    let t3 = AtomicU32::new(0);

    let g1 = ControlMirrorGuard::bind(&cancel, &preempt, &t1);
    assert_eq!(t1.load(Ordering::Acquire), CONTROL_CANCELLED);

    let g2 = ControlMirrorGuard::bind(&cancel, &preempt, &t2);
    let g3 = ControlMirrorGuard::bind(&cancel, &preempt, &t3);
    assert_eq!(t2.load(Ordering::Acquire), CONTROL_CANCELLED);
    assert_eq!(t3.load(Ordering::Acquire), CONTROL_CANCELLED);

    preempt.signal(CONTROL_YIELD_REQUESTED);
    let both = CONTROL_CANCELLED | CONTROL_YIELD_REQUESTED;
    assert_eq!(t1.load(Ordering::Acquire), both);
    assert_eq!(t2.load(Ordering::Acquire), both);
    assert_eq!(t3.load(Ordering::Acquire), both);

    // Detach back down from 3 -> 2 -> 1 -> 0 and confirm remaining mirrors still update.
    drop(g2);
    preempt.swap_clear(CONTROL_YIELD_REQUESTED);
    assert_eq!(t1.load(Ordering::Acquire), CONTROL_CANCELLED);
    assert_eq!(t3.load(Ordering::Acquire), CONTROL_CANCELLED);

    drop(g1);
    cancel.swap_clear(CONTROL_CANCELLED);
    assert_eq!(t3.load(Ordering::Acquire), 0);

    drop(g3);
    // Re-signalling with zero attached mirrors must not panic.
    cancel.signal(CONTROL_CANCELLED);
    assert_eq!(cancel.swap_clear(CONTROL_CANCELLED), 1);
}

#[test]
fn lazy_table_zero_length_request_table_and_directory_bytes() {
    let account = make_account(1 << 20);
    assert_eq!(LazyTable::<u64>::directory_bytes(0), 0);
    assert_eq!(
        LazyTable::<u64>::directory_bytes(LAZY_SEGMENT_LEN + 1),
        2 * std::mem::size_of::<usize>()
    );

    let mut empty = LazyTable::<u64>::new(&account, 0, || 0).unwrap();
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.allocated_segments(), 0);
    assert!(empty.get(0).is_none());
    assert!(empty.get_mut(0).is_none());
    assert!(empty.ensure(0).is_err());

    let mut reqs = RequestTable::<u32>::new(&account, 130, || 5).unwrap();
    assert_eq!(reqs.len(), 130);
    assert_eq!(reqs.allocated_segments(), 1);
    assert!(reqs.get_mut(64).is_none());
    *reqs.get_mut(0).unwrap() = 99;
    assert_eq!(reqs[0], 99);
    assert_eq!(*reqs.ensure(129).unwrap(), 5);
    assert_eq!(reqs.allocated_segments(), 2);
    drop(reqs);
    assert_eq!(account.used().bytes, 0);
}

#[test]
fn request_trace_validates_bounds_labels_and_records_all_phases() {
    let account = make_account(1 << 20);

    // Invalid bounds rejected cleanly.
    let mut bad_arg = RequestTraceConfig::default();
    bad_arg.label_argument = 17;
    assert!(RequestTrace::new(&account, 8, bad_arg).is_err());

    let mut bad_max0 = RequestTraceConfig::default();
    bad_max0.max_requests = 0;
    assert!(RequestTrace::new(&account, 8, bad_max0).is_err());

    let mut bad_max65 = RequestTraceConfig::default();
    bad_max65.max_requests = 65;
    assert!(RequestTrace::new(&account, 8, bad_max65).is_err());

    // Tight quota fails and leaves account clean.
    let tiny = make_account(16);
    assert!(RequestTrace::new(&tiny, 8, RequestTraceConfig::default()).is_err());
    assert_eq!(tiny.used().bytes, 0);

    // Label extraction and full phase name coverage.
    let mut cfg = RequestTraceConfig::default();
    cfg.label_argument = 1;
    cfg.sample_stride = 1;
    cfg.max_requests = 4;
    let trace = RequestTrace::new(&account, 4, cfg).unwrap();
    assert_eq!(trace.label(&[]), None);
    assert_eq!(trace.label(&[10, 0]), None);
    assert_eq!(trace.label(&[10, -5]), None);
    assert_eq!(trace.label(&[10, 42]), Some(42));

    trace.enable();
    trace.select(42, 1, 3);
    let phases = [
        (PHASE_SEND_RETURN, "send_return"),
        (PHASE_MAILBOX_PUBLISH, "mailbox_publish"),
        (PHASE_READY_NOOP, "ready_noop"),
        (PHASE_READY_ENQUEUE, "ready_enqueue"),
        (PHASE_ENVELOPE_POP, "envelope_pop"),
        (PHASE_SLICE_BEGIN, "slice_begin"),
        (PHASE_SLICE_END, "slice_end"),
        (PHASE_REPLY_PUBLISH, "reply_publish"),
        (PHASE_OBSERVED, "observed"),
        (250, "unknown"),
    ];
    for (idx, &(code, _)) in phases.iter().enumerate() {
        trace.record(1, 3, code, Some(idx), idx as u64);
    }

    let snap = trace.snapshot();
    assert_eq!(snap.requests.len(), 1);
    let req = &snap.requests[0];
    assert_eq!(req.label, 42);
    assert_eq!(req.slot, 1);
    assert_eq!(req.generation, 3);
    assert_eq!(req.events[0].phase, "admission");
    assert_eq!(PHASE_ADMISSION, 1);
    for (idx, &(_, expected_name)) in phases.iter().enumerate() {
        let ev = &req.events[idx + 1];
        assert_eq!(ev.phase, expected_name);
        assert_eq!(ev.worker, Some(idx as u32));
        assert_eq!(ev.detail, idx as u64);
    }
    drop(trace);
    assert_eq!(account.used().bytes, 0);
}

#[test]
fn shared_deadline_timer_handles_zero_overflow_disarm_batch_and_firing() {
    let account = make_account(4 << 20);
    let timer = SharedDeadlineTimer::new(&account, 2).unwrap();

    let tok0 = PreemptionToken::default();
    let tok1 = PreemptionToken::default();
    let h0 = timer.handle(0, tok0.clone());
    let h1 = timer.handle(1, tok1.clone());

    // Overflowing deadline fails cleanly.
    assert!(h0.arm_after(Duration::MAX).is_err());

    // Zero quantum triggers preemption immediately.
    h0.arm_after(Duration::ZERO).unwrap();
    assert!(h0.preemption_triggered());
    h0.disarm();
    assert!(!h0.preemption_triggered());

    // Long deadline disarmed before expiry does not trigger.
    h0.arm_after(Duration::from_secs(30)).unwrap();
    h0.ensure_armed_for_batch(Duration::from_secs(30)).unwrap();
    h0.disarm();
    assert!(!h0.preemption_triggered());

    // Short deadline fires on worker 1 via background timer thread.
    h1.arm_after(Duration::from_millis(5)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !h1.preemption_triggered() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        h1.preemption_triggered(),
        "shared timer did not fire within 2s"
    );
    h1.disarm();
    assert!(!h1.preemption_triggered());

    drop((h0, h1, timer));
    assert_eq!(account.used().bytes, 0);
}
