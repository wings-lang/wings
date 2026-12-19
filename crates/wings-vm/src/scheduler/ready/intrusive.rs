use super::*;

/// Zero-allocation intrusive singly-linked FIFO queue of ready actors,
/// linked through `SharedMailboxInner::next_ready`.
pub(super) struct IntrusiveReadyQueue {
    head: *mut SharedMailboxInner,
    tail: *mut SharedMailboxInner,
    len: usize,
}

impl IntrusiveReadyQueue {
    pub(super) const fn new() -> Self {
        Self {
            head: std::ptr::null_mut(),
            tail: std::ptr::null_mut(),
            len: 0,
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(super) fn push_back(&mut self, mailbox: SharedMailbox) {
        let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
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

    #[inline]
    pub(super) fn push_front(&mut self, mailbox: SharedMailbox) {
        let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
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
    pub(super) fn pop_front(&mut self) -> Option<SharedMailbox> {
        let raw = self.head;
        if raw.is_null() {
            return None;
        }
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
            inner: unsafe { Arc::from_raw(raw) },
        })
    }

    pub(super) fn remove_slot(&mut self, slot: usize) -> Option<SharedMailbox> {
        let mut prev: *mut SharedMailboxInner = std::ptr::null_mut();
        let mut cur = self.head;
        while !cur.is_null() {
            let next = unsafe { (*cur).next_ready.load(Ordering::Relaxed) };
            if unsafe { (*cur).slot as usize == slot } {
                if prev.is_null() {
                    self.head = next;
                } else {
                    unsafe { (*prev).next_ready.store(next, Ordering::Relaxed) };
                }
                if cur == self.tail {
                    self.tail = prev;
                }
                unsafe {
                    (*cur)
                        .next_ready
                        .store(std::ptr::null_mut(), Ordering::Relaxed);
                }
                self.len -= 1;
                return Some(SharedMailbox {
                    inner: unsafe { Arc::from_raw(cur) },
                });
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
