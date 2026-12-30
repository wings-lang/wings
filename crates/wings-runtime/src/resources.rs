mod counters;
mod envelope_charge;
mod exhaustion;
mod reservation;

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub use exhaustion::{ResourceDimension, ResourceExhaustion, ResourceLevel};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Resources {
    pub bytes: u64,
    pub processes: u64,
    pub messages: u64,
    pub requests: u64,
}

impl Resources {
    #[cfg(test)]
    fn checked_add(self, other: Self) -> Option<Self> {
        Some(Self {
            bytes: self.bytes.checked_add(other.bytes)?,
            processes: self.processes.checked_add(other.processes)?,
            messages: self.messages.checked_add(other.messages)?,
            requests: self.requests.checked_add(other.requests)?,
        })
    }

    fn is_zero(self) -> bool {
        self.bytes == 0 && self.processes == 0 && self.messages == 0 && self.requests == 0
    }

    // Bytes and messages share one packed counter word (see `packed` below), so
    // an envelope (`bytes + messages`) adds and refunds with a single atomic
    // CAS/fetch per account level and never touches the runtime-wide `gate` mutex.
    // `processes` and `requests` are counted separately in `used[1]`.
    fn packed_dimensions(self) -> Option<(u64, u64)> {
        if self.processes == 0 && self.requests == 0 && (self.bytes != 0 || self.messages != 0) {
            Some((self.bytes, self.messages))
        } else {
            None
        }
    }

    fn single_dimension(self) -> Option<(usize, u64)> {
        let mask = u8::from(self.bytes != 0)
            | (u8::from(self.processes != 0) << 1)
            | (u8::from(self.messages != 0) << 2)
            | (u8::from(self.requests != 0) << 3);
        match mask {
            1 => Some((0, self.bytes)),
            2 => Some((1, self.processes)),
            4 => Some((2, self.messages)),
            8 => Some((3, self.requests)),
            _ => None,
        }
    }

    fn is_multi_dimensional(self) -> bool {
        if self.packed_dimensions().is_some() {
            return false;
        }
        let count = u8::from(self.bytes != 0)
            + u8::from(self.processes != 0)
            + u8::from(self.messages != 0)
            + u8::from(self.requests != 0);
        count > 1
    }

    fn add_unchecked(self, other: Self) -> Self {
        Self {
            bytes: self.bytes + other.bytes,
            processes: self.processes + other.processes,
            messages: self.messages + other.messages,
            requests: self.requests + other.requests,
        }
    }

    fn as_array(self) -> [u64; 4] {
        [self.bytes, self.processes, self.messages, self.requests]
    }

    #[cfg(test)]
    fn subtract(self, other: Self) -> Self {
        Self {
            bytes: self.bytes - other.bytes,
            processes: self.processes - other.processes,
            messages: self.messages - other.messages,
            requests: self.requests - other.requests,
        }
    }
}

#[derive(Clone)]
pub struct ResourceAccount {
    node: Arc<AccountNode>,
}

/// `[0]` packs bytes + messages, `[1]` counts processes (low half) and
/// requests (high half). Not cache-line padded: there is one node per actor, so padding (64 B of
/// alignment plus a 48 B `ArcInner` header gap) dominated per-actor cost,
/// while shared runtime/tenant nodes already absorb hot-path traffic in their
/// per-shard `CreditShard` caches.
struct PaddedCounters([AtomicU64; 2]);

/// Per-thread-shard credit cache for the shared `Runtime` and `Tenant` accounts:
/// `.0` holds packed bytes + messages credit, `.1` holds requests credit.
#[cfg_attr(
    all(target_arch = "aarch64", target_vendor = "apple"),
    repr(align(128))
)]
#[cfg_attr(
    not(all(target_arch = "aarch64", target_vendor = "apple")),
    repr(align(64))
)]
struct CreditShard(AtomicU64, AtomicU64);

const CREDIT_SHARDS: usize = 16;
const _: () = assert!(CREDIT_SHARDS.is_power_of_two());
const SHARD_TABLE_BYTES: usize = std::mem::size_of::<SharedAccountExtra>();
const CREDIT_BATCH_BYTES: u64 = 64 * 1024;
const CREDIT_BATCH_MESSAGES: u64 = 256;
const CREDIT_BATCH_REQUESTS: u64 = 32;
const CREDIT_MAX_BYTES: u64 = CREDIT_BATCH_BYTES * 2;
const CREDIT_MAX_MESSAGES: u64 = CREDIT_BATCH_MESSAGES * 2;
const CREDIT_MAX_REQUESTS: u64 = CREDIT_BATCH_REQUESTS * 2;

