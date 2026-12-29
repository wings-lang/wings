use super::*;

impl WriteQueue {
    fn append(&mut self, account: &ResourceAccount, data: &[u8]) -> Result<(), HostcallError> {
        let needed = self.pending_len() + data.len();
        if needed > self.buf.capacity() {
            let before_cap = self.buf.capacity();
            let mut extra = reserve(account, needed - before_cap)?;
            self.buf
                .try_reserve_exact(data.len())
                .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
            let overrun = self.buf.capacity().saturating_sub(needed);
            if overrun > 0 {
                extra.merge(reserve(account, overrun)?);
            }
            match &mut self._charge {
                Some(charge) => charge.merge(extra),
                None => self._charge = Some(extra),
            }
        }
        self.buf.extend(data.iter().copied());
        Ok(())
    }
}

#[test]
fn wrapped_writes_preserve_order_and_refund_capacity() {
    let account = ResourceAccount::runtime(Resources {
        bytes: 1024,
        ..Resources::default()
    });
    let before = account.used();
    let mut queue = WriteQueue::default();
    queue.append(&account, b"abcdefgh").unwrap();
    let charged = account.used();
    queue.buf.drain(..6);
    queue.append(&account, b"ijklmn").unwrap();
    assert_eq!(queue.buf, b"ghijklmn");
    assert_eq!(account.used(), charged);
    queue.append(&account, b"op").unwrap();
    assert_eq!(queue.buf, b"ghijklmnop");
    drop(queue);
    assert_eq!(account.used(), before);
}

#[test]
fn append_charge_tracks_actual_capacity_across_growth_and_release() {
    let account = ResourceAccount::runtime(Resources {
        bytes: 1 << 20,
        ..Resources::default()
    });
    let before = account.used();
    let mut queue = WriteQueue::default();
    queue.append(&account, b"abcdefgh").unwrap();
    assert_eq!(account.used().bytes, queue.buf.capacity() as u64);
    queue.buf.drain(..6);
    queue.append(&account, &[b'x'; 20]).unwrap();
    assert_eq!(account.used().bytes, queue.buf.capacity() as u64);
    queue.append(&account, b"y").unwrap();
    assert_eq!(account.used().bytes, queue.buf.capacity() as u64);
    drop(queue);
    assert_eq!(account.used(), before);
}

impl ConnEntry {
    fn write_now(&self, data: &[u8]) -> io::Result<usize> {
        match self.stream.try_write(data) {
            Ok(0) => Err(io::ErrorKind::WriteZero.into()),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(0),
            result => result,
        }
    }

    fn flush_pending(&self) -> io::Result<bool> {
        let mut queue = self
            .write_queue
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        while queue.pending_len() > 0 {
            let written = self.write_now(queue.buf.as_slices().0)?;
            if written == 0 {
                break;
            }
            queue.buf.drain(..written);
        }
        if queue.pending_len() <= WRITE_QUEUE_LIMIT / 2 {
            self.writable_notify.notify_waiters();
        }
        if queue.pending_len() != 0 {
            return Ok(false);
        }
        *queue = WriteQueue::default();
        Ok(true)
    }

    async fn drain(self: Arc<Self>) {
        loop {
            let closed = self.closed_notify.notified();
            if self.is_closed() {
                return;
            }
            tokio::select! {
                biased;
                _ = closed => return,
                ready = self.stream.writable() => match ready.and_then(|_| self.flush_pending()) {
                    Ok(false) => continue,
                    Ok(true) => return,
                    Err(_) => {
                        self.mark_closed();
                        return;
                    }
                }
            }
        }
    }

    pub(super) fn submit_write(
        self: &Arc<Self>,
        account: &ResourceAccount,
        data: &[u8],
    ) -> Result<u8, HostcallError> {
        self.submit_write_on(&tokio::runtime::Handle::current(), account, data)
    }

    pub(super) fn submit_write_on(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        account: &ResourceAccount,
        data: &[u8],
    ) -> Result<u8, HostcallError> {
        let mut queue = self
            .write_queue
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if self.is_closed() {
            return Ok(STATUS_DISCONNECTED);
        }
        if data.len() > WRITE_QUEUE_LIMIT - queue.pending_len() {
            return Ok(STATUS_WOULD_BLOCK);
        }
        if queue.pending_len() != 0 {
            queue.append(account, data)?;
            return Ok(STATUS_OK);
        }
        if data.is_empty() {
            return Ok(STATUS_OK);
        }
        let written = match self.write_now(data) {
            Ok(count) => count,
            Err(_) => {
                drop(queue);
                self.mark_closed();
                return Ok(STATUS_DISCONNECTED);
            }
        };
        if written != data.len() {
            if let Err(err) = queue.append(account, &data[written..]) {
                drop(queue);
                if written != 0 {
                    self.mark_closed();
                }
                return Err(err);
            }
            rt.spawn(self.clone().drain());
        }
        Ok(STATUS_OK)
    }

    pub(super) async fn wait_writable(&self) -> u8 {
        loop {
            let writable = self.writable_notify.notified();
            if self.is_closed() {
                return STATUS_DISCONNECTED;
            }
            let pending = self
                .write_queue
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .pending_len();
            if pending <= WRITE_QUEUE_LIMIT / 2 {
                return STATUS_OK;
            }
            writable.await;
        }
    }
}
