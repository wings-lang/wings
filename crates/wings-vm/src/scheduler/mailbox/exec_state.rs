use super::*;
use crate::aot_heap::AotHeap;

pub(in crate::scheduler) const NO_WORKER: u8 = u8::MAX;

const EXEC_FLAG_HAS_IMAGE: u8 = 1 << 0;
const EXEC_FLAG_IMAGE_FAILED: u8 = 1 << 1;
const EXEC_FLAG_HAS_COMMITTED_STATE: u8 = 1 << 2;
const EXEC_FLAG_QUEUED: u8 = 1 << 3;
const EXEC_FLAG_RETIRED: u8 = 1 << 4;

/// Compact per-actor execution state (32 B).
///
/// `module` and `account` live on `SharedMailboxInner`, so this struct only
/// stores the per-actor dynamic state (`state`, optional `heap`) and rebuilds
/// `DetachedProcess` on claim without duplicating `Arc` clones while idle.
pub(in crate::scheduler) struct ActorExecState {
    pub(in crate::scheduler) heap: Option<Box<AotHeap>>,
    pub(in crate::scheduler) state: i64,
    pub(in crate::scheduler) execution: Option<Box<ExecutionSnapshot>>,
    pub(in crate::scheduler) migrations: u32,
    // `u8` with `NO_WORKER` for `None`: a scheduler runs at most 16 workers.
    pub(in crate::scheduler) owner: u8,
    pub(in crate::scheduler) last_worker: u8,
    flags: u8,
}

const _: () = assert!(std::mem::size_of::<ActorExecState>() == 32);

impl ActorExecState {
    pub(in crate::scheduler) fn new(image: DetachedProcess, committed_state: Option<i64>) -> Self {
        let (state, failed, heap, has_image) = match image.into_parts() {
            Some((state, failed, heap)) => (state, failed, heap, true),
            None => (0, false, None, false),
        };
        let mut flags = 0u8;
        if has_image {
            flags |= EXEC_FLAG_HAS_IMAGE;
        }
        if failed {
            flags |= EXEC_FLAG_IMAGE_FAILED;
        }
        let stored_state = if let Some(committed) = committed_state {
            flags |= EXEC_FLAG_HAS_COMMITTED_STATE;
            committed
        } else {
            state
        };
        Self {
            heap,
            state: stored_state,
            execution: None,
            migrations: 0,
            owner: NO_WORKER,
            last_worker: NO_WORKER,
            flags,
        }
    }

    #[inline]
    pub(in crate::scheduler) fn owner(&self) -> Option<usize> {
        (self.owner != NO_WORKER).then(|| usize::from(self.owner))
    }

    #[inline]
    pub(in crate::scheduler) fn set_owner(&mut self, worker: Option<usize>) {
        debug_assert!(worker.is_none_or(|w| w < usize::from(NO_WORKER)));
        self.owner = worker.map_or(NO_WORKER, |w| w as u8);
    }

    #[inline]
    pub(in crate::scheduler) fn last_worker(&self) -> Option<usize> {
        (self.last_worker != NO_WORKER).then(|| usize::from(self.last_worker))
    }

    #[inline]
    pub(in crate::scheduler) fn set_last_worker(&mut self, worker: Option<usize>) {
        debug_assert!(worker.is_none_or(|w| w < usize::from(NO_WORKER)));
        self.last_worker = worker.map_or(NO_WORKER, |w| w as u8);
    }

    #[inline]
    pub(in crate::scheduler) fn queued(&self) -> bool {
        (self.flags & EXEC_FLAG_QUEUED) != 0
    }

    #[inline]
    pub(in crate::scheduler) fn set_queued(&mut self, queued: bool) {
        if queued {
            self.flags |= EXEC_FLAG_QUEUED;
        } else {
            self.flags &= !EXEC_FLAG_QUEUED;
        }
    }

    #[inline]
    pub(in crate::scheduler) fn retired(&self) -> bool {
        (self.flags & EXEC_FLAG_RETIRED) != 0
    }

