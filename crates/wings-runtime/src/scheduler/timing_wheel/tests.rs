use super::super::*;
use super::TimerHub;
use crate::ingress_requests::ReplyTable;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct TimerFixture {
    runtime: ResourceAccount,
    tenant: ResourceAccount,
    account: ResourceAccount,
    replies: Arc<ReplyTable>,
    base: Instant,
}

impl TimerFixture {
    fn new() -> Self {
        let limits = Resources {
            bytes: 8 << 20,
            processes: 8,
            messages: 128,
            requests: 16,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let account = tenant.process_accounted(limits).unwrap();
        let replies = ReplyTable::new(&tenant, 4).unwrap();
        Self {
            runtime,
            tenant,
            account,
            replies,
            base: Instant::now(),
        }
    }

    fn parts(&self) -> (Envelope, Reservation) {
        let charge_bytes = self
            .account
            .reserve_envelope_raw(std::mem::size_of::<Envelope>() as u64)
            .unwrap();
        let envelope = Envelope::from_parts(
            0,
            true,
            &[7],
            32,
            None,
            Reply::NONE,
            EnvelopeAccounting::message(charge_bytes),
        )
        .unwrap();
        let node_charge = self
            .account
            .reserve(Resources {
                bytes: 64,
                ..Resources::default()
            })
            .unwrap();
        (envelope, node_charge)
    }

    fn entry(&self, target: SchedulerPid, deadline: Instant, seq: u64) -> TimerEntry {
        let (envelope, node_charge) = self.parts();
        TimerEntry(ScheduledTimer {
            owner: target,
            target,
            deadline,
            seq,
            envelope: Some(envelope),
            account: self.account.clone(),
            replies: self.replies.clone(),
            _node_charge: node_charge,
            retries: 0,
        })
    }

    fn admit(&self, hub: &TimerHub, target: SchedulerPid, deadline: Instant) {
        assert!(hub.try_reserve_slot(64));
        let (envelope, node_charge) = self.parts();
        hub.push_admitted(AdmittedTimer {
            owner: target,
            target,
            deadline,
            envelope,
            account: self.account.clone(),
            replies: self.replies.clone(),
            node_charge,
        });
    }

    fn teardown(self) {
        let TimerFixture {
            runtime,
            tenant,
            account,
            replies,
            ..
        } = self;
        drop((tenant, account, replies));
        assert_eq!(runtime.used(), Resources::default());
    }
}

fn pid(slot: u32) -> SchedulerPid {
    SchedulerPid {
        scheduler: 1,
        slot,
        generation: 1,
    }
}

#[test]
fn timer_hub_tracks_reservation_earliest_deadline_and_pop_due() {
    let fixture = TimerFixture::new();
    let hub = TimerHub::new(2).unwrap();
    assert!(hub.is_empty());
    assert_eq!(hub.pending_count(), 0);
    assert!(hub.next_deadline().is_none());

    assert!(hub.try_reserve_slot(1));
    assert!(!hub.try_reserve_slot(1));
    hub.release_slot();
    assert_eq!(hub.pending_count(), 0);
    let target = pid(0);
    let deadline = fixture.base + Duration::from_millis(50);
    fixture.admit(&hub, target, deadline);
    assert_eq!(hub.pending_count(), 1);
    assert!(!hub.is_empty());
    assert_eq!(hub.next_deadline(), Some(deadline));

    let mut out = Vec::new();
    hub.pop_due_into(deadline, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0.target, target);
    assert_eq!(out[0].0.deadline, deadline);
    assert_eq!(hub.pending_count(), 1);
    assert!(hub.next_deadline().is_none());
    drop(out);

    hub.release_slot();
    assert_eq!(hub.pending_count(), 0);
    assert!(hub.is_empty());

    let mut empty = Vec::new();
    hub.pop_due_into(deadline, &mut empty);
    assert!(empty.is_empty());
    drop(hub);
    fixture.teardown();
}

#[test]
fn timer_hub_requeue_deferred_backs_off_exponentially_and_reinserts() {
    let fixture = TimerFixture::new();
    let hub = TimerHub::new(1).unwrap();
    let target = pid(0);
    let deadline = fixture.base + Duration::from_millis(1);
    fixture.admit(&hub, target, deadline);

    let now = deadline + Duration::from_millis(10);
    let mut out = Vec::new();
    hub.pop_due_into(now, &mut out);
    assert_eq!(out.len(), 1);

    hub.requeue_deferred(out, now);
    assert_eq!(hub.pending_count(), 1);
    let expected = now + Duration::from_millis(2);
    assert_eq!(hub.next_deadline(), Some(expected));

    let mut early = Vec::new();
    hub.pop_due_into(now + Duration::from_millis(1), &mut early);
    assert!(early.is_empty());

    let mut due = Vec::new();
    hub.pop_due_into(expected, &mut due);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].0.retries, 1);
    assert_eq!(due[0].0.deadline, expected);

    due[0].0.retries = 7;
    let now2 = expected + Duration::from_millis(5);
    hub.requeue_deferred(due, now2);
    assert_eq!(hub.next_deadline(), Some(now2 + Duration::from_millis(128)));
    drop(hub);
    fixture.teardown();
}

