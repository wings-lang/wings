use super::*;

impl ResourceAccount {
    pub(super) fn try_add_node(&self, amount: Resources) -> Result<(), ResourceExhaustion> {
        if amount.is_zero() {
            return Ok(());
        }
        if let Some((index, delta)) = amount.single_dimension() {
            return self.try_add_dim(index, delta);
        }
        if let Some((bytes, messages)) = amount.packed_dimensions() {
            return self.try_add_packed(bytes, messages);
        }
        let deltas = amount.as_array();
        for index in 0..4 {
            let delta = deltas[index];
            if delta == 0 {
                continue;
            }
            if let Err(exhaustion) = self.try_add_dim(index, delta) {
                for (rollback, &added) in deltas[..index].iter().enumerate() {
                    if added != 0 {
                        self.sub_dim(rollback, added);
                    }
                }
                return Err(exhaustion);
            }
        }
        Ok(())
    }

    pub(super) fn sub_node(&self, amount: Resources) {
        if let Some((index, delta)) = amount.single_dimension() {
            self.sub_dim(index, delta);
            return;
        }
        if let Some((bytes, messages)) = amount.packed_dimensions() {
            self.sub_packed(bytes, messages);
            return;
        }
        let deltas = amount.as_array();
        for (index, &delta) in deltas.iter().enumerate() {
            if delta != 0 {
                self.sub_dim(index, delta);
            }
        }
    }

    pub(crate) fn is_child_of(&self, parent: &Self) -> bool {
        self.node
            .parent
            .as_ref()
            .is_some_and(|owner| owner.same(parent))
    }

    #[inline]
    pub(crate) fn reserve_bytes(&self, bytes: u64) -> Result<Reservation, crate::RuntimeError> {
        self.reserve_dim_status(0, bytes)
            .map(|()| Reservation {
                account: self.clone(),
                amount: Resources {
                    bytes,
                    ..Resources::default()
                },
            })
            .map_err(crate::RuntimeError::ResourceExhausted)
    }

    #[inline]
    pub(crate) fn refund_bytes(&self, bytes: u64) {
        if bytes != 0 {
            self.refund_dim_all(0, bytes);
        }
    }

    /// Refunds an actor's `{ bytes, processes: 1 }` reservation without holding
    /// a 40-byte `Reservation` inside `Actor`. Both dimensions refund through
    /// the lock-free per-dimension atomic paths — never the shared `gate`
    /// mutex — matching `reserve_actor`.
    pub(crate) fn refund_actor(&self, bytes: u64) {
        self.refund_dim_all(1, 1);
        self.refund_bytes(bytes);
    }

    /// Reserves the actor process slot and its control bytes as two
    /// independent single-dimension admissions. Splitting the pair keeps every
    /// spawn off the runtime-wide `gate` mutex that a joint multi-dimensional
    /// reservation would otherwise serialize on; concurrent `used()` readers
    /// already observe admissions non-atomically across dimensions.
    pub(crate) fn reserve_actor(&self, bytes: u64) -> Result<Reservation, crate::RuntimeError> {
        self.reserve_dim_status(1, 1)
            .map_err(crate::RuntimeError::ResourceExhausted)?;
        match self.reserve_dim_status(0, bytes) {
            Ok(()) => Ok(Reservation {
                account: self.clone(),
                amount: Resources {
                    bytes,
                    processes: 1,
                    ..Resources::default()
                },
            }),
            Err(exhaustion) => {
                self.refund_dim_all(1, 1);
                Err(crate::RuntimeError::ResourceExhausted(exhaustion))
            }
        }
    }

    pub fn reserve(&self, amount: Resources) -> Result<Reservation, crate::RuntimeError> {
        self.reserve_status(amount)
            .map_err(crate::RuntimeError::ResourceExhausted)
    }

