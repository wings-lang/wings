use super::poller::{MAX_BATCH_EVENTS, ReactorPoller, TOKEN_SIGNAL_WAKE};
use super::reactor::ReactorConn;
use super::*;

const SLOT_BITS: u32 = ConnectionLimits::MAX.trailing_zeros();
const NONE: u32 = u32::MAX;
const TICK: Duration = Duration::from_millis(250);
const BUCKETS: usize = 128;
const _: () = assert!(ConnectionLimits::MAX.is_power_of_two() && SLOT_BITS + 32 < usize::BITS);
const _: () = assert!(SOCKET_IO_TIMEOUT.as_millis() < TICK.as_millis() * BUCKETS as u128);

fn token(slot: usize, generation: u32) -> usize {
    ((generation as usize) << SLOT_BITS) | slot
}

pub(super) struct ChargedVec<T> {
    pub(super) items: Vec<T>,
    charge: Option<wings_vm::Reservation>,
}

impl<T> Default for ChargedVec<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            charge: None,
        }
    }
}

impl<T> ChargedVec<T> {
    pub(super) fn push(&mut self, account: &ResourceAccount, item: T) -> Result<(), T> {
        if self.items.len() == self.items.capacity() && self.grow(account).is_err() {
            return Err(item);
        }
        self.items.push(item);
        Ok(())
    }

    #[cold]
    fn grow(&mut self, account: &ResourceAccount) -> Result<(), String> {
        let capacity = (self.items.len() * 2).max(16);
        let mut charge = account.reserve(Resources {
            bytes: (size_of::<T>() * capacity) as u64,
            ..Resources::default()
        })?;
        let mut next = Vec::new();
        next.try_reserve_exact(capacity)
            .map_err(|err| err.to_string())?;
        charge.resize_bytes((size_of::<T>() * next.capacity()) as u64)?;
        next.append(&mut self.items);
        self.items = next;
        self.charge = Some(charge);
        Ok(())
    }
}

struct Slot {
    conn: Option<Box<ReactorConn>>,
    generation: u32,
    bucket: u32,
    prev: u32,
    next: u32,
}

pub(super) struct ConnSlab {
    slots: ChargedVec<Slot>,
    free: u32,
    active: usize,
    storage: ResourceAccount,
    idle_timeout: Duration,
    heads: [u32; BUCKETS],
    cursor: usize,
    next_tick: Instant,
}

