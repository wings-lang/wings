use std::sync::Arc;

#[cfg(test)]
use super::MAX_MESSAGE_BYTES;
use super::{BytePayload, ListPayload, SharedSegment};
use crate::ResourceAccount;

impl BytePayload {
    pub(crate) fn clone_accounted(
        &self,
        account: &ResourceAccount,
        max_bytes: usize,
    ) -> Result<Self, String> {
        if self.is_trivially_empty() {
            return Ok(Self::default());
        }
        if self.completion || self.reply.is_some() || self.record_reply.is_some() {
            return Err("completion byte payload cannot be cloned for initialization".into());
        }
        if let Some(shared) = &self.shared {
            return Self::from_shared_with_meta_bounded(
                account,
                self.mask,
                self.string_mask,
                self.shared_mask,
                Arc::clone(shared),
                self.char_len,
                max_bytes,
            );
        }
        if let Some(segments) = &self.shared_segments {
            let mut cloned_segs = Vec::new();
            cloned_segs
                .try_reserve_exact(segments.len())
                .map_err(|_| "init shared segment allocation failed")?;
            cloned_segs.extend_from_slice(segments);
            let mut payload = Self::from_mixed_segments_bounded(
                account,
                self.mask,
                self.string_mask,
                self.shared_mask,
                self.data.len(),
                cloned_segs.into_boxed_slice(),
                max_bytes,
            )?;
            payload.data.extend_from_slice(&self.data);
            return Ok(payload);
        }
        let mut payload = Self::new_bounded(account, self.mask, self.data.len(), max_bytes)
            .map_err(String::from)?;
        payload.string_mask = self.string_mask;
        payload.validated_utf8_mask = self.validated_utf8_mask;
        payload.char_len = self.char_len;
        payload.data.extend_from_slice(&self.data);
        Ok(payload)
    }

    #[cfg(test)]
    pub(crate) fn valid(&self, arguments: &[i64], expected_mask: u64) -> bool {
        self.valid_with_limit(arguments, expected_mask, MAX_MESSAGE_BYTES)
    }

    pub(crate) fn valid_with_limit(
        &self,
        arguments: &[i64],
        expected_mask: u64,
        max_bytes: usize,
    ) -> bool {
        if arguments.len() > 64
            || self.mask != expected_mask
            || (self.string_mask & !self.mask) != 0
            || (self.shared_mask & !self.mask) != 0
            || (self.validated_utf8_mask & !self.string_mask) != 0
            || self.data.capacity() != self.data.len()
            || (arguments.len() < 64 && self.mask >> arguments.len() != 0)
        {
            return false;
        }
        if self.completion {
            if !self.data.is_empty()
                || self.shared.is_some()
                || self.shared_segments.is_some()
                || self.charge.is_some()
            {
                return false;
            }
            let (reply_args, reply_mask, reply_string_mask, reply_shared_mask) = if let Some(ctx) =
                &self.context
            {
                let offset = usize::from(self.context_offset);
                if offset > arguments.len() || offset >= 64 {
                    return false;
                }
                if !ctx.valid_with_limit(&arguments[offset..], expected_mask >> offset, max_bytes) {
                    return false;
                }
                let low = (1u64 << offset) - 1;
                if (self.string_mask >> offset) != ctx.string_mask
                    || (self.shared_mask >> offset) != ctx.shared_mask
                {
                    return false;
                }
                (
                    &arguments[..offset],
                    self.mask & low,
                    self.string_mask & low,
                    self.shared_mask & low,
                )
            } else {
                (arguments, self.mask, self.string_mask, self.shared_mask)
            };
            if let Some(reply) = &self.reply {
                if self.record_reply.is_some()
                    || reply_mask != 4
                    || reply_shared_mask != 0
                    || !matches!(reply_string_mask, 0 | 4)
                    || reply.as_slice().len() > max_bytes
                {
                    return false;
                }
                let Some(&arg2) = reply_args.get(2) else {
                    return false;
                };
                return ListPayload::segment(arg2) == (0, reply.as_slice().len());
            }
            if let Some(rec) = &self.record_reply {
                if reply_mask != rec.bytes_mask() << 2
                    || reply_string_mask != rec.string_mask() << 2
                    || reply_shared_mask != rec.shared_mask() << 2
                    || reply_args.len() < 2
                {
                    return false;
                }
                return rec.payload_bytes().valid_with_limit(
                    &reply_args[2..],
                    rec.bytes_mask(),
                    max_bytes,
                );
            }
            if reply_shared_mask != 0 {
                return false;
            }
            for (index, &argument) in reply_args.iter().enumerate() {
                if (reply_mask & (1u64 << index)) != 0 && ListPayload::segment(argument) != (0, 0) {
                    return false;
                }
            }
            return true;
        }
        if self.reply.is_some() || self.record_reply.is_some() || self.context.is_some() {
            return false;
        }
        match (
            self.shared_mask.count_ones(),
            &self.shared,
            &self.shared_segments,
        ) {
            (0, None, None) => {}
            (1, Some(_), None) if self.data.is_empty() => {}
            (n, None, Some(segs)) if n >= 1 && segs.len() == n as usize => {}
            _ => return false,
        }
        let mut inline_cursor = 0usize;
        let mut unique_ptrs = [0usize; 64];
        let mut unique_len = 0usize;
        let mut shared_total = 0usize;
        for (index, &argument) in arguments.iter().enumerate() {
            let bit = 1u64 << index;
            if (self.mask & bit) == 0 {
                continue;
            }
            let (start, length) = ListPayload::segment(argument);
            if (self.shared_mask & bit) != 0 {
                let Some((arc, _)) = self.shared_entry_at(index) else {
                    return false;
                };
                if start != 0 || length != arc.len() {
                    return false;
                }
                let ptr = Arc::as_ptr(arc) as *const () as usize;
                if !unique_ptrs[..unique_len].contains(&ptr) {
                    let Some(next) = shared_total.checked_add(length) else {
                        return false;
                    };
                    shared_total = next;
                    if unique_len < unique_ptrs.len() {
                        unique_ptrs[unique_len] = ptr;
                        unique_len += 1;
                    }
                }
            } else {
                if start != inline_cursor || length > self.data.len().saturating_sub(inline_cursor)
                {
                    return false;
                }
                inline_cursor += length;
            }
        }
        if inline_cursor != self.data.len() {
            return false;
        }
        let Some(total_bytes) = inline_cursor
            .checked_add(shared_total)
            .filter(|&total| total <= max_bytes)
        else {
            return false;
        };
        if self.envelope_charged {
            self.charge.is_none()
        } else {
            self.charge.as_ref().map(|charge| charge.amount().bytes)
                == (self.mask != 0).then_some(total_bytes as u64)
        }
    }

    pub(super) fn unique_shared_bytes(segments: &[SharedSegment]) -> usize {
        let mut unique_ptrs = [0usize; 64];
        let mut unique_len = 0usize;
        let mut shared_bytes = 0usize;
        for segment in segments {
            let ptr = Arc::as_ptr(&segment.data) as *const () as usize;
            if unique_ptrs[..unique_len].contains(&ptr) {
                continue;
            }
            shared_bytes += segment.data.len();
            if unique_len < unique_ptrs.len() {
                unique_ptrs[unique_len] = ptr;
                unique_len += 1;
            }
        }
        shared_bytes
    }
}