    pub(crate) fn reserve_envelope(
        &self,
        bytes: u64,
    ) -> Result<EnvelopeCharge, crate::RuntimeError> {
        let compact_bytes = self.reserve_envelope_raw(bytes)?;
        Ok(EnvelopeCharge {
            account: self.clone(),
            bytes: compact_bytes,
            messages: 1,
            gated: false,
        })
    }

    #[inline]
    pub(crate) fn reserve_envelope_raw(&self, bytes: u64) -> Result<u32, crate::RuntimeError> {
        let compact_bytes = u32::try_from(bytes).map_err(|_| {
            crate::RuntimeError::ResourceExhausted(self.exhaustion(ResourceDimension::Bytes, bytes))
        })?;
        self.reserve_packed_status(bytes, 1, 0)
            .map_err(crate::RuntimeError::ResourceExhausted)?;
        Ok(compact_bytes)
    }

    /// Reserves an envelope's `{ bytes: envelope_bytes, messages: 1 }` and
    /// transfers `payload_charge` (a single-dimension bytes reservation) onto
    /// `self` in a single merged process-level atomic RMW when both accounts
    /// belong to the same tenant (or are the same account).
    ///
    /// On success, the payload's byte reservation is merged into the returned
    /// compact `u32` envelope byte count (and `payload_charge` is consumed
    /// without dropping its bytes), eliminating both the extra atomic RMW on
    /// transfer and the separate `Reservation` refund when the envelope drops.
    /// When the combined byte total would overflow `u32` or the accounts span
    /// different tenants, falls back to independent transfer + envelope reserve.
    #[inline]
    pub(crate) fn admit_envelope_with_bytes(
        &self,
        envelope_bytes: u64,
        payload_charge: &mut Option<Reservation>,
    ) -> Result<u32, crate::RuntimeError> {
        let Some(charge) = payload_charge.as_mut() else {
            return self.reserve_envelope_raw(envelope_bytes);
        };
        if let Some((0, extra_bytes)) = charge.amount.single_dimension() {
            let total_bytes = envelope_bytes.saturating_add(extra_bytes);
            if let Ok(compact_total) = u32::try_from(total_bytes) {
                if charge.account.same(self) {
                    // Same account already holds `extra_bytes` at all 3 levels;
                    // reserve only `envelope_bytes` + 1 message and fold
                    // `extra_bytes` into the envelope's compact byte charge.
                    self.reserve_packed_status(envelope_bytes, 1, 0)
                        .map_err(crate::RuntimeError::ResourceExhausted)?;
                    let taken = payload_charge.take().expect("checked Some");
                    let _ = taken.into_raw_bytes();
                    return Ok(compact_total);
                }
                if let (Some(src_parent), Some(dst_parent)) = (
                    charge.account.node.parent.as_ref(),
                    self.node.parent.as_ref(),
                ) && src_parent.same(dst_parent)
                {
                    // Same tenant: `extra_bytes` is already charged at Tenant
                    // and Runtime! We only need:
                    // - Process(self): +`(envelope_bytes + extra_bytes)` bytes, +1 msg
                    // - Tenant & Runtime: +`envelope_bytes` bytes, +1 msg
                    // - Process(source): -`extra_bytes` bytes
                    if let Err(exhaustion) = self.try_add_packed(total_bytes, 1) {
                        return Err(crate::RuntimeError::ResourceExhausted(exhaustion));
                    }
                    if let Err(exhaustion) = dst_parent.reserve_packed_status(envelope_bytes, 1, 0)
                    {
                        self.sub_packed(total_bytes, 1);
                        return Err(crate::RuntimeError::ResourceExhausted(exhaustion));
                    }
                    let taken = payload_charge.take().expect("checked Some");
                    taken.account.sub_bytes_local(extra_bytes);
                    let _ = taken.into_raw_bytes();
                    return Ok(compact_total);
                }
            }
        }
        charge.transfer(self)?;
        self.reserve_envelope_raw(envelope_bytes)
    }

