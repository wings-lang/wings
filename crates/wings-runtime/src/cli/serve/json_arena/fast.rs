use super::*;

impl JsonScratch {
    #[inline]
    pub(super) fn try_parse_fast_route_body(&mut self, trimmed: &[u8]) -> Option<u32> {
        if trimmed.is_empty() || trimmed == b"[]" || trimmed == b"{}" {
            return Some(0);
        }
        self.try_parse_fast_int_array(trimmed)
    }

    #[inline]
    fn try_parse_fast_int_array(&mut self, input: &[u8]) -> Option<u32> {
        if input.len() < 3 || input[0] != b'[' || input[input.len() - 1] != b']' {
            return None;
        }
        let mut i = 1usize;
        let end = input.len() - 1;
        let mut count = 0u32;
        while i < end {
            while i < end && input[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= end {
                self.items.clear();
                return None;
            }
            let neg = if input[i] == b'-' {
                i += 1;
                true
            } else {
                false
            };
            if i >= end || !input[i].is_ascii_digit() {
                self.items.clear();
                return None;
            }
            if input[i] == b'0' && i + 1 < end && input[i + 1].is_ascii_digit() {
                self.items.clear();
                return None;
            }
            let mut mag = 0u64;
            while i < end && input[i].is_ascii_digit() {
                let digit = u64::from(input[i] - b'0');
                mag = match mag.checked_mul(10).and_then(|v| v.checked_add(digit)) {
                    Some(v) => v,
                    None => {
                        self.items.clear();
                        return None;
                    }
                };
                i += 1;
            }
            let node = if neg {
                if mag == (i64::MAX as u64) + 1 {
                    JNode::Int(i64::MIN)
                } else if mag <= i64::MAX as u64 {
                    JNode::Int(-(mag as i64))
                } else {
                    self.items.clear();
                    return None;
                }
            } else if mag <= i64::MAX as u64 {
                JNode::Int(mag as i64)
            } else {
                JNode::Uint(mag)
            };
            self.items.push(node);
            count += 1;
            if count > 4 {
                self.items.clear();
                return None;
            }
            while i < end && input[i].is_ascii_whitespace() {
                i += 1;
            }
            if i == end {
                break;
            }
            if input[i] != b',' {
                self.items.clear();
                return None;
            }
            i += 1;
        }
        (count > 0).then_some(count)
    }
}
