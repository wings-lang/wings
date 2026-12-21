use super::*;

fn admit(
    account: &ResourceAccount,
    buffer: &mut Vec<u8>,
    charge: &mut Option<wings_runtime::Reservation>,
    additional: usize,
    limit: usize,
) -> bool {
    let needed = buffer.len().saturating_add(additional);
    if needed > limit {
        return false;
    }
    if needed <= buffer.capacity() {
        return true;
    }
    let target = needed.next_power_of_two().min(limit);
    let (mut next, mut reservation) = match reserve_vec(account, target) {
        Ok(pair) => pair,
        Err(_) if target != needed => match reserve_vec(account, needed) {
            Ok(pair) => pair,
            Err(_) => return false,
        },
        Err(_) => return false,
    };
    if next.capacity() > limit || reservation.resize_bytes(next.capacity() as u64).is_err() {
        return false;
    }
    next.extend_from_slice(buffer);
    *buffer = next;
    *charge = Some(reservation);
    true
}

impl ReactorConn {
    pub(in crate::cli::serve) fn append_input(&mut self, bytes: &[u8], limit: usize) -> bool {
        if self.read_pos != 0 && self.read_buf.len() + bytes.len() > self.read_buf.capacity() {
            self.read_buf.copy_within(self.read_pos.., 0);
            self.read_buf.truncate(self.unconsumed_len());
            self.read_pos = 0;
        }
        if !admit(
            &self.account,
            &mut self.read_buf,
            &mut self.read_charge,
            bytes.len(),
            limit,
        ) {
            return false;
        }
        self.read_buf.extend_from_slice(bytes);
        true
    }

    pub(in crate::cli::serve) fn queue_bytes(&mut self, head: &[u8], body: &[u8]) {
        if !admit(
            &self.account,
            &mut self.write_buf,
            &mut self.write_charge,
            head.len().saturating_add(body.len()),
            MAX_REACTOR_WRITE_BUF_BYTES,
        ) {
            self.close_after_write = true;
            return;
        }
        self.write_buf.extend_from_slice(head);
        self.write_buf.extend_from_slice(body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_covers_overlap_and_rolls_back_without_changing_bytes() {
        let account = ResourceAccount::runtime(Resources {
            bytes: 13,
            ..Resources::default()
        });
        let mut buffer = Vec::new();
        let mut charge = None;
        assert!(admit(&account, &mut buffer, &mut charge, 4, 16));
        buffer.extend_from_slice(b"abcd");
        assert!(!admit(&account, &mut buffer, &mut charge, 10, 16));
        assert!(!admit(&account, &mut buffer, &mut charge, 10, 12));
        assert_eq!(buffer.capacity(), 4);
        assert_eq!(account.used().bytes, 4);
        assert!(admit(&account, &mut buffer, &mut charge, 5, 16));
        assert_eq!(buffer.capacity(), 9);
        assert_eq!(account.used().bytes, 9);
        assert_eq!(buffer, b"abcd");
        drop((buffer, charge));
        assert_eq!(account.used().bytes, 0);
    }
}