    /// Reserves both an envelope (`bytes + messages: 1`) and an ingress
    /// request (`requests: 1`) across the three levels, then splits the
    /// ownership into independent handles without cloning `account` for the envelope.
    #[inline]
    pub(crate) fn reserve_request_envelope_raw(
        &self,
        bytes: u64,
    ) -> Result<(u32, Reservation), crate::RuntimeError> {
        let compact_bytes = u32::try_from(bytes).map_err(|_| {
            crate::RuntimeError::ResourceExhausted(self.exhaustion(ResourceDimension::Bytes, bytes))
        })?;
        self.reserve_packed_status(bytes, 1, 1)
            .map_err(crate::RuntimeError::ResourceExhausted)?;
        Ok((
            compact_bytes,
            Reservation {
                account: self.clone(),
                amount: Resources {
                    requests: 1,
                    ..Resources::default()
                },
            },
        ))
    }

    #[inline]
    pub(crate) fn release_envelope_raw(&self, bytes: u64, messages: u64, gated: bool) {
        if bytes == 0 && messages == 0 {
            return;
        }
        let _guard = gated.then(|| {
            self.gate()
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        });
        self.refund_packed_all(bytes, messages, 0);
    }

    #[inline]
    pub(crate) fn try_add_bytes_local(&self, bytes: u64) -> Result<(), ResourceExhaustion> {
        self.try_add_packed(bytes, 0)
    }

    #[inline]
    pub(crate) fn sub_bytes_local(&self, bytes: u64) {
        self.sub_packed(bytes, 0);
    }

    pub(crate) fn reserve_status(
        &self,
        amount: Resources,
    ) -> Result<Reservation, ResourceExhaustion> {
        if amount.is_zero() {
            return Ok(Reservation {
                account: self.clone(),
                amount,
            });
        }
        if let Some((index, delta)) = amount.single_dimension() {
            self.reserve_dim_status(index, delta)?;
            return Ok(Reservation {
                account: self.clone(),
                amount,
            });
        }
        let _guard = amount.is_multi_dimensional().then(|| {
            self.gate()
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        });
        self.try_add_node(amount)?;
        if let Some(parent) = self.node.parent.as_ref() {
            if let Err(exhaustion) = parent.try_add_node(amount) {
                self.sub_node(amount);
                return Err(exhaustion);
            }
            if let Some(root) = parent.node.parent.as_ref()
                && let Err(exhaustion) = root.try_add_node(amount)
            {
                parent.sub_node(amount);
                self.sub_node(amount);
                return Err(exhaustion);
            }
        }
        Ok(Reservation {
            account: self.clone(),
            amount,
        })
    }

    pub(super) fn create(
        level: ResourceLevel,
        limit: Resources,
        parent: Option<Reservation>,
        bootstrap: u64,
    ) -> Self {
        let is_root = parent.is_none();
        let (parent_account, parent_charged_bytes) = match parent {
            Some(charge) => {
                let account = charge.account.clone();
                let bytes = u32::try_from(charge.into_raw_bytes())
                    .expect("account node charge fits in u32");
                (Some(account), bytes)
            }
            None => (None, 0),
        };
        let shared = if level != ResourceLevel::Process {
            Some(Box::new(SharedAccountExtra {
                credits: std::array::from_fn(|_| CreditShard(AtomicU64::new(0), AtomicU64::new(0))),
                gate: is_root.then(|| Arc::new(crate::native::sync::mutex(()))),
            }))
        } else {
            None
        };
        let limit_bytes = limit.bytes.min(BYTES_FIELD_MAX);
        let limit_messages = limit.messages.min(MESSAGES_FIELD_MAX);
        let limit_processes = limit.processes.min(COUNT_FIELD_MAX);
        let limit_requests = limit.requests.min(COUNT_FIELD_MAX);
        Self {
            node: Arc::new(AccountNode {
                // Counter ceilings: limits above the field widths are saturated
                // since `used` could never report past them anyway.
                limit_packed: packed(limit_bytes, limit_messages),
                limit_counts: (limit_requests << COUNT_BITS) | limit_processes,
                parent: parent_account,
                shared,
                cancellation: crate::control_flag::FlagWord::with_aux(pack_node_meta(
                    level,
                    bootstrap != 0,
                    parent_charged_bytes,
                )),
                used: PaddedCounters([AtomicU64::new(bootstrap), AtomicU64::new(0)]),
            }),
        }
    }

