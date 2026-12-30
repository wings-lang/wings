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

    #[cfg(test)]
    pub(super) fn new_for_test(account: ResourceAccount) -> Self {
        Self {
            context: None,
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

    pub(super) fn exhausted(&mut self) {
        self.error = Some(STATUS_HEAP_EXHAUSTED);
    }

    pub(super) fn reserve_bytes(&mut self, bytes: u64) -> Result<Option<crate::Reservation>, ()> {
        let Some(account) = self.account.as_ref() else {
            return Ok(None);
        };
        match account.reserve_bytes(bytes) {
            Ok(charge) => Ok(Some(charge)),
            Err(_) => {
                self.exhausted();
                Err(())
            }
        }
    }
}

/// Growable temporary buffer whose capacity is admitted through `JsonWork`'s
/// `Process -> Tenant -> Runtime` account before allocation and refunded on drop.
pub(super) struct AccountedVec<T> {
    data: Vec<T>,
    charge: Option<crate::Reservation>,
}

impl<T> Default for AccountedVec<T> {
    fn default() -> Self {
        Self {
            data: Vec::new(),
            charge: None,
        }
    }
}

impl<T> AccountedVec<T> {
    pub(super) fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.data.len()
    }

    #[inline]
    pub(super) fn as_slice(&self) -> &[T] {
        &self.data
    }

    #[inline]
    pub(super) fn truncate(&mut self, len: usize) {
        self.data.truncate(len);
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn into_vec(self) -> Vec<T> {
        self.data
    }

    #[inline]
    pub(super) fn into_parts(self) -> (Vec<T>, Option<crate::Reservation>) {
        (self.data, self.charge)
    }

    pub(super) fn reserve_for(
        &mut self,
        additional: usize,
        max_len: usize,
        work: &mut JsonWork<'_>,
    ) -> Result<(), ()> {
        let needed = self.data.len().checked_add(additional).ok_or(())?;
        if needed > max_len {
            return Err(());
        }
        let old_cap = self.data.capacity();
        if needed <= old_cap {
            return Ok(());
        }
        let desired = old_cap.saturating_mul(2).max(needed).max(64).min(max_len);
        let elem = size_of::<T>();
        let desired_delta = desired.saturating_sub(old_cap).saturating_mul(elem) as u64;
        let (target, delta_charge) = match work.account.as_ref() {
            Some(account) => match account.reserve_bytes(desired_delta) {
                Ok(charge) => (desired, Some(charge)),
                Err(_) if desired > needed => {
                    let min_delta = needed.saturating_sub(old_cap).saturating_mul(elem) as u64;
                    match account.reserve_bytes(min_delta) {
                        Ok(charge) => (needed, Some(charge)),
                        Err(_) => {
                            work.exhausted();
                            return Err(());
                        }
                    }
                }
                Err(_) => {
                    work.exhausted();
                    return Err(());
                }
            },
            None => (desired, None),
        };
        if self
            .data
            .try_reserve_exact(target - self.data.len())
            .is_err()
        {
            work.exhausted();
            return Err(());
        }
        let actual_cap = self.data.capacity();
        if let Some(mut charge) = delta_charge {
            if actual_cap > target {
                let extra = actual_cap.saturating_sub(target).saturating_mul(elem) as u64;
                if let Some(extra_charge) = work.reserve_bytes(extra)? {
                    charge.merge(extra_charge);
                }
            }
            match &mut self.charge {
                Some(existing) => existing.merge(charge),
                None => self.charge = Some(charge),
            }
        }
        Ok(())
    }

    pub(super) fn push(
        &mut self,
        value: T,
        max_len: usize,
        work: &mut JsonWork<'_>,
    ) -> Result<(), ()> {
        self.reserve_for(1, max_len, work)?;
        self.data.push(value);
        Ok(())
    }
}

impl<T: Copy> AccountedVec<T> {
    pub(super) fn extend_from_slice(
        &mut self,
        slice: &[T],
        max_len: usize,
        work: &mut JsonWork<'_>,
    ) -> Result<(), ()> {
        if slice.is_empty() {
            return Ok(());
        }
        self.reserve_for(slice.len(), max_len, work)?;
        self.data.extend_from_slice(slice);
        Ok(())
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

pub(super) fn escape_single_utf8<'a>(raw: &'a [u8], buf: &'a mut [u8; 6]) -> &'a [u8] {
    if raw.len() == 1 {
        let byte = raw[0];
        match byte {
            b'"' => return b"\\\"",
            b'\\' => return b"\\\\",
            b'\n' => return b"\\n",
            b'\r' => return b"\\r",
            b'\t' => return b"\\t",
            8 => return b"\\b",
            12 => return b"\\f",
            0x00..=0x1F => {
                buf[..4].copy_from_slice(b"\\u00");
                buf[4] = b"0123456789abcdef"[usize::from(byte >> 4)];
                buf[5] = b"0123456789abcdef"[usize::from(byte & 0xF)];
                return buf;
            }
            _ => {}
        }
    }
    raw
}

/// Returns the exact canonical byte length produced by `escape_into`.
pub(super) fn escaped_len(raw: &[u8]) -> usize {
    let mut len = raw.len() + 2;
    for &byte in raw {
        match byte {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 8 | 12 => len += 1,
            0x00..=0x1F => len += 5,
            _ => {}
        }
    }
    len
}

/// Escapes raw bytes into a minimal JSON string literal appended to `out`.
pub(super) fn escape_into(
    out: &mut Vec<u8>,
    raw: &[u8],
    work: &mut JsonWork<'_>,
) -> Result<(), ()> {
    out.push(b'"');
    for (index, chunk) in raw.chunks(256).enumerate() {
        if index != 0 {
            work.checkpoint()?;
        }
        escape_chunk(out, chunk);
    }
    out.push(b'"');
    Ok(())
}

fn escape_chunk(out: &mut Vec<u8>, raw: &[u8]) {
    let mut start = 0;
    for (i, &byte) in raw.iter().enumerate() {
        let escaped: Option<&[u8]> = match byte {
            b'"' => Some(b"\\\""),
            b'\\' => Some(b"\\\\"),
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            b'\t' => Some(b"\\t"),
            8 => Some(b"\\b"),
            12 => Some(b"\\f"),
            0x00..=0x1F => None,
            _ => continue,
        };
        if i > start {
            out.extend_from_slice(&raw[start..i]);
        }
        if let Some(seq) = escaped {
            out.extend_from_slice(seq);
        } else {
            out.extend_from_slice(b"\\u00");
            out.push(b"0123456789abcdef"[usize::from(byte >> 4)]);
            out.push(b"0123456789abcdef"[usize::from(byte & 0xF)]);
        }
        start = i + 1;
    }
    if start < raw.len() {
        out.extend_from_slice(&raw[start..]);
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
