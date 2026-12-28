//! Lock-free counter operations behind `ResourceAccount`: the packed
//! bytes+messages word, the processes+requests word, and the thread-sharded
//! credit caches that keep the shared runtime and tenant accounts off cross-core
//! cache lines.

use super::*;

#[inline]
fn retained_credit(total: u64, batch: u64) -> u64 {
    if total > batch * 2 { batch } else { total }
}

impl ResourceAccount {
    #[inline]
    pub(super) fn try_add_dim_with_shard(
        &self,
        index: usize,
        delta: u64,
        shard: Option<usize>,
    ) -> Result<(), ResourceExhaustion> {
        match index {
            0 => self.try_add_packed_with_shard(delta, 0, shard),
            1 => self.try_add_processes(delta),
            2 => self.try_add_packed_with_shard(0, delta, shard),
            _ => self.try_add_requests(delta, shard),
        }
    }

    #[inline]
    pub(super) fn try_add_dim(&self, index: usize, delta: u64) -> Result<(), ResourceExhaustion> {
        self.try_add_dim_with_shard(index, delta, None)
    }

    #[inline]
    fn try_add_processes(&self, delta: u64) -> Result<(), ResourceExhaustion> {
        let counter = &self.node.used[1];
        let limit = counted_processes(self.node.limit_counts);
        if delta > COUNT_FIELD_MAX {
            return Err(ResourceExhaustion::new(
                self.level(),
                ResourceDimension::Processes,
                delta,
                limit,
                Some(counted_processes(counter.load(Ordering::Relaxed))),
            ));
        }
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            // `limit` is at most `COUNT_FIELD_MAX`, so a successful add never
            // carries into the requests half.
            let used = counted_processes(current);
            if used + delta > limit {
                return Err(ResourceExhaustion::new(
                    self.level(),
                    ResourceDimension::Processes,
                    delta,
                    limit,
                    Some(used),
                ));
            }
            match counter.compare_exchange_weak(
                current,
                current + delta,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => current = actual,
            }
        }
    }

    #[inline]
    fn try_add_requests_central(&self, delta: u64) -> Result<(), ResourceExhaustion> {
        let counter = &self.node.used[1];
        let limit = counted_requests(self.node.limit_counts);
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            let used = counted_requests(current);
            if used + delta > limit {
                return Err(ResourceExhaustion::new(
                    self.level(),
                    ResourceDimension::Requests,
                    delta,
                    limit,
                    Some(used),
                ));
            }
            match counter.compare_exchange_weak(
                current,
                current + (delta << COUNT_BITS),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => current = actual,
            }
        }
    }

    #[inline]
    fn sub_requests_central(&self, delta: u64) {
        self.node.used[1].fetch_sub(delta << COUNT_BITS, Ordering::Relaxed);
    }

    /// Counts `delta` in-flight requests. On shared `Runtime`/`Tenant` accounts the
    /// fast path draws from a thread-sharded credit cache and touches the
    /// central counter only on batch refills or exhaustion.
    #[inline]
    pub(super) fn try_add_requests(
        &self,
        delta: u64,
        index: Option<usize>,
    ) -> Result<(), ResourceExhaustion> {
        if delta > COUNT_FIELD_MAX {
            return Err(self.exhaustion(ResourceDimension::Requests, delta));
        }
        let Some(shards) = self.credits() else {
            return self.try_add_requests_central(delta);
        };
        let shard = &shards[index.unwrap_or_else(thread_credit_shard)].1;
        let mut credit = shard.load(Ordering::Relaxed);
        while credit >= delta {
            match shard.compare_exchange_weak(
                credit,
                credit - delta,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => credit = actual,
            }
        }
        if delta <= CREDIT_BATCH_REQUESTS
            && self
                .try_add_requests_central(delta + CREDIT_BATCH_REQUESTS)
                .is_ok()
        {
            self.deposit_requests_credit(shard, CREDIT_BATCH_REQUESTS);
            return Ok(());
        }
        if self.try_add_requests_central(delta).is_ok() {
            return Ok(());
        }
        // Reclaim unspent credits across all shards before declaring exhaustion.
        self.drain_credits();
        self.try_add_requests_central(delta)
    }

    #[inline]
    fn deposit_requests_credit(&self, shard: &AtomicU64, amount: u64) {
        let mut credit = shard.load(Ordering::Relaxed);
        loop {
            let total = credit + amount;
            let keep = retained_credit(total, CREDIT_BATCH_REQUESTS);
            match shard.compare_exchange_weak(credit, keep, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => {
                    if total > keep {
                        self.sub_requests_central(total - keep);
                    }
                    return;
                }
                Err(actual) => credit = actual,
            }
        }
    }

    #[inline]
    pub(super) fn sub_requests_with_shard(&self, delta: u64, shard: Option<usize>) {
        if let Some(shards) = self.credits()
            && delta <= CREDIT_MAX_REQUESTS
        {
            self.deposit_requests_credit(
                &shards[shard.unwrap_or_else(thread_credit_shard)].1,
                delta,
            );
            return;
        }
        self.sub_requests_central(delta);
    }

    #[inline]
    pub(super) fn drain_credits(&self) {
        let Some(shards) = self.credits() else {
            return;
        };
        for shard in shards.iter() {
            if shard.0.load(Ordering::Acquire) != 0 {
                let word = shard.0.swap(0, Ordering::AcqRel);
                if word != 0 {
                    self.node.used[0].fetch_sub(word, Ordering::Release);
                }
            }
            if shard.1.load(Ordering::Acquire) != 0 {
                let requests = shard.1.swap(0, Ordering::AcqRel);
                if requests != 0 {
                    self.sub_requests_central(requests);
                }
            }
        }
    }

    #[inline]
    pub(super) fn try_add_packed_delta_central(
        &self,
        bytes: u64,
        messages: u64,
        delta: u64,
    ) -> Result<(), ResourceExhaustion> {
        let counter = &self.node.used[0];
        let limit_packed = self.node.limit_packed;
        let limit_bytes = packed_bytes(limit_packed);
        let limit_messages = packed_messages(limit_packed);
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            let used_bytes = packed_bytes(current);
            let used_messages = packed_messages(current);
            if used_bytes + bytes > limit_bytes {
                return Err(ResourceExhaustion::new(
                    self.level(),
                    ResourceDimension::Bytes,
                    bytes,
                    limit_bytes,
                    Some(used_bytes),
                ));
            }
            if used_messages + messages > limit_messages {
                return Err(ResourceExhaustion::new(
                    self.level(),
                    ResourceDimension::Messages,
                    messages,
                    limit_messages,
                    Some(used_messages),
                ));
            }
            let next = current + delta;
            match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return Ok(()),
                Err(actual) => current = actual,
            }
        }
    }

    #[inline]
    fn deposit_shard_credit(&self, shard: &CreditShard, bytes: u64, messages: u64) {
        let mut current = shard.0.load(Ordering::Relaxed);
        loop {
            let total_bytes = packed_bytes(current) + bytes;
            let total_messages = packed_messages(current) + messages;
            let keep_bytes = retained_credit(total_bytes, CREDIT_BATCH_BYTES);
            let keep_messages = retained_credit(total_messages, CREDIT_BATCH_MESSAGES);
            match shard.0.compare_exchange_weak(
                current,
                packed(keep_bytes, keep_messages),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    let overflow = packed(total_bytes - keep_bytes, total_messages - keep_messages);
                    if overflow != 0 {
                        self.node.used[0].fetch_sub(overflow, Ordering::Relaxed);
                    }
                    return;
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// One CAS attempt on the shared bytes+messages word using a prevalidated,
    /// prepacked `delta`: both fields must satisfy their dimension limits for
    /// the whole add to land. On shared `Runtime`/`Tenant` accounts, fast-path
    /// reservations draw from a thread-sharded local credit cache and only
    /// touch central `used[0]` on batch refills or exhaustion.
    #[inline]
    pub(super) fn try_add_packed_delta(
        &self,
        delta: u64,
        index: Option<usize>,
    ) -> Result<(), ResourceExhaustion> {
        let bytes = packed_bytes(delta);
        let messages = packed_messages(delta);
        let Some(shards) = self.credits() else {
            return self.try_add_packed_delta_central(bytes, messages, delta);
        };
        let shard = &shards[index.unwrap_or_else(thread_credit_shard)];
        let mut current = shard.0.load(Ordering::Relaxed);
        while packed_bytes(current) >= bytes && packed_messages(current) >= messages {
            match shard.0.compare_exchange_weak(
                current,
                current - delta,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => current = actual,
            }
        }
        self.refill_packed(shard, current, delta)
    }

    #[cold]
    fn refill_packed(
        &self,
        shard: &CreditShard,
        current: u64,
        delta: u64,
    ) -> Result<(), ResourceExhaustion> {
        let bytes = packed_bytes(delta);
        let messages = packed_messages(delta);
        // Refill local shard with a bounded batch when the request itself is small.
        let refill_b = if bytes > packed_bytes(current) && bytes <= CREDIT_BATCH_BYTES {
            CREDIT_BATCH_BYTES
        } else {
            0
        };
        let refill_m = if messages > packed_messages(current) && messages <= CREDIT_BATCH_MESSAGES {
            CREDIT_BATCH_MESSAGES
        } else {
            0
        };
        if refill_b != 0 || refill_m != 0 {
            let total_b = bytes + refill_b;
            let total_m = messages + refill_m;
            if packed_delta_fits(total_b, total_m)
                && self
                    .try_add_packed_delta_central(total_b, total_m, packed(total_b, total_m))
                    .is_ok()
            {
                self.deposit_shard_credit(shard, refill_b, refill_m);
                return Ok(());
            }
        }
        if self
            .try_add_packed_delta_central(bytes, messages, delta)
            .is_ok()
        {
            return Ok(());
        }
        // Reclaim unspent credits across all shards before declaring exhaustion.
        self.drain_credits();
        self.try_add_packed_delta_central(bytes, messages, delta)
    }

    #[inline]
    pub(super) fn try_add_packed_with_shard(
        &self,
        bytes: u64,
        messages: u64,
        shard: Option<usize>,
    ) -> Result<(), ResourceExhaustion> {
        if !packed_delta_fits(bytes, messages) {
            let (dimension, requested) = if bytes > BYTES_FIELD_MAX {
                (ResourceDimension::Bytes, bytes)
            } else {
                (ResourceDimension::Messages, messages)
            };
            return Err(self.exhaustion(dimension, requested));
        }
        self.try_add_packed_delta(packed(bytes, messages), shard)
    }

    #[inline]
    pub(super) fn try_add_packed(
        &self,
        bytes: u64,
        messages: u64,
    ) -> Result<(), ResourceExhaustion> {
        self.try_add_packed_with_shard(bytes, messages, None)
    }

    #[inline]
    pub(super) fn sub_dim_with_shard(&self, index: usize, delta: u64, shard: Option<usize>) {
        match index {
            0 => self.sub_packed_with_shard(delta, 0, shard),
            1 => {
                self.node.used[1].fetch_sub(delta, Ordering::Relaxed);
            }
            2 => self.sub_packed_with_shard(0, delta, shard),
            _ => self.sub_requests_with_shard(delta, shard),
        }
    }

    #[inline]
    pub(super) fn sub_dim(&self, index: usize, delta: u64) {
        self.sub_dim_with_shard(index, delta, None);
    }

    #[inline]
    pub(super) fn sub_packed_with_shard(&self, bytes: u64, messages: u64, shard: Option<usize>) {
        if let Some(shards) = self.credits()
            && bytes <= CREDIT_MAX_BYTES
            && messages <= CREDIT_MAX_MESSAGES
        {
            let shard = &shards[shard.unwrap_or_else(thread_credit_shard)];
            self.deposit_shard_credit(shard, bytes, messages);
            return;
        }
        self.node.used[0].fetch_sub(packed(bytes, messages), Ordering::Relaxed);
    }

    #[inline]
    pub(super) fn sub_packed(&self, bytes: u64, messages: u64) {
        self.sub_packed_with_shard(bytes, messages, None);
    }
}