    pub(super) fn child(
        &self,
        required: ResourceLevel,
        level: ResourceLevel,
        limit: Resources,
    ) -> Result<Self, String> {
        if self.has_accounted_root() {
            return self.child_accounted(required, level, limit);
        }
        if self.level() != required {
            return Err("resource account hierarchy must be Runtime -> tenant -> process".into());
        }
        Ok(Self::create(
            level,
            limit,
            Some(Reservation {
                account: self.clone(),
                amount: Resources::default(),
            }),
            0,
        ))
    }

    pub(super) fn child_accounted(
        &self,
        required: ResourceLevel,
        level: ResourceLevel,
        limit: Resources,
    ) -> Result<Self, String> {
        if self.level() != required {
            return Err("resource account hierarchy must be Runtime -> tenant -> process".into());
        }
        let shard_bytes = if level == ResourceLevel::Tenant {
            SHARD_TABLE_BYTES
        } else {
            0
        };
        let charge = self.reserve(Resources {
            bytes: arc_inner_bytes::<AccountNode>() + shard_bytes as u64,
            ..Resources::default()
        })?;
        Ok(Self::create(level, limit, Some(charge), 0))
    }

    pub(super) fn path(&self) -> [Option<&Self>; 3] {
        let parent = self.node.parent.as_ref();
        let root = parent.and_then(|parent| parent.node.parent.as_ref());
        [Some(self), parent, root]
    }

    pub(super) fn root(&self) -> &Self {
        self.path()
            .into_iter()
            .flatten()
            .last()
            .expect("account root")
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.node, &other.node)
    }

    pub(crate) fn same_runtime(&self, other: &Self) -> bool {
        self.root().same(other.root())
    }

    pub(crate) fn has_accounted_root(&self) -> bool {
        self.root().node.accounted_root()
    }
}

impl Reservation {
    pub fn amount(&self) -> Resources {
        self.amount
    }

    #[inline]
    pub(crate) fn account(&self) -> &ResourceAccount {
        &self.account
    }

    pub(crate) fn merge(&mut self, mut other: Self) {
        debug_assert!(self.account.same(&other.account));
        self.amount = self.amount.add_unchecked(other.amount);
        other.amount = Resources::default();
    }

    pub(crate) fn shrink_bytes(&mut self, target_bytes: u64) {
        debug_assert!(
            self.amount.processes == 0 && self.amount.messages == 0 && self.amount.requests == 0
        );
        if target_bytes < self.amount.bytes {
            let refund = self.amount.bytes - target_bytes;
            self.amount.bytes = target_bytes;
            self.account.refund_dim_all(0, refund);
        }
    }

    pub(crate) fn forward_request<T>(
        &mut self,
        target: &ResourceAccount,
        submit: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        debug_assert_eq!(self.amount.single_dimension(), Some((3, 1)));
        if self.account.same(target) {
            return submit();
        }
        // Keep the shared tenant/runtime charge and the source slot until publication succeeds.
        let tenant = self.account.node.parent.as_ref()?;
        if !target.is_child_of(tenant) || target.try_add_node(self.amount).is_err() {
            return None;
        }
        let Some(result) = submit() else {
            target.sub_node(self.amount);
            return None;
        };
        self.account.sub_node(self.amount);
        self.account = target.clone();
        Some(result)
    }

