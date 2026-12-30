//! Bounded background HAMT node cleanup queue (`HamtReaper`).
//!
//! When an actor exits, fails, or rolls back a large HAMT construction during a
//! non-suspendable `Drop` path, synchronously walking thousands of nodes would
//! stall the scheduler worker and inflate heartbeat tail latency. Instead, the
//! destructor releases at most one `MAP_RELEASE_CHUNK` synchronously and hands
//! the remaining frontier nodes to the scheduler's bounded `HamtReaper`.
//!
//! Because every `HamtNodeHeader` retains its own `owner: ResourceAccount` and
//! `charged_bytes`, bytes are refunded strictly *after* each node is actually
//! deallocated — never upfront on handoff.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::map::MAP_RELEASE_CHUNK;
use super::map_node::HamtNodeRef;

/// Hard ceiling on queued frontier nodes held by a single `HamtReaper`.
/// When enqueueing would exceed this bound, the caller synchronously releases
/// overflow chunks until space is available so cleanup memory stays bounded.
pub(crate) const MAX_REAPER_FRONTIER_NODES: usize = 16_384;

pub(crate) struct HamtReaper {
    pending: AtomicUsize,
    frontier: Mutex<VecDeque<HamtNodeRef>>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl HamtReaper {
    pub(crate) fn new(wake: Option<Arc<dyn Fn() + Send + Sync>>) -> Arc<Self> {
        Arc::new(Self {
            pending: AtomicUsize::new(0),
            frontier: Mutex::new(VecDeque::new()),
            wake,
        })
    }

    #[inline]
    pub(crate) fn has_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire) != 0
    }

    #[inline]
    pub(crate) fn has_pending_seqcst(&self) -> bool {
        self.pending.load(Ordering::SeqCst) != 0
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn pending_nodes(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }

    /// Enqueues remaining HAMT frontier nodes into the bounded cleanup queue.
    /// If the queue would exceed `MAX_REAPER_FRONTIER_NODES`, the caller
    /// releases excess nodes locally in chunks to maintain the queue bound.
    pub(crate) fn enqueue_frontier(&self, mut nodes: Vec<HamtNodeRef>) {
        if nodes.is_empty() {
            return;
        }
        let mut overflow = Vec::new();
        {
            let mut queue = self
                .frontier
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let room = MAX_REAPER_FRONTIER_NODES.saturating_sub(queue.len());
            if nodes.len() <= room {
                let added = nodes.len();
                queue.extend(nodes.drain(..));
                self.pending.fetch_add(added, Ordering::Release);
            } else {
                let keep = room;
                if keep > 0 {
                    queue.extend(nodes.drain(..keep));
                    self.pending.fetch_add(keep, Ordering::Release);
                }
                overflow = nodes;
            }
        }
        if let Some(wake) = &self.wake
            && self.has_pending()
        {
            wake();
        }
        // Bounded backpressure fallback: release only the overflow that did not
        // fit in the queue, directly freeing and refunding each node's owner.
        if !overflow.is_empty() {
            release_frontier_sync(overflow);
        }
    }

    /// Releases at most `limit` HAMT nodes from the bounded queue, refunding
    /// each physically freed node's byte charge to its owning account.
    /// Returns the number of nodes popped and processed in this chunk.
    pub(crate) fn drain_chunk(&self, limit: usize) -> usize {
        if limit == 0 || !self.has_pending() {
            return 0;
        }
        let mut batch = [const { None }; MAP_RELEASE_CHUNK];
        let cap = limit.min(MAP_RELEASE_CHUNK);
        let mut taken = 0usize;
        {
            let mut queue = self
                .frontier
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while taken < cap {
                let Some(node) = queue.pop_front() else {
                    break;
                };
                batch[taken] = Some(node);
                taken += 1;
            }
            if taken > 0 {
                self.pending.fetch_sub(taken, Ordering::Release);
            }
        }
        if taken == 0 {
            return 0;
        }
        let mut children: Vec<HamtNodeRef> = Vec::new();
        for slot in &mut batch[..taken] {
            let Some(node) = slot.take() else { continue };
            let _ = node.try_release_one_refunding(None, &mut |child| {
                children.push(child);
            });
        }
        if !children.is_empty() {
            self.enqueue_frontier(children);
        }
        taken
    }

    /// Synchronously drains every queued node (used during scheduler shutdown).
    pub(crate) fn drain_all(&self) {
        loop {
            let mut batch = Vec::new();
            {
                let mut queue = self
                    .frontier
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if queue.is_empty() {
                    self.pending.store(0, Ordering::Release);
                    break;
                }
                let drained = queue.len();
                batch.extend(queue.drain(..));
                self.pending.fetch_sub(drained, Ordering::Release);
            }
            release_frontier_sync(batch);
        }
    }
}

/// Synchronously releases an entire frontier without recursing on the call stack.
/// Each node whose refcount reaches zero is deallocated and refunds its owner.
pub(crate) fn release_frontier_sync(mut stack: Vec<HamtNodeRef>) {
    while let Some(node) = stack.pop() {
        let _ = node.try_release_one_refunding(None, &mut |child| {
            stack.push(child);
        });
    }
}

thread_local! {
    static ACTIVE_REAPER: RefCell<Option<Arc<HamtReaper>>> = const { RefCell::new(None) };
}

/// RAII guard binding `reaper` to the current thread so non-suspendable `Drop`
/// paths offload large HAMT cleanup to the scheduler's bounded queue.
pub(crate) struct ReaperScope {
    previous: Option<Arc<HamtReaper>>,
}

impl ReaperScope {
    pub(crate) fn enter(reaper: &Arc<HamtReaper>) -> Self {
        let previous = ACTIVE_REAPER
            .try_with(|cell| cell.borrow_mut().replace(Arc::clone(reaper)))
            .ok()
            .flatten();
        Self { previous }
    }
}

impl Drop for ReaperScope {
    fn drop(&mut self) {
        let _ = ACTIVE_REAPER.try_with(|cell| {
            *cell.borrow_mut() = self.previous.take();
        });
    }
}

/// Enqueues `nodes` onto the thread's active `HamtReaper` if one is bound;
/// otherwise returns `Err(nodes)` so standalone callers can release them inline.
pub(crate) fn try_enqueue_active_reaper(nodes: Vec<HamtNodeRef>) -> Result<(), Vec<HamtNodeRef>> {
    if nodes.is_empty() {
        return Ok(());
    }
    let reaper = ACTIVE_REAPER
        .try_with(|cell| cell.borrow().clone())
        .ok()
        .flatten();
    match reaper {
        Some(reaper) => {
            reaper.enqueue_frontier(nodes);
            Ok(())
        }
        None => Err(nodes),
    }
}
