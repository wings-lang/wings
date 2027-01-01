use super::poller::{MAX_BATCH_EVENTS, PollerEvent, ReactorPoller, TOKEN_SIGNAL_WAKE};
use super::reactor::{IdleConn, ReactorConn};
use super::*;
mod pages;
use pages::Pages;

const SLOT_BITS: u32 = ConnectionLimits::MAX.trailing_zeros();
const NONE: u32 = u32::MAX;
const TICK: Duration = Duration::from_millis(250);
const BUCKETS: usize = 128;
const HOT_SLOTS: usize = 1024;
const _: () = assert!(ConnectionLimits::MAX.is_power_of_two() && SLOT_BITS + 32 < usize::BITS);
const _: () = assert!(SOCKET_IO_TIMEOUT.as_millis() < TICK.as_millis() * BUCKETS as u128);

fn token(slot: usize, generation: u32) -> usize {
    ((generation as usize) << SLOT_BITS) | slot
}

pub(super) struct ChargedVec<T> {
    pub(super) items: Vec<T>,
    charge: Option<wings_runtime::Reservation>,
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
        if self.items.len() == self.items.capacity()
            && self.grow(account, (self.items.len() * 2).max(16)).is_err()
        {
            return Err(item);
        }
        self.items.push(item);
        Ok(())
    }

    #[cold]
    fn grow(&mut self, account: &ResourceAccount, capacity: usize) -> Result<(), String> {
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

enum State {
    Vacant,
    Idle(IdleConn),
    Active(Box<ReactorConn>),
}

struct Slot {
    conn: State,
    generation: u32,
    bucket: u32,
    prev: u32,
    next: u32,
}

pub(super) struct ConnSlab {
    slots: Pages,
    recent: [usize; HOT_SLOTS],
    next_hot: usize,
    active: usize,
    storage: ResourceAccount,
    limits: ConnectionLimits,
    idle_timeout: Duration,
    heads: [u32; BUCKETS],
    cursor: usize,
    next_tick: Instant,
}

impl ConnSlab {
    pub(super) fn new(storage: &ResourceAccount, limits: ConnectionLimits) -> Self {
        Self {
            slots: Pages::new(limits.max as usize),
            recent: [0; HOT_SLOTS],
            next_hot: 0,
            active: 0,
            storage: storage.clone(),
            limits,
            idle_timeout: Duration::from_secs(limits.idle_secs.into()),
            heads: [NONE; BUCKETS],
            cursor: 0,
            next_tick: Instant::now() + TICK,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.active == 0
    }

    pub(super) fn len(&self) -> usize {
        self.slots.extent()
    }

    pub(super) fn register(
        &mut self,
        mut conn: IdleConn,
        poller: &mut ReactorPoller,
        protocol: ServeProtocol,
    ) {
        let Some(slot) = self.slots.allocate(&self.storage) else {
            protocol.write_rejection(&mut conn.stream, b"{\"error\":\"resource_exhausted\"}\n");
            return;
        };
        let entry = &mut self.slots[slot];
        if !poller.register_conn(conn.stream.as_raw_fd(), token(slot, entry.generation)) {
            self.slots.release(slot);
            protocol.write_rejection(&mut conn.stream, b"{\"error\":\"resource_exhausted\"}\n");
            return;
        }
        let deadline = conn.last_activity + self.idle_timeout.min(SOCKET_IO_TIMEOUT);
        entry.conn = State::Idle(conn);
        self.active += 1;
        self.schedule(slot, deadline);
    }

    #[inline]
    fn lookup(&mut self, event: usize) -> Option<(usize, &mut State)> {
        let slot = event & (ConnectionLimits::MAX - 1);
        let entry = self.slots.get_mut(slot)?;
        if event >= TOKEN_SIGNAL_WAKE || event != token(slot, entry.generation) {
            return None;
        }
        Some((slot, &mut entry.conn))
    }

    #[inline]
    pub(super) fn get_mut_by_token(&mut self, event: usize) -> Option<(usize, &mut ReactorConn)> {
        let (slot, State::Active(conn)) = self.lookup(event)? else {
            return None;
        };
        Some((slot, conn))
    }

    #[inline]
    pub(super) fn on_event(
        &mut self,
        event: PollerEvent,
        tenant: &ResourceAccount,
        protocol: ServeProtocol,
        poller: &mut ReactorPoller,
    ) -> Option<(usize, &mut ReactorConn)> {
        let (slot, state) = self.lookup(event.token)?;
        if event.error
            || (matches!(state, State::Idle(_)) && !self.activate(slot, event, tenant, protocol))
        {
            self.close_slot(slot, poller);
            return None;
        }
        let State::Active(conn) = &mut self.slots[slot].conn else {
            return None;
        };
        Some((slot, conn))
    }

    #[inline(never)]
    fn activate(
        &mut self,
        slot: usize,
        event: PollerEvent,
        tenant: &ResourceAccount,
        protocol: ServeProtocol,
    ) -> bool {
        if !event.readable {
            return true;
        }
        let state = &mut self.slots[slot].conn;
        let State::Idle(idle) = state else {
            unreachable!()
        };
        if event.hangup && matches!(idle.stream.peek(&mut [0]), Ok(0)) {
            return false;
        }
        let State::Idle(mut idle) = std::mem::replace(state, State::Vacant) else {
            unreachable!()
        };
        let previous = self.recent[self.next_hot];
        let reusable = self
            .get_mut_by_token(previous)
            .and_then(|(old, conn)| conn.can_park().then_some(old));
        let active = if let Some(old) = reusable {
            let state = &mut self.slots[old].conn;
            let State::Active(mut conn) = std::mem::replace(state, State::Vacant) else {
                unreachable!()
            };
            conn.exchange_idle(&mut idle);
            *state = State::Idle(idle);
            conn
        } else {
            let Ok((account, charge)) = active_account(tenant, self.limits) else {
                protocol.write_rejection(&mut idle.stream, b"{\"error\":\"resource_exhausted\"}\n");
                self.slots[slot].conn = State::Idle(idle);
                return false;
            };
            if let Some((_, conn)) = self.get_mut_by_token(previous) {
                conn.set_evicted(true);
            }
            let mut conn = Box::new(ReactorConn::new(idle, account, charge));
            conn.set_max_write_buf(
                (self.limits.http_max_response_bytes as usize).saturating_add(512),
            );
            conn
        };
        self.slots[slot].conn = State::Active(active);
        self.recent[self.next_hot] = event.token;
        self.next_hot = (self.next_hot + 1) % HOT_SLOTS;
        true
    }

    pub(super) fn park(&mut self, slot: usize) {
        let state = &mut self.slots[slot].conn;
        if matches!(state, State::Active(conn) if conn.can_park()) {
            let State::Active(conn) = std::mem::replace(state, State::Vacant) else {
                unreachable!()
            };
            *state = State::Idle(conn.into_idle());
        }
    }

    pub(super) fn drain_slot(&mut self, slot: usize, poller: &mut ReactorPoller, now: Instant) {
        let Some(entry) = self.slots.get_mut(slot) else {
            return;
        };
        let keep = match &mut entry.conn {
            State::Vacant => return,
            State::Idle(_) => false,
            State::Active(conn) if conn.has_write_pending() => conn.flush_write(now),
            State::Active(conn) => conn.pending.is_some(),
        };
        if !keep {
            self.close_slot(slot, poller);
        }
    }

    pub(super) fn close_slot(&mut self, slot: usize, poller: &mut ReactorPoller) {
        let fd = match &self.slots[slot].conn {
            State::Vacant => return,
            State::Idle(conn) => conn.stream.as_raw_fd(),
            State::Active(conn) => conn.raw_fd(),
        };
        poller.remove_conn(fd);
        self.unlink(slot);
        self.slots.release(slot);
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
            self.slots[next as usize].prev = slot as u32;
        }
        let entry = &mut self.slots[slot];
        entry.prev = NONE;
        entry.next = next;
        entry.bucket = bucket as u32;
        self.heads[bucket] = slot as u32;
    }

    fn unlink(&mut self, slot: usize) {
        let Slot {
            prev, next, bucket, ..
        } = self.slots[slot];
        if prev == NONE {
            self.heads[bucket as usize] = next;
        } else {
            self.slots[prev as usize].next = next;
        }
        if next != NONE {
            self.slots[next as usize].prev = prev;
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
            let remaining = match &mut self.slots[slot].conn {
                State::Vacant => unreachable!("timer linked to vacant connection"),
                State::Idle(conn) => (conn.last_activity + idle_timeout)
                    .saturating_duration_since(now)
                    .min(SOCKET_IO_TIMEOUT),
                State::Active(conn) => conn.check_timeout(now, idle_timeout),
            };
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

fn active_account(
    tenant: &ResourceAccount,
    limits: ConnectionLimits,
) -> Result<(ResourceAccount, wings_runtime::Reservation), String> {
    let read_peak =
        (MAX_HTTP_HEADERS_BYTES + limits.http_max_body_bytes as usize).saturating_mul(2);
    let write_peak = (limits.http_max_response_bytes as usize + 512).saturating_mul(2);
    let quota = CONNECTION_QUOTA_BYTES.max((read_peak + write_peak + (256 << 10)) as u64);
    let account = tenant.process_accounted(Resources {
        bytes: quota,
        ..Resources::default()
    })?;
    let charge = account.reserve(Resources {
        bytes: size_of::<ReactorConn>() as u64,
        ..Resources::default()
    })?;
    Ok((account, charge))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::serve::reactor_pool::ActiveConnTicket;
    use std::sync::{Arc, atomic::AtomicUsize};

    fn readable(token: usize) -> PollerEvent {
        PollerEvent {
            token,
            readable: true,
            writable: false,
            error: false,
            hangup: false,
        }
    }

    #[test]
    fn rotating_idle_sockets_reuse_charged_storage_but_not_socket_state() {
        let limits = Resources {
            bytes: 1 << 20,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let storage = tenant.process_accounted(limits).unwrap();
        let mut slab = ConnSlab::new(&storage, ConnectionLimits::default());
        let mut poller = ReactorPoller::new().unwrap();
        let tickets = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut clients = Vec::new();
        let start = Instant::now();
        for offset in 0..2 {
            clients.push(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
            let stream = listener.accept().unwrap().0;
            let ticket = ActiveConnTicket::try_acquire(&tickets, 2).unwrap();
            slab.register(
                IdleConn {
                    stream,
                    ticket,
                    last_activity: start + TICK * offset,
                },
                &mut poller,
                ServeProtocol::TCP,
            );
        }
        let first = readable(token(0, 1));
        let (_, conn) = slab
            .on_event(first, &tenant, ServeProtocol::HTTP, &mut poller)
            .unwrap();
        assert!(conn.append_input(b"old input", 32));
        conn.advance_read(9, start);
        conn.local_addr.set(None).unwrap();
        let buffer = conn.read_buf.as_ptr();
        let charged = tenant.used();
        slab.next_hot = 0;
        let (_, conn) = slab
            .on_event(
                readable(token(1, 2)),
                &tenant,
                ServeProtocol::HTTP,
                &mut poller,
            )
            .unwrap();
        assert_eq!(
            conn.stream.peer_addr().unwrap(),
            clients[1].local_addr().unwrap()
        );
        assert_eq!(conn.last_activity, start + TICK);
        assert_eq!(conn.local_addr.get(), None);
        assert_eq!(conn.read_buf.as_ptr(), buffer);
        assert!(conn.append_input(b"new", 32));
        assert_eq!(conn.read_buf, b"new");
        assert_eq!(tenant.used(), charged);
        let (_, State::Idle(old)) = slab.lookup(first.token).unwrap() else {
            panic!()
        };
        assert_eq!(
            old.stream.peer_addr().unwrap(),
            clients[0].local_addr().unwrap()
        );
        assert_eq!(old.last_activity, start);
        drop((slab, storage, tenant));
        assert_eq!(tickets.load(Ordering::Relaxed), 0);
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn eviction_preserves_partial_io_and_releases_the_active_account_only_when_idle() {
        let limits = Resources {
            bytes: 1 << 20,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let storage = tenant.process_accounted(limits).unwrap();
        let mut slab = ConnSlab::new(&storage, ConnectionLimits::default());
        let mut poller = ReactorPoller::new().unwrap();
        let tickets = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut clients = Vec::new();
        for _ in 0..3 {
            clients.push(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
            let stream = listener.accept().unwrap().0;
            stream.set_nonblocking(true).unwrap();
            let ticket = ActiveConnTicket::try_acquire(&tickets, 3).unwrap();
            slab.register(
                IdleConn {
                    stream,
                    ticket,
                    last_activity: Instant::now(),
                },
                &mut poller,
                ServeProtocol::TCP,
            );
        }
        let baseline = tenant.used();
        let first = readable(token(0, 1));
        let (_, conn) = slab
            .on_event(first, &tenant, ServeProtocol::TCP, &mut poller)
            .unwrap();
        assert!(conn.append_input(b"partial", 32));
        let active = tenant.used();
        assert!(active.bytes > baseline.bytes);
        slab.next_hot = 0;
        slab.on_event(
            readable(token(1, 2)),
            &tenant,
            ServeProtocol::TCP,
            &mut poller,
        )
        .unwrap();
        let (_, conn) = slab.get_mut_by_token(first.token).unwrap();
        assert!(conn.evicted());
        assert_eq!(conn.read_buf, b"partial");
        let now = Instant::now();
        conn.advance_read(7, now);
        conn.queue_bytes(&[], b"reply");
        slab.park(0);
        let (_, conn) = slab.get_mut_by_token(first.token).unwrap();
        assert!(conn.flush_write(now));
        let last = conn.last_activity;
        slab.park(0);
        assert!(slab.get_mut_by_token(first.token).is_none());
        assert!(tenant.used().bytes < active.bytes);
        let (_, conn) = slab
            .on_event(first, &tenant, ServeProtocol::TCP, &mut poller)
            .unwrap();
        assert_eq!(conn.last_activity, last);
        assert_eq!(conn.read_buf.capacity() + conn.write_buf.capacity(), 0);
        assert_eq!(tickets.load(Ordering::Relaxed), 3);
        for slot in 0..3 {
            slab.drain_slot(slot, &mut poller, now);
        }
        assert!(slab.is_empty());
        assert_eq!(tickets.load(Ordering::Relaxed), 0);
        assert_eq!(tenant.used(), baseline);
        drop((slab, storage, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn idle_hangup_skips_activation_unless_input_is_still_buffered() {
        let limits = Resources {
            bytes: 1 << 20,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let storage = tenant.process_accounted(limits).unwrap();
        let mut slab = ConnSlab::new(&storage, ConnectionLimits::default());
        let mut poller = ReactorPoller::new().unwrap();
        let tickets = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        for generation in 1..=2 {
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let stream = listener.accept().unwrap().0;
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let ticket = ActiveConnTicket::try_acquire(&tickets, 1).unwrap();
            slab.register(
                IdleConn {
                    stream,
                    ticket,
                    last_activity: Instant::now(),
                },
                &mut poller,
                ServeProtocol::TCP,
            );
            if generation == 2 {
                client.write_all(b"data").unwrap();
            }
            client.shutdown(std::net::Shutdown::Write).unwrap();
            let event = PollerEvent {
                hangup: true,
                ..readable(token(0, generation))
            };
            let result = slab.on_event(event, &tenant, ServeProtocol::TCP, &mut poller);
            if generation == 1 {
                assert!(result.is_none());
                assert_eq!(slab.next_hot, 0);
            } else {
                let (slot, conn) = result.unwrap();
                let mut bytes = [0; 4];
                conn.stream.read_exact(&mut bytes).unwrap();
                assert_eq!(&bytes, b"data");
                slab.close_slot(slot, &mut poller);
            }
            assert_eq!(tickets.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn denied_activation_releases_the_connection_ticket_and_account() {
        let limits = Resources {
            bytes: 1 << 20,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let storage = tenant.process_accounted(limits).unwrap();
        let mut slab = ConnSlab::new(&storage, ConnectionLimits::default());
        let mut poller = ReactorPoller::new().unwrap();
        let tickets = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let stream = listener.accept().unwrap().0;
        let ticket = ActiveConnTicket::try_acquire(&tickets, 1).unwrap();
        slab.register(
            IdleConn {
                stream,
                ticket,
                last_activity: Instant::now(),
            },
            &mut poller,
            ServeProtocol::TCP,
        );
        let baseline = runtime.used();
        let pressure = runtime
            .reserve(Resources {
                bytes: limits.bytes - baseline.bytes,
                ..Resources::default()
            })
            .unwrap();
        assert!(
            slab.on_event(
                readable(token(0, 1)),
                &tenant,
                ServeProtocol::TCP,
                &mut poller
            )
            .is_none()
        );
        let mut error = String::new();
        client.read_to_string(&mut error).unwrap();
        assert!(error.contains("resource_exhausted"));
        assert!(slab.is_empty());
        assert_eq!(tickets.load(Ordering::Relaxed), 0);
        drop(pressure);
        assert_eq!(runtime.used(), baseline);
        drop((slab, storage, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn tokens_cover_all_slots_without_aliasing_generations_or_fixed_events() {
        let last = ConnectionLimits::MAX - 1;
        assert_ne!(token(65536, 1), token(0, 1));
        assert!(token(last, 1) < token(0, 2));
        assert!(token(last, u32::MAX) < TOKEN_SIGNAL_WAKE);
    }

    #[test]
    fn storage_growth_reserves_overlap_and_preserves_the_old_table_on_denial() {
        let account = ResourceAccount::runtime(Resources {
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
        let runtime = ResourceAccount::runtime(Resources {
            bytes: 1 << 20,
            ..Resources::default()
        });
        let mut slab = ConnSlab::new(
            &runtime,
            ConnectionLimits {
                max: 3,
                idle_secs: 1,
                ..ConnectionLimits::default()
            },
        );
        let start = slab.next_tick - TICK;
        let tickets = Arc::new(AtomicUsize::new(0));
        let mut poller = ReactorPoller::new().unwrap();
        let connect = |slab: &mut ConnSlab, poller: &mut ReactorPoller| {
            let client = TcpStream::connect(addr).unwrap();
            let stream = listener.accept().unwrap().0;
            let ticket = ActiveConnTicket::try_acquire(&tickets, 3).unwrap();
            let conn = IdleConn {
                stream,
                ticket,
                last_activity: start,
            };
            slab.register(conn, poller, ServeProtocol::TCP);
            client
        };
        let _first = connect(&mut slab, &mut poller);
        let _second = connect(&mut slab, &mut poller);
        let _third = connect(&mut slab, &mut poller);
        slab.close_slot(1, &mut poller);
        let _replacement = connect(&mut slab, &mut poller);
        assert!(slab.lookup(token(1, 2)).is_none());
        let (_, State::Idle(conn)) = slab.lookup(token(1, 4)).unwrap() else {
            panic!()
        };
        conn.last_activity = start + TICK;
        let deadline = start + Duration::from_secs(1);
        slab.expire(deadline - Duration::from_millis(1), &mut poller);
        assert_eq!(slab.active, 3);
        assert!(slab.expire_batch(deadline, &mut poller, 1).is_zero());
        assert!(!slab.expire(deadline, &mut poller).is_zero());
        assert_eq!(slab.active, 1);
        assert!(matches!(
            slab.lookup(token(1, 4)),
            Some((1, State::Idle(_)))
        ));
        slab.expire(deadline + Duration::from_secs(300), &mut poller);
        assert!(slab.is_empty());
        assert_eq!(tickets.load(Ordering::Relaxed), 0);
        drop(slab);
        assert_eq!(runtime.used(), Resources::default());
    }
}
