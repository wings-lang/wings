use super::*;

/// Zero-allocation intrusive singly-linked FIFO queue of ready actors,
/// linked through `SharedMailboxInner::next_ready`.
pub(in crate::scheduler) struct IntrusiveReadyQueue {
    head: *mut SharedMailboxInner,
    tail: *mut SharedMailboxInner,
    len: usize,
}

impl IntrusiveReadyQueue {
    pub(in crate::scheduler) const fn new() -> Self {
        Self {
            head: std::ptr::null_mut(),
            tail: std::ptr::null_mut(),
            len: 0,
        }
    }

    #[inline]
    pub(in crate::scheduler) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(in crate::scheduler) fn push_back(&mut self, mailbox: SharedMailbox) {
        let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
        // SAFETY: `raw` is a valid owned `Arc` pointer not in any ready queue, and `self.tail`
        // (when non-null) points to a live node owned by this queue under its lock.
        unsafe {
            debug_assert!((*raw).next_ready.load(Ordering::Relaxed).is_null());
            (*raw)
                .next_ready
                .store(std::ptr::null_mut(), Ordering::Relaxed);
            if self.tail.is_null() {
                self.head = raw;
            } else {
                (*self.tail).next_ready.store(raw, Ordering::Relaxed);
            }
        }
        self.tail = raw;
        self.len += 1;
    }

    #[cfg(test)]
    #[inline]
    pub(in crate::scheduler) fn push_front(&mut self, mailbox: SharedMailbox) {
        let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
        // SAFETY: `raw` is a valid owned `Arc` pointer not yet linked in any ready queue.
        unsafe {
            debug_assert!((*raw).next_ready.load(Ordering::Relaxed).is_null());
            (*raw).next_ready.store(self.head, Ordering::Relaxed);
        }
        self.head = raw;
        if self.tail.is_null() {
            self.tail = raw;
        }
        self.len += 1;
    }

    #[inline]
    pub(in crate::scheduler) fn pop_front(&mut self) -> Option<SharedMailbox> {
        let raw = self.head;
        if raw.is_null() {
            return None;
        }
        // SAFETY: `raw` is non-null and owned by this queue via `Arc::into_raw` until unlinked below.
        let next = unsafe {
            (*raw)
                .next_ready
                .swap(std::ptr::null_mut(), Ordering::Relaxed)
        };
        self.head = next;
        if next.is_null() {
            self.tail = std::ptr::null_mut();
        }
        self.len -= 1;
        Some(SharedMailbox {
            // SAFETY: Transfers back the single strong `Arc` count stored when `raw` was pushed.
            inner: unsafe { Arc::from_raw(raw) },
        })
    }

    pub(in crate::scheduler) fn remove_mailbox(
        &mut self,
        target: *const SharedMailboxInner,
    ) -> Option<SharedMailbox> {
        let mut prev: *mut SharedMailboxInner = std::ptr::null_mut();
        let mut cur = self.head;
        while !cur.is_null() {
            // SAFETY: Every node reachable from `self.head` is owned by this queue via `Arc::into_raw`.
            let next = unsafe { (*cur).next_ready.load(Ordering::Relaxed) };
            if std::ptr::eq(cur, target) {
                if prev.is_null() {
                    self.head = next;
                } else {
                    // SAFETY: `prev` is the predecessor node owned by this queue.
                    unsafe { (*prev).next_ready.store(next, Ordering::Relaxed) };
                }
                if cur == self.tail {
                    self.tail = prev;
                }
                self.len -= 1;
                // SAFETY: `cur` is now unlinked; clear its intrusive link and reclaim its owned `Arc`.
                let inner = unsafe {
                    (*cur)
                        .next_ready
                        .store(std::ptr::null_mut(), Ordering::Relaxed);
                    Arc::from_raw(cur)
                };
                return Some(SharedMailbox { inner });
            }
            prev = cur;
            cur = next;
        }
        None
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn remove_slot(&mut self, slot: usize) -> Option<SharedMailbox> {
        let mut prev: *mut SharedMailboxInner = std::ptr::null_mut();
        let mut cur = self.head;
        while !cur.is_null() {
            // SAFETY: Every node reachable from `self.head` is owned by this queue via `Arc::into_raw`.
            let (next, cur_slot) = unsafe {
                (
                    (*cur).next_ready.load(Ordering::Relaxed),
                    (*cur).slot as usize,
                )
            };
            if cur_slot == slot {
                if prev.is_null() {
                    self.head = next;
                } else {
                    // SAFETY: `prev` is the predecessor node owned by this queue.
                    unsafe { (*prev).next_ready.store(next, Ordering::Relaxed) };
                }
                if cur == self.tail {
                    self.tail = prev;
                }
                self.len -= 1;
                // SAFETY: `cur` is now unlinked; clear its intrusive link and reclaim its owned `Arc`.
                let inner = unsafe {
                    (*cur)
                        .next_ready
                        .store(std::ptr::null_mut(), Ordering::Relaxed);
                    Arc::from_raw(cur)
                };
                return Some(SharedMailbox { inner });
            }
            prev = cur;
            cur = next;
        }
        None
    }
}

impl Drop for IntrusiveReadyQueue {
    fn drop(&mut self) {
        while self.pop_front().is_some() {}
    }
}