#[test]
fn timer_hub_drain_for_target_and_clear_all_account_for_removed_entries() {
    let fixture = TimerFixture::new();
    let hub = TimerHub::new(2).unwrap();
    let a = pid(0);
    let b = pid(1);
    let c = pid(2);
    let other = pid(4);
    fixture.admit(&hub, a, fixture.base + Duration::from_millis(10));
    fixture.admit(&hub, b, fixture.base + Duration::from_millis(20));
    fixture.admit(&hub, c, fixture.base + Duration::from_millis(30));
    assert_eq!(hub.pending_count(), 3);

    let mut out = Vec::new();
    hub.drain_for_target(a, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0.target, a);
    assert_eq!(hub.pending_count(), 2);
    drop(out);

    let mut out = Vec::new();
    hub.drain_for_target(other, &mut out);
    assert!(out.is_empty());
    assert_eq!(hub.pending_count(), 2);

    let mut out = Vec::new();
    hub.drain_for_target(c, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(hub.pending_count(), 1);
    drop(out);

    let mut out = Vec::new();
    hub.drain_for_target(b, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(hub.pending_count(), 0);
    assert!(hub.is_empty());
    drop(out);

    fixture.admit(&hub, a, fixture.base + Duration::from_millis(40));
    assert_eq!(hub.pending_count(), 1);
    let cleared = hub.clear_all();
    assert_eq!(cleared.len(), 1);
    assert_eq!(hub.pending_count(), 0);
    assert!(hub.is_empty());
    drop(cleared);
    assert!(hub.clear_all().is_empty());

    let mut out = Vec::new();
    hub.drain_for_target(a, &mut out);
    assert!(out.is_empty());
    drop(hub);
    fixture.teardown();
}

#[test]
fn timer_entry_ordering_is_deadline_then_sequence() {
    let fixture = TimerFixture::new();
    let target = pid(0);
    let base = fixture.base;
    let early = fixture.entry(target, base + Duration::from_millis(1), 5);
    let late = fixture.entry(target, base + Duration::from_millis(2), 1);
    let same = fixture.entry(target, base + Duration::from_millis(1), 5);
    let same_deadline_earlier_seq = fixture.entry(target, base + Duration::from_millis(1), 4);

    assert!(early == same);
    assert!(early != late);
    assert_eq!(early.partial_cmp(&same), Some(std::cmp::Ordering::Equal));
    assert_eq!(early.partial_cmp(&late), Some(std::cmp::Ordering::Greater));
    assert_eq!(early.cmp(&late), std::cmp::Ordering::Greater);
    assert_eq!(
        early.cmp(&same_deadline_earlier_seq),
        std::cmp::Ordering::Less
    );
    assert_eq!(
        same_deadline_earlier_seq.cmp(&early),
        std::cmp::Ordering::Greater
    );
    drop((early, late, same, same_deadline_earlier_seq));
    fixture.teardown();
}