const fn arc_inner_bytes<T>() -> u64 {
    let header = 2 * std::mem::size_of::<usize>();
    let align = std::mem::align_of::<T>();
    let align = if align < std::mem::align_of::<usize>() {
        std::mem::align_of::<usize>()
    } else {
        align
    };
    let data_offset = (header + align - 1) & !(align - 1);
    let unrounded = data_offset + std::mem::size_of::<T>();
    ((unrounded + align - 1) & !(align - 1)) as u64
}

static NEXT_CREDIT_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static CREDIT_SHARD_INDEX: usize =
        NEXT_CREDIT_SHARD.fetch_add(1, Ordering::Relaxed) & (CREDIT_SHARDS - 1);
}

#[inline]
fn thread_credit_shard() -> usize {
    CREDIT_SHARD_INDEX.try_with(|&index| index).unwrap_or(0)
}

impl std::ops::Deref for PaddedCounters {
    type Target = [AtomicU64; 2];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Extra state needed only by shared `Runtime` / `Tenant` accounts (`credits` +
/// optional runtime-wide `gate`), kept behind a single optional `Box` so `Process`
/// accounts pay one pointer (8 B) instead of two (16 B).
struct SharedAccountExtra {
    credits: [CreditShard; CREDIT_SHARDS],
    gate: Option<Arc<Mutex<()>>>,
}

const META_BYTES_MASK: u32 = 0x00FF_FFFF;
const META_LEVEL_SHIFT: u32 = 24;
const META_LEVEL_MASK: u32 = 0x3;
const META_ACCOUNTED_ROOT_BIT: u32 = 1 << 26;

#[inline]
fn pack_node_meta(level: ResourceLevel, accounted_root: bool, parent_charged_bytes: u32) -> u32 {
    debug_assert!(parent_charged_bytes <= META_BYTES_MASK);
    let level_bits = match level {
        ResourceLevel::Runtime => 0u32,
        ResourceLevel::Tenant => 1u32,
        ResourceLevel::Process => 2u32,
    };
    (parent_charged_bytes & META_BYTES_MASK)
        | (level_bits << META_LEVEL_SHIFT)
        | if accounted_root {
            META_ACCOUNTED_ROOT_BIT
        } else {
            0
        }
}

/// Inline cancellation flag + mirror pointer fields, stored directly inside
/// `AccountNode` (not as a separate 16-byte struct) so `AccountNode::meta`
/// packs alongside `value: AtomicU32` into the same 8-byte word and keeps
/// `AccountNode` at exactly 64 bytes (`ArcInner` = 80 bytes).
struct AccountNode {
    /// Packed `bytes` (low 38 bits) + `messages` (high 26 bits) ceilings.
    limit_packed: u64,
    /// Packed `processes` (low 32 bits) + `requests` (high 32 bits) ceilings.
    limit_counts: u64,
    parent: Option<ResourceAccount>,
    /// Shared `Runtime`/`Tenant` credit shards and root gate mutex; `None` for
    /// `Process` accounts.
    shared: Option<Box<SharedAccountExtra>>,
    /// The scheduler's per-actor cancellation word lives here instead of in
    /// a second Arc allocation. Independently created tokens still use their
    /// own `AccountedFlag` so cancelling one cannot cancel unrelated tokens.
    cancellation: crate::control_flag::FlagWord,
    used: PaddedCounters,
}

impl AccountNode {
    #[inline]
    fn parent_charged_bytes(&self) -> u32 {
        self.cancellation.aux() & META_BYTES_MASK
    }

    #[inline]
    fn level(&self) -> ResourceLevel {
        match (self.cancellation.aux() >> META_LEVEL_SHIFT) & META_LEVEL_MASK {
            0 => ResourceLevel::Runtime,
            1 => ResourceLevel::Tenant,
            _ => ResourceLevel::Process,
        }
    }

    #[inline]
    fn accounted_root(&self) -> bool {
        (self.cancellation.aux() & META_ACCOUNTED_ROOT_BIT) != 0
    }
}

impl ResourceAccount {
    /// Walks `Process -> Tenant -> Runtime` to identify the first account level
    /// whose byte ceiling would be exceeded by reserving `requested` bytes.
    pub(crate) fn diagnose_bytes_exhaustion(&self, requested: u64) -> Option<ResourceExhaustion> {
        let mut cursor = Some(self);
        while let Some(account) = cursor {
            let used = account.used().bytes;
            let limit = account.limit().bytes;
            if used.saturating_add(requested) > limit {
                return Some(ResourceExhaustion::new(
                    account.level(),
                    ResourceDimension::Bytes,
                    requested,
                    limit,
                    Some(used),
                ));
            }
            cursor = account.node.parent.as_ref();
        }
        None
    }
}

const _: () = assert!(std::mem::size_of::<AccountNode>() == 64);
const _: () = assert!(arc_inner_bytes::<AccountNode>() == 80);

impl Drop for AccountNode {
    fn drop(&mut self) {
        let charged = self.parent_charged_bytes();
        if charged != 0
            && let Some(parent) = &self.parent
        {
            parent.refund_bytes(u64::from(charged));
        }
    }
}

// Bytes and messages share counter word `used[0]`: bytes take the low
// `BYTES_BITS` and messages the high `MESSAGES_BITS`, so an envelope reservation
// touches one atomic per account level without acquiring `gate`. The split
// leaves a 256 GiB byte ceiling and a 67,108,863 in-flight message ceiling per
// account.
//
// Processes and requests share `used[1]`, 32 bits each (4,294,967,295 per
// account). Requests keep a thread-sharded credit cache on the shared `Runtime` and
// `Tenant` accounts, so counting them stays off cross-core cache lines.
const BYTES_BITS: u32 = 38;
const MESSAGES_BITS: u32 = 26;
const BYTES_FIELD_MAX: u64 = (1 << BYTES_BITS) - 1;
const MESSAGES_FIELD_MAX: u64 = (1 << MESSAGES_BITS) - 1;
const COUNT_BITS: u32 = 32;
const COUNT_FIELD_MAX: u64 = (1 << COUNT_BITS) - 1;
const _: () = assert!(BYTES_BITS + MESSAGES_BITS == 64);

#[inline]
fn packed(bytes: u64, messages: u64) -> u64 {
    (messages << BYTES_BITS) | bytes
}

#[inline]
fn packed_bytes(word: u64) -> u64 {
    word & BYTES_FIELD_MAX
}

#[inline]
fn packed_messages(word: u64) -> u64 {
    word >> BYTES_BITS
}

#[inline]
fn packed_delta_fits(bytes: u64, messages: u64) -> bool {
    bytes <= BYTES_FIELD_MAX && messages <= MESSAGES_FIELD_MAX
}

#[inline]
fn counted_processes(word: u64) -> u64 {
    word & COUNT_FIELD_MAX
}

#[inline]
fn counted_requests(word: u64) -> u64 {
    word >> COUNT_BITS
}

pub struct Reservation {
    account: ResourceAccount,
    amount: Resources,
}

pub(crate) struct EnvelopeCharge {
    account: ResourceAccount,
    bytes: u32,
    messages: u8,
    gated: bool,
}

const _: () = assert!(std::mem::size_of::<EnvelopeCharge>() <= 16);

impl ResourceAccount {
    pub fn runtime(limit: Resources) -> Self {
        Self::create(ResourceLevel::Runtime, limit, None, 0)
    }

    pub fn runtime_accounted(limit: Resources) -> Result<Self, String> {
        let bootstrap = arc_inner_bytes::<AccountNode>()
            + SHARD_TABLE_BYTES as u64
            + arc_inner_bytes::<Mutex<()>>()
            + crate::native::sync::MUTEX_BYTES as u64;
        if limit.bytes < bootstrap {
            return Err(
                crate::RuntimeError::ResourceExhausted(ResourceExhaustion::new(
                    ResourceLevel::Runtime,
                    ResourceDimension::Bytes,
                    bootstrap,
                    limit.bytes,
                    Some(0),
                ))
                .to_string(),
            );
        }
        Ok(Self::create(ResourceLevel::Runtime, limit, None, bootstrap))
    }

    pub fn tenant(&self, limit: Resources) -> Result<Self, String> {
        self.child(ResourceLevel::Runtime, ResourceLevel::Tenant, limit)
    }

    pub fn process(&self, limit: Resources) -> Result<Self, String> {
        self.child(ResourceLevel::Tenant, ResourceLevel::Process, limit)
    }

    pub fn tenant_accounted(&self, limit: Resources) -> Result<Self, String> {
        self.child_accounted(ResourceLevel::Runtime, ResourceLevel::Tenant, limit)
    }

    pub fn process_accounted(&self, limit: Resources) -> Result<Self, String> {
        self.child_accounted(ResourceLevel::Tenant, ResourceLevel::Process, limit)
    }

    pub fn level(&self) -> ResourceLevel {
        self.node.level()
    }

    pub(crate) fn cancellation_word(&self) -> &crate::control_flag::FlagWord {
        &self.node.cancellation
    }

    #[inline]
    fn gate(&self) -> &Arc<Mutex<()>> {
        self.root()
            .node
            .shared
            .as_deref()
            .and_then(|extra| extra.gate.as_ref())
            .expect("runtime root account owns the gate mutex")
    }

    #[inline]
    fn credits(&self) -> Option<&[CreditShard; CREDIT_SHARDS]> {
        self.node.shared.as_deref().map(|extra| &extra.credits)
    }

    pub fn limit(&self) -> Resources {
        Resources {
            bytes: packed_bytes(self.node.limit_packed),
            processes: counted_processes(self.node.limit_counts),
            messages: packed_messages(self.node.limit_packed),
            requests: counted_requests(self.node.limit_counts),
        }
    }

    pub fn used(&self) -> Resources {
        let _guard = self
            .gate()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.drain_credits();
        let packed_word = self.node.used[0].load(Ordering::Acquire);
        let counted = self.node.used[1].load(Ordering::Acquire);
        Resources {
            bytes: packed_bytes(packed_word),
            processes: counted_processes(counted),
            messages: packed_messages(packed_word),
            requests: counted_requests(counted),
        }
    }

    /// Approximate usage for observation only: reads the shared counters
    /// without the gate lock or credit drain, so it can overcount by the
    /// per-thread credit cache (at most two batches per shard: 2 MiB bytes,
    /// 8,192 messages, 1,024 requests). Never use for admission, refund
    /// assertions, or drain decisions; those call [`Self::used`].
    pub fn used_approx(&self) -> Resources {
        let packed_word = self.node.used[0].load(Ordering::Relaxed);
        let counted = self.node.used[1].load(Ordering::Relaxed);
        Resources {
            bytes: packed_bytes(packed_word),
            processes: counted_processes(counted),
            messages: packed_messages(packed_word),
            requests: counted_requests(counted),
        }
    }

    pub(crate) fn limit_dim(&self, dimension: ResourceDimension) -> u64 {
        match dimension {
            ResourceDimension::Bytes => packed_bytes(self.node.limit_packed),
            ResourceDimension::Processes => counted_processes(self.node.limit_counts),
            ResourceDimension::Messages => packed_messages(self.node.limit_packed),
            ResourceDimension::Requests => counted_requests(self.node.limit_counts),
        }
    }

    pub(crate) fn used_dim_approx(&self, dimension: ResourceDimension) -> u64 {
        match dimension {
            ResourceDimension::Bytes => packed_bytes(self.node.used[0].load(Ordering::Relaxed)),
            ResourceDimension::Processes => {
                counted_processes(self.node.used[1].load(Ordering::Relaxed))
            }
            ResourceDimension::Messages => {
                packed_messages(self.node.used[0].load(Ordering::Relaxed))
            }
            ResourceDimension::Requests => {
                counted_requests(self.node.used[1].load(Ordering::Relaxed))
            }
        }
    }

    pub(crate) fn exhaustion(
        &self,
        dimension: ResourceDimension,
        requested: u64,
    ) -> ResourceExhaustion {
        ResourceExhaustion::new(
            self.level(),
            dimension,
            requested,
            self.limit_dim(dimension),
            Some(self.used_dim_approx(dimension)),
        )
    }

    pub(super) fn reserve_dim_status(
        &self,
        index: usize,
        delta: u64,
    ) -> Result<(), ResourceExhaustion> {
        if delta == 0 {
            return Ok(());
        }
        let shard = Some(thread_credit_shard());
        self.try_add_dim_with_shard(index, delta, shard)?;
        if let Some(parent) = self.node.parent.as_ref() {
            if let Err(exhaustion) = parent.try_add_dim_with_shard(index, delta, shard) {
                self.sub_dim_with_shard(index, delta, shard);
                return Err(exhaustion);
            }
            if let Some(root) = parent.node.parent.as_ref()
                && let Err(exhaustion) = root.try_add_dim_with_shard(index, delta, shard)
            {
                parent.sub_dim_with_shard(index, delta, shard);
                self.sub_dim_with_shard(index, delta, shard);
                return Err(exhaustion);
            }
        }
        Ok(())
    }

    pub(super) fn refund_dim_all(&self, index: usize, delta: u64) {
        if delta == 0 {
            return;
        }
        let shard = Some(thread_credit_shard());
        self.sub_dim_with_shard(index, delta, shard);
        if let Some(parent) = self.node.parent.as_ref() {
            parent.sub_dim_with_shard(index, delta, shard);
            if let Some(root) = parent.node.parent.as_ref() {
                root.sub_dim_with_shard(index, delta, shard);
            }
        }
    }

    /// Adds bytes, messages and requests on this level only: the packed word
    /// first (one CAS), then requests, undoing the packed add if requests are
    /// refused.
    #[inline]
    fn try_add_level(
        &self,
        delta: u64,
        requests: u64,
        shard: usize,
    ) -> Result<(), ResourceExhaustion> {
        if delta != 0 {
            self.try_add_packed_delta(delta, Some(shard))?;
        }
        if requests != 0
            && let Err(exhaustion) = self.try_add_requests(requests, Some(shard))
        {
            if delta != 0 {
                self.sub_packed_with_shard(
                    packed_bytes(delta),
                    packed_messages(delta),
                    Some(shard),
                );
            }
            return Err(exhaustion);
        }
        Ok(())
    }

    #[inline]
    fn sub_level(&self, bytes: u64, messages: u64, requests: u64, shard: usize) {
        if bytes != 0 || messages != 0 {
            self.sub_packed_with_shard(bytes, messages, Some(shard));
        }
        if requests != 0 {
            self.sub_requests_with_shard(requests, Some(shard));
        }
    }

    /// Admission for the whole `Process -> Tenant -> Runtime` chain without the
    /// runtime-wide gate: bytes and messages move in one packed CAS per level,
    /// requests (when present) in one more.
    pub(super) fn reserve_packed_status(
        &self,
        bytes: u64,
        messages: u64,
        requests: u64,
    ) -> Result<(), ResourceExhaustion> {
        if !packed_delta_fits(bytes, messages) {
            let (dimension, requested) = if bytes > BYTES_FIELD_MAX {
                (ResourceDimension::Bytes, bytes)
            } else {
                (ResourceDimension::Messages, messages)
            };
            return Err(self.exhaustion(dimension, requested));
        }
        let delta = packed(bytes, messages);
        let shard = thread_credit_shard();
        self.try_add_level(delta, requests, shard)?;
        if let Some(parent) = self.node.parent.as_ref() {
            if let Err(exhaustion) = parent.try_add_level(delta, requests, shard) {
                self.sub_level(bytes, messages, requests, shard);
                return Err(exhaustion);
            }
            if let Some(root) = parent.node.parent.as_ref()
                && let Err(exhaustion) = root.try_add_level(delta, requests, shard)
            {
                parent.sub_level(bytes, messages, requests, shard);
                self.sub_level(bytes, messages, requests, shard);
                return Err(exhaustion);
            }
        }
        Ok(())
    }

    pub(super) fn refund_packed_all(&self, bytes: u64, messages: u64, requests: u64) {
        let shard = thread_credit_shard();
        self.sub_level(bytes, messages, requests, shard);
        if let Some(parent) = self.node.parent.as_ref() {
            parent.sub_level(bytes, messages, requests, shard);
            if let Some(root) = parent.node.parent.as_ref() {
                root.sub_level(bytes, messages, requests, shard);
            }
        }
    }
}

#[cfg(test)]
mod concurrent_tests;
#[cfg(test)]
mod model_tests;
#[cfg(test)]
mod tests;
