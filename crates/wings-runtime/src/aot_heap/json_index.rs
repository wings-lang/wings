use super::{ResourceAccount, STATUS_HEAP_EXHAUSTED, ScalarContext};
use std::hash::{BuildHasher, RandomState};

#[derive(Default)]
pub(super) struct JsonWork<'a> {
    context: Option<&'a mut ScalarContext>,
    account: Option<ResourceAccount>,
    error: Option<u32>,
    next_poll: usize,
}

impl<'a> JsonWork<'a> {
    pub(super) fn new(context: &'a mut ScalarContext, account: ResourceAccount) -> Self {
        Self {
            context: Some(context),
            account: Some(account),
            error: None,
            next_poll: 0,
        }
    }

    #[inline]
    pub(super) fn scan(&mut self, offset: usize) -> Option<()> {
        if offset >= self.next_poll || offset.saturating_add(256) < self.next_poll {
            self.checkpoint().ok()?;
            self.next_poll = offset + 256;
        }
        Some(())
    }

    pub(super) fn checkpoint(&mut self) -> Result<(), ()> {
        if self.error.is_some() {
            return Err(());
        }
        if let Some(context) = &mut self.context {
            crate::execution::runtime_checkpoint(context, true).map_err(|status| {
                self.error = Some(status);
            })?;
        }
        Ok(())
    }

    pub(super) fn finish<T>(self, result: T) -> Result<T, u32> {
        match self.error {
            Some(status) => Err(status),
            None => Ok(result),
        }
    }

    fn exhausted(&mut self) {
        self.error = Some(STATUS_HEAP_EXHAUSTED);
    }
}

#[derive(Clone, Copy, Default)]
struct KeySpan {
    start: u32,
    end: u32,
}

impl KeySpan {
    fn bytes(self, document: &[u8]) -> &[u8] {
        &document[self.start as usize..self.end as usize]
    }
}

const INLINE: usize = 8;

#[derive(Default)]
pub(super) struct ObjectKeys {
    small: [KeySpan; INLINE],
    count: usize,
    index: Option<Index>,
}

struct Index {
    slots: Vec<KeySpan>,
    hash: RandomState,
    _charge: Option<crate::Reservation>,
}

impl Index {
    fn new(capacity: usize, work: &mut JsonWork<'_>) -> Result<Self, ()> {
        let bytes = capacity * size_of::<KeySpan>();
        let charge = work
            .account
            .as_ref()
            .map(|account| account.reserve_bytes(bytes as u64))
            .transpose()
            .map_err(|_| work.exhausted())?;
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(capacity)
            .map_err(|_| work.exhausted())?;
        slots.resize(capacity, KeySpan::default());
        Ok(Self {
            slots,
            hash: RandomState::new(),
            _charge: charge,
        })
    }

    fn insert(
        &mut self,
        key: KeySpan,
        document: &[u8],
        work: &mut JsonWork<'_>,
    ) -> Result<bool, ()> {
        let bytes = key.bytes(document);
        let mask = self.slots.len() - 1;
        let mut offset = self.hash.hash_one(bytes) as usize & mask;
        for probes in 0..self.slots.len() {
            if probes != 0 && probes % 32 == 0 {
                work.checkpoint()?;
            }
            let slot = &mut self.slots[offset];
            if slot.end == 0 {
                *slot = key;
                return Ok(true);
            }
            if slot.bytes(document) == bytes {
                return Ok(false);
            }
            offset = (offset + 1) & mask;
        }
        work.exhausted();
        Err(())
    }
}

impl ObjectKeys {
    pub(super) fn insert(
        &mut self,
        document: &[u8],
        start: usize,
        work: &mut JsonWork<'_>,
    ) -> Result<bool, ()> {
        let key = KeySpan {
            start: start as u32,
            end: document.len() as u32,
        };
        if self.count < INLINE {
            if self.small[..self.count]
                .iter()
                .any(|span| span.bytes(document) == key.bytes(document))
            {
                return Ok(false);
            }
            self.small[self.count] = key;
            self.count += 1;
            return Ok(true);
        }
        let old = self
            .index
            .as_ref()
            .map_or(&self.small[..], |index| &index.slots);
        if self.count * 2 >= old.len() {
            let mut next = Index::new(self.count * 4, work)?;
            for chunk in old.chunks(64) {
                work.checkpoint()?;
                for slot in chunk.iter().filter(|slot| slot.end != 0) {
                    next.insert(*slot, document, work)?;
                }
            }
            self.index = Some(next);
        }
        let index = self.index.as_mut().ok_or(())?;
        let inserted = index.insert(key, document, work)?;
        self.count += usize::from(inserted);
        Ok(inserted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Resources;

    #[test]
    fn promotion_and_growth_hold_both_tables_until_publication() {
        let account = ResourceAccount::runtime(Resources {
            bytes: 512,
            ..Resources::default()
        });
        let mut work = JsonWork {
            account: Some(account.clone()),
            ..JsonWork::default()
        };
        let mut keys = ObjectKeys::default();
        let mut document = Vec::new();
        for index in 0..16 {
            document.push(index);
            assert_eq!(keys.insert(&document, index as usize, &mut work), Ok(true));
            assert_eq!(account.used().bytes, if index < 8 { 0 } else { 256 });
        }
        document.push(16);
        assert!(keys.insert(&document, 16, &mut work).is_err());
        assert_eq!(work.finish(()), Err(STATUS_HEAP_EXHAUSTED));
        drop(keys);
        assert_eq!(account.used().bytes, 0);
    }
}
