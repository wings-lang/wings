use super::*;

pub(super) struct RetiredActor {
    pub(super) actor: Actor,
    pub(super) _meta: Option<ActorMeta>,
    pub(super) timers: Vec<TimerEntry>,
    pub(super) monitors: Option<Box<MonitorEntry>>,
    pub(super) sup_cleanup: sup_tree::SupervisorCleanup,
}

#[cfg(test)]
pub(super) struct RetiredActorHandle {
    actor: Actor,
    _meta: Option<ActorMeta>,
}

#[cfg(test)]
impl std::ops::Deref for RetiredActorHandle {
    type Target = Actor;
    fn deref(&self) -> &Actor {
        &self.actor
    }
}

#[cfg(test)]
impl RetiredActorHandle {
    pub(super) fn into_actor(self) -> Actor {
        self.actor
    }
}

#[cfg(test)]
impl RetiredActor {
    pub(super) fn into_handle(mut self) -> RetiredActorHandle {
        clear_timers(&mut self.timers);
        clear_monitors(&mut self.monitors);
        RetiredActorHandle {
            actor: self.actor,
            _meta: self._meta,
        }
    }
}

pub(super) fn clear_timers(timers: &mut Vec<TimerEntry>) {
    timers.clear();
}

impl Shared {
    /// Performs the shared post-retire cleanup sequence for a retired actor:
    /// mailbox retirement, timer/monitor teardown, deferred-reply failure, and
    /// actor drop, returning any deferred supervisor cleanup.
    pub(super) fn cleanup_retired_actor(
        &self,
        pid: SchedulerPid,
        mut retired: RetiredActor,
    ) -> sup_tree::SupervisorCleanup {
        let _reaper = crate::heap::ReaperScope::enter(&self.hamt_reaper);
        let had_timers = retired
            .actor
            .mailbox
            .inner
            .has_scheduled_timer
            .load(Ordering::Acquire);
        retired.actor.mailbox.retire_clear();
        if had_timers {
            self.timers.drain_for_target(pid, &mut retired.timers);
            if !retired.timers.is_empty() {
                self.publish_next_deadline();
            }
        }
        clear_timers(&mut retired.timers);
        clear_monitors(&mut retired.monitors);
        self.fail_deferred_for_owner(pid, &retired.actor.mailbox);
        let sup_cleanup = retired.sup_cleanup;
        drop(retired.actor);
        sup_cleanup
    }
}

pub(super) struct Slot {
    pub(super) generation: u32,
    pub(super) creating: bool,
    pub(super) actor: Option<Actor>,
}

/// Optional rare metadata attached to an actor (`capability_grant`, supervisor
/// `termination` publisher), stored in a sparse `State::actor_meta` map keyed
/// by slot index so idle actors without grants or supervision pay zero bytes.
pub(super) struct ActorMeta {
    pub(super) capability_grant: Option<Arc<crate::CapabilityGrant>>,
    pub(super) termination: Option<supervisor::ExitPublisher>,
}

/// Non-`Clone` wrapper around `ManuallyDrop<SharedMailbox>` so `actor.mailbox.clone()`
/// always derefs to `SharedMailbox::clone` (never cloning a `ManuallyDrop`) while
/// letting `Actor::drop` release the `SharedMailbox` before refunding actor quota.
pub(super) struct ActorMailbox(std::mem::ManuallyDrop<SharedMailbox>);

impl ActorMailbox {
    #[inline]
    pub(super) fn new(mailbox: SharedMailbox) -> Self {
        Self(std::mem::ManuallyDrop::new(mailbox))
    }
}

impl std::ops::Deref for ActorMailbox {
    type Target = SharedMailbox;

    #[inline]
    fn deref(&self) -> &SharedMailbox {
        &self.0
    }
}

pub(super) struct Actor {
    pub(super) mailbox: ActorMailbox,
}

const _: () = assert!(std::mem::size_of::<Actor>() <= 8);
const _: () = assert!(std::mem::size_of::<Slot>() <= 16);

impl Actor {
    #[inline]
    pub(super) fn module(&self) -> &ScalarModule {
        &self.mailbox.inner.module
    }

    #[inline]
    pub(super) fn account(&self) -> &ResourceAccount {
        &self.mailbox.inner.account
    }

    #[inline]
    pub(super) fn capability(&self) -> i64 {
        self.mailbox.inner.capability()
    }
}

impl Drop for Actor {
    fn drop(&mut self) {
        // Retire mailbox/heap and drop the `SharedMailbox` (releasing
        // `exec`/`cancellation` reservations) BEFORE refunding the actor's
        // process charge.
        self.mailbox.retire_clear();
        debug_assert!(
            self.mailbox.is_retired(),
            "actor_slot::Actor::drop: mailbox must be retired before refunding actor quota"
        );
        let charge_bytes = u64::from(self.mailbox.inner.actor_charge_bytes);
        let account = self.mailbox.inner.account.clone();
        // SAFETY: `Actor::drop` runs once and `self.mailbox.0` is never read again after this drop.
        unsafe { std::mem::ManuallyDrop::drop(&mut self.mailbox.0) };
        account.refund_actor(charge_bytes);
        debug_assert_eq!(
            account.used().processes,
            0,
            "actor_slot::Actor::drop: process slot charge must return to zero after refund_actor"
        );
    }
}