impl ConnSlab {
    pub(super) fn new(storage: &ResourceAccount, idle_timeout: Duration) -> Self {
        Self {
            slots: ChargedVec::default(),
            free: NONE,
            active: 0,
            storage: storage.clone(),
            idle_timeout,
            heads: [NONE; BUCKETS],
            cursor: 0,
            next_tick: Instant::now() + TICK,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.active == 0
    }

    pub(super) fn len(&self) -> usize {
        self.slots.items.len()
    }

    pub(super) fn register(
        &mut self,
        mut conn: Box<ReactorConn>,
        poller: &mut ReactorPoller,
        protocol: ServeProtocol,
    ) {
        let slot = if self.free != NONE {
            let slot = self.free as usize;
            self.free = self.slots.items[slot].next;
            slot
        } else {
            let slot = self.len();
            let entry = Slot {
                conn: None,
                generation: 1,
                bucket: 0,
                prev: NONE,
                next: NONE,
            };
            if slot >= ConnectionLimits::MAX || self.slots.push(&self.storage, entry).is_err() {
                protocol.write_rejection(&mut conn.stream, b"{\"error\":\"resource_exhausted\"}\n");
                return;
            }
            slot
        };
        let entry = &mut self.slots.items[slot];
        poller.register_conn(conn.raw_fd(), token(slot, entry.generation));
        let deadline = conn.last_activity + self.idle_timeout.min(SOCKET_IO_TIMEOUT);
        entry.conn = Some(conn);
        self.active += 1;
        self.schedule(slot, deadline);
    }

    #[inline]
    pub(super) fn get_mut(&mut self, slot: usize) -> Option<&mut ReactorConn> {
        self.slots.items.get_mut(slot)?.conn.as_deref_mut()
    }

    #[inline]
    pub(super) fn get_mut_by_token(&mut self, event: usize) -> Option<(usize, &mut ReactorConn)> {
        let slot = event & (ConnectionLimits::MAX - 1);
        let entry = self.slots.items.get_mut(slot)?;
        if event >= TOKEN_SIGNAL_WAKE || event != token(slot, entry.generation) {
            return None;
        }
        Some((slot, entry.conn.as_deref_mut()?))
    }

    pub(super) fn close_slot(&mut self, slot: usize, poller: &mut ReactorPoller) {
        let Some(conn) = self.slots.items[slot].conn.take() else {
            return;
        };
        poller.remove_conn(conn.raw_fd());
        self.unlink(slot);
        let entry = &mut self.slots.items[slot];
        entry.generation = entry.generation.wrapping_add(1).max(1);
        entry.next = self.free;
        self.free = slot as u32;
        self.active -= 1;
    }

    fn schedule(&mut self, slot: usize, deadline: Instant) {
        let ticks = deadline
            .saturating_duration_since(self.next_tick)
            .as_nanos()
            .div_ceil(TICK.as_nanos());
        let bucket = (self.cursor + ticks.min((BUCKETS - 1) as u128) as usize) % BUCKETS;
        let next = self.heads[bucket];
        if next != NONE {
            self.slots.items[next as usize].prev = slot as u32;
        }
        let entry = &mut self.slots.items[slot];
        entry.prev = NONE;
        entry.next = next;
        entry.bucket = bucket as u32;
        self.heads[bucket] = slot as u32;
    }

    fn unlink(&mut self, slot: usize) {
        let Slot {
            prev, next, bucket, ..
        } = self.slots.items[slot];
        if prev == NONE {
            self.heads[bucket as usize] = next;
        } else {
            self.slots.items[prev as usize].next = next;
        }
        if next != NONE {
            self.slots.items[next as usize].prev = prev;
        }
    }

    pub(super) fn expire(&mut self, now: Instant, poller: &mut ReactorPoller) -> Duration {
        self.expire_batch(now, poller, MAX_BATCH_EVENTS)
    }

    fn expire_batch(
        &mut self,
        now: Instant,
        poller: &mut ReactorPoller,
        mut budget: usize,
    ) -> Duration {
        if now.saturating_duration_since(self.next_tick) >= TICK * BUCKETS as u32 {
            self.next_tick = now - TICK * (BUCKETS - 1) as u32;
        }
        while self.next_tick <= now {
            let head = self.heads[self.cursor];
            if head == NONE {
                self.cursor = (self.cursor + 1) % BUCKETS;
                self.next_tick += TICK;
                continue;
            }
            if budget == 0 {
                return Duration::ZERO;
            }
            budget -= 1;
            let slot = head as usize;
            let idle_timeout = self.idle_timeout;
            let conn = self
                .get_mut(slot)
                .expect("timer linked to vacant connection");
            let remaining = conn.check_timeout(now, idle_timeout);
            if remaining.is_zero() {
                self.close_slot(slot, poller);
            } else {
                self.unlink(slot);
                self.schedule(slot, now + remaining);
            }
        }
        self.next_tick.saturating_duration_since(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::serve::reactor_pool::ActiveConnTicket;
    use std::sync::{Arc, atomic::AtomicUsize};

    #[test]
    fn tokens_cover_all_slots_without_aliasing_generations_or_fixed_events() {
        let last = ConnectionLimits::MAX - 1;
        assert_ne!(token(65536, 1), token(0, 1));
        assert!(token(last, 1) < token(0, 2));
        assert!(token(last, u32::MAX) < TOKEN_SIGNAL_WAKE);
    }

    #[test]
    fn storage_growth_reserves_overlap_and_preserves_the_old_table_on_denial() {
        let account = ResourceAccount::vm(Resources {
            bytes: 47,
            ..Resources::default()
        });
        let mut table = ChargedVec::default();
        for value in 0..16u8 {
            table.push(&account, value).unwrap();
        }
        assert_eq!(table.push(&account, 99), Err(99));
        assert_eq!(table.items, (0..16u8).collect::<Vec<_>>());
        assert_eq!(account.used().bytes, 16);
        drop(table);
        assert_eq!(account.used().bytes, 0);
    }

    #[test]
    fn expiry_batches_survive_slot_reuse_activity_and_missed_rotations() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let vm = ResourceAccount::vm(Resources {
            bytes: 1 << 20,
            ..Resources::default()
        });
        let mut slab = ConnSlab::new(&vm, Duration::from_secs(1));
        let start = slab.next_tick - TICK;
        let tickets = Arc::new(AtomicUsize::new(0));
        let mut poller = ReactorPoller::new().unwrap();
        let connect = |slab: &mut ConnSlab, poller: &mut ReactorPoller| {
            let client = TcpStream::connect(addr).unwrap();
            let stream = listener.accept().unwrap().0;
            let ticket = ActiveConnTicket::try_acquire(&tickets, 3).unwrap();
            let charge = vm
                .reserve(Resources {
                    bytes: size_of::<ReactorConn>() as u64,
                    ..Resources::default()
                })
                .unwrap();
            let mut conn = Box::new(ReactorConn::new(stream, vm.clone(), ticket, charge));
            conn.last_activity = start;
            slab.register(conn, poller, ServeProtocol::TCP);
            client
        };
        let _first = connect(&mut slab, &mut poller);
        let _second = connect(&mut slab, &mut poller);
        let _third = connect(&mut slab, &mut poller);
        slab.close_slot(1, &mut poller);
        let _replacement = connect(&mut slab, &mut poller);
        assert!(slab.get_mut_by_token(token(1, 1)).is_none());
        slab.get_mut_by_token(token(1, 2)).unwrap().1.last_activity = start + TICK;
        let deadline = start + Duration::from_secs(1);
        slab.expire(deadline - Duration::from_millis(1), &mut poller);
        assert_eq!(slab.active, 3);
        assert!(slab.expire_batch(deadline, &mut poller, 1).is_zero());
        assert!(!slab.expire(deadline, &mut poller).is_zero());
        assert_eq!(slab.active, 1);
        assert!(slab.get_mut_by_token(token(1, 2)).is_some());
        slab.expire(deadline + Duration::from_secs(300), &mut poller);
        assert!(slab.is_empty());
        assert_eq!(tickets.load(Ordering::Relaxed), 0);
        drop(slab);
        assert_eq!(vm.used(), Resources::default());
    }
}
