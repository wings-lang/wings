use super::*;

impl ReplyTable {
    pub(super) fn claim_free_slot(&self) -> Result<Option<usize>, crate::RuntimeError> {
        let words = self.free.len();
        let start = if words > 1 {
            thread_reply_shard() % words
        } else {
            0
        };
        let mut denied = None;
        for offset in 0..words {
            let word_index = (start + offset) % words;
            let word = &self.free[word_index];
            let mut current = word.load(Ordering::Acquire);
            if denied.is_some()
                && (word_index + 1) * 64 <= self.slots.len()
                && self.slots.get(word_index * 64).is_none()
            {
                continue;
            }
            while current != 0 {
                let bit = current.trailing_zeros() as usize;
                let mask = 1u64 << bit;
                match word.compare_exchange_weak(
                    current,
                    current & !mask,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        let index = word_index * 64 + bit;
                        if let Err(error) = self.slots.ensure(index) {
                            self.release_free_slot(index);
                            denied = Some(error);
                            break;
                        }
                        return Ok(Some(index));
                    }
                    Err(actual) => current = actual,
                }
            }
        }
        denied.map_or(Ok(None), Err)
    }

    pub(super) fn release_free_slot(&self, index: usize) {
        self.free[index / 64].fetch_or(1u64 << (index % 64), Ordering::Release);
    }

    /// Approximate count of occupied external ingress reply slots.
    pub(crate) fn active_count(&self) -> usize {
        let free: usize = self
            .free
            .iter()
            .map(|word| word.load(Ordering::Relaxed).count_ones() as usize)
            .sum();
        self.slots.len().saturating_sub(free)
    }
}