    #[inline]
    pub(in crate::scheduler) fn set_retired(&mut self, retired: bool) {
        if retired {
            self.flags |= EXEC_FLAG_RETIRED;
        } else {
            self.flags &= !EXEC_FLAG_RETIRED;
        }
    }

    #[inline]
    pub(in crate::scheduler) fn committed_state(&self) -> Option<i64> {
        ((self.flags & EXEC_FLAG_HAS_COMMITTED_STATE) != 0).then_some(self.state)
    }

    #[inline]
    pub(in crate::scheduler) fn set_committed_state(&mut self, committed: Option<i64>) {
        if let Some(value) = committed {
            self.state = value;
            self.flags |= EXEC_FLAG_HAS_COMMITTED_STATE;
        } else {
            self.flags &= !EXEC_FLAG_HAS_COMMITTED_STATE;
        }
    }

    #[inline]
    pub(in crate::scheduler) fn record_migration(&mut self) {
        self.migrations = self.migrations.saturating_add(1);
    }

    #[inline]
    pub(in crate::scheduler) fn take_image(
        &mut self,
        module: &ScalarModule,
        account: &ResourceAccount,
    ) -> Option<DetachedProcess> {
        if (self.flags & EXEC_FLAG_HAS_IMAGE) == 0 {
            return None;
        }
        self.flags &= !EXEC_FLAG_HAS_IMAGE;
        let failed = (self.flags & EXEC_FLAG_IMAGE_FAILED) != 0;
        let heap = self.heap.take();
        Some(DetachedProcess::from_parts(
            module.clone(),
            account.clone(),
            self.state,
            failed,
            heap,
        ))
    }

    #[inline]
    pub(in crate::scheduler) fn put_image(&mut self, image: DetachedProcess) {
        if let Some((state, failed, heap)) = image.into_parts() {
            self.state = state;
            self.heap = heap;
            self.flags |= EXEC_FLAG_HAS_IMAGE;
            if failed {
                self.flags |= EXEC_FLAG_IMAGE_FAILED;
            } else {
                self.flags &= !EXEC_FLAG_IMAGE_FAILED;
            }
        } else {
            self.heap = None;
            self.flags &= !(EXEC_FLAG_HAS_IMAGE | EXEC_FLAG_IMAGE_FAILED);
        }
    }

    #[inline]
    pub(in crate::scheduler) fn set_image(&mut self, image: Option<DetachedProcess>) {
        match image {
            Some(image) => self.put_image(image),
            None => {
                self.heap = None;
                self.flags &= !(EXEC_FLAG_HAS_IMAGE | EXEC_FLAG_IMAGE_FAILED);
            }
        }
    }

    #[inline]
    pub(in crate::scheduler) fn drop_image_heap(&mut self) -> Option<Box<AotHeap>> {
        self.flags &= !(EXEC_FLAG_HAS_IMAGE | EXEC_FLAG_IMAGE_FAILED);
        self.heap.take()
    }

    #[inline]
    pub(in crate::scheduler) fn set_execution(&mut self, snapshot: Option<ExecutionSnapshot>) {
        match (&mut self.execution, snapshot) {
            (Some(boxed), Some(snap)) => **boxed = snap,
            (slot, Some(snap)) => *slot = Some(Box::new(snap)),
            (slot, None) => *slot = None,
        }
    }

    #[inline]
    pub(in crate::scheduler) fn execution_snapshot(&self) -> Option<ExecutionSnapshot> {
        self.execution.as_deref().copied()
    }
}

pub(in crate::scheduler) struct ActorExecGuard<'mailbox> {
    pub(in crate::scheduler) inner: &'mailbox SharedMailboxInner,
}

impl std::ops::Deref for ActorExecGuard<'_> {
    type Target = ActorExecState;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.inner.exec.get() }
    }
}

impl std::ops::DerefMut for ActorExecGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.inner.exec.get() }
    }
}

impl Drop for ActorExecGuard<'_> {
    fn drop(&mut self) {
        self.inner.exec_locked.store(false, Ordering::Release);
    }
}