    pub fn transfer(&mut self, target: &ResourceAccount) -> Result<(), crate::RuntimeError> {
        if self.account.same(target) {
            return Ok(());
        }
        if target.is_child_of(&self.account) {
            if self.amount.is_zero() {
                self.account = target.clone();
                return Ok(());
            }
            let guard = self.amount.is_multi_dimensional().then(|| {
                target
                    .gate()
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
            });
            if let Err(exhaustion) = target.try_add_node(self.amount) {
                return Err(crate::RuntimeError::ResourceExhausted(exhaustion));
            }
            drop(guard);
            self.account = target.clone();
            return Ok(());
        }
        if self.account.is_child_of(target) {
            if !self.amount.is_zero() {
                let guard = self.amount.is_multi_dimensional().then(|| {
                    target
                        .gate()
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                });
                self.account.sub_node(self.amount);
                drop(guard);
            }
            self.account = target.clone();
            return Ok(());
        }
        if !self.account.root().same(target.root()) {
            return Err(crate::RuntimeError::Other(
                "resource transfer requires the same runtime account",
            ));
        }
        if self.amount.is_zero() {
            self.account = target.clone();
            return Ok(());
        }
        // Fast path: two sibling processes under the same tenant (the common
        // same-tenant actor-to-actor message transfer). Both share the exact
        // same tenant and runtime ancestors, so only the process-level byte
        // counters change — avoiding `path()` array scans and `gate` locks.
        if let (Some(src_parent), Some(dst_parent)) = (
            self.account.node.parent.as_ref(),
            target.node.parent.as_ref(),
        ) && src_parent.same(dst_parent)
        {
            if let Some((0, bytes)) = self.amount.single_dimension() {
                if let Err(exhaustion) = target.try_add_bytes_local(bytes) {
                    return Err(crate::RuntimeError::ResourceExhausted(exhaustion));
                }
                self.account.sub_bytes_local(bytes);
                self.account = target.clone();
                return Ok(());
            }
            let guard = self.amount.is_multi_dimensional().then(|| {
                target
                    .gate()
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
            });
            if let Err(exhaustion) = target.try_add_node(self.amount) {
                return Err(crate::RuntimeError::ResourceExhausted(exhaustion));
            }
            self.account.sub_node(self.amount);
            drop(guard);
            self.account = target.clone();
            return Ok(());
        }
        let guard = self.amount.is_multi_dimensional().then(|| {
            target
                .gate()
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        });
        let source_path = self.account.path();
        let target_path = target.path();
        for (depth, node) in target_path.iter().enumerate() {
            if let Some(node) = node {
                let shared = source_path.iter().flatten().any(|source| node.same(source));
                if !shared && let Err(exhaustion) = node.try_add_node(self.amount) {
                    for previous in target_path[..depth].iter().flatten() {
                        if !source_path
                            .iter()
                            .flatten()
                            .any(|source| previous.same(source))
                        {
                            previous.sub_node(self.amount);
                        }
                    }
                    return Err(crate::RuntimeError::ResourceExhausted(exhaustion));
                }
            }
        }
        for node in source_path.into_iter().flatten() {
            if !target_path
                .iter()
                .flatten()
                .any(|target_node| node.same(target_node))
            {
                node.sub_node(self.amount);
            }
        }
        drop(guard);
        self.account = target.clone();
        Ok(())
    }
}

impl Reservation {
    pub fn resize_bytes(&mut self, target_bytes: u64) -> Result<(), String> {
        debug_assert!(
            self.amount.processes == 0 && self.amount.messages == 0 && self.amount.requests == 0
        );
        if target_bytes > self.amount.bytes {
            let extra = self.account.reserve(Resources {
                bytes: target_bytes - self.amount.bytes,
                ..Resources::default()
            })?;
            self.merge(extra);
        } else if target_bytes < self.amount.bytes {
            self.shrink_bytes(target_bytes);
        }
        Ok(())
    }
}
