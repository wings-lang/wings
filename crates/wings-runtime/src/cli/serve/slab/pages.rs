use super::*;
use std::ops::{Index, IndexMut};

const PAGE_SIZE: usize = 1024;

struct Page {
    slots: ChargedVec<Slot>,
    generation: u32,
    free: u32,
    next: u32,
    used: usize,
}

pub(super) struct Pages {
    directory: ChargedVec<Page>,
    page_limit: usize,
    available: u32,
}

impl Pages {
    pub(super) fn new(max_connections: usize) -> Self {
        Self {
            directory: ChargedVec::default(),
            page_limit: max_connections.div_ceil(PAGE_SIZE),
            available: NONE,
        }
    }

    pub(super) fn extent(&self) -> usize {
        self.directory.items.len() * PAGE_SIZE
    }

    pub(super) fn get_mut(&mut self, slot: usize) -> Option<&mut Slot> {
        self.directory
            .items
            .get_mut(slot / PAGE_SIZE)?
            .slots
            .items
            .get_mut(slot % PAGE_SIZE)
    }

    pub(super) fn allocate(&mut self, storage: &ResourceAccount) -> Option<usize> {
        if self.available == NONE {
            if self.directory.items.len() == self.page_limit {
                return None;
            }
            if self.directory.items.is_empty() {
                self.directory.grow(storage, self.page_limit).ok()?;
            }
            let page = Page {
                slots: ChargedVec::default(),
                generation: 0,
                free: NONE,
                next: NONE,
                used: 0,
            };
            self.directory.push(storage, page).ok()?;
            self.available = (self.directory.items.len() - 1) as u32;
        }
        let index = self.available as usize;
        let page = &mut self.directory.items[index];
        let offset = if page.free == NONE {
            let offset = page.slots.items.len();
            page.slots
                .push(
                    storage,
                    Slot {
                        conn: State::Vacant,
                        generation: 0,
                        bucket: 0,
                        prev: NONE,
                        next: NONE,
                    },
                )
                .ok()?;
            offset
        } else {
            let offset = page.free as usize;
            page.free = page.slots.items[offset].next;
            offset
        };
        page.used += 1;
        if page.used == PAGE_SIZE {
            self.available = page.next;
        }
        page.generation = page.generation.wrapping_add(1).max(1);
        page.slots.items[offset].generation = page.generation;
        Some(index * PAGE_SIZE + offset)
    }

    pub(super) fn release(&mut self, slot: usize) {
        let index = slot / PAGE_SIZE;
        let offset = slot % PAGE_SIZE;
        let page = &mut self.directory.items[index];
        if page.used == PAGE_SIZE {
            page.next = self.available;
            self.available = index as u32;
        }
        page.used -= 1;
        if page.used == 0 && index != 0 {
            page.slots = ChargedVec::default();
            page.free = NONE;
        } else {
            let entry = &mut page.slots.items[offset];
            entry.conn = State::Vacant;
            entry.next = page.free;
            page.free = offset as u32;
        }
    }
}

impl Index<usize> for Pages {
    type Output = Slot;

    fn index(&self, slot: usize) -> &Slot {
        &self.directory.items[slot / PAGE_SIZE].slots.items[slot % PAGE_SIZE]
    }
}

impl IndexMut<usize> for Pages {
    fn index_mut(&mut self, slot: usize) -> &mut Slot {
        self.get_mut(slot).expect("allocated connection slot")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_pages_refund_storage_without_aliasing_old_events() {
        let account = ResourceAccount::runtime(Resources {
            bytes: 1 << 20,
            ..Resources::default()
        });
        let mut pages = Pages::new(2 * PAGE_SIZE);
        for slot in 0..PAGE_SIZE {
            assert_eq!(pages.allocate(&account), Some(slot));
        }
        let baseline = account.used();
        let slot = pages.allocate(&account).unwrap();
        let previous = pages[slot].generation;
        assert_eq!(slot, PAGE_SIZE);
        assert!(account.used().bytes > baseline.bytes);
        pages.release(slot);
        assert!(pages.get_mut(slot).is_none());
        assert_eq!(account.used(), baseline);
        pages.release(7);
        assert_eq!(pages.allocate(&account), Some(7));
        assert_eq!(pages.allocate(&account), Some(slot));
        assert_ne!(pages[slot].generation, previous);
        drop(pages);
        assert_eq!(account.used(), Resources::default());
    }
}
