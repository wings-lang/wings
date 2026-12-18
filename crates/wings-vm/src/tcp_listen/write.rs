use super::*;

impl WriteQueue {
    fn append(&mut self, account: &ResourceAccount, data: &[u8]) -> Result<(), HostcallError> {
        let pending = self.pending_len();
        if self.offset != 0 {
            self.buf.copy_within(self.offset.., 0);
            self.buf.truncate(pending);
            self.offset = 0;
        }
        let needed = pending + data.len();
        if needed > self.buf.capacity() {
            let extra = reserve(account, needed - self.buf.capacity())?;
            self.buf
                .try_reserve_exact(data.len())
                .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
            match &mut self._charge {
                Some(charge) => charge.merge(extra),
                None => self._charge = Some(extra),
            }
        }
        self.buf.extend_from_slice(data);
        Ok(())
    }
}

impl ConnEntry {
    fn write_now(&self, data: &[u8]) -> io::Result<usize> {
        match self.write_half.try_write(data) {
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
            let written = self.write_now(&queue.buf[queue.offset..])?;
            if written == 0 {
                break;
            }
            queue.offset += written;
        }
        if queue.pending_len() <= WRITE_QUEUE_LIMIT / 2 {
            self.writable_notify.notify_waiters();
        }
        if queue.pending_len() != 0 {
            return Ok(false);
        }
        queue.buf = Vec::new();
        queue._charge = None;
        queue.offset = 0;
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
                ready = self.write_half.writable() => match ready.and_then(|_| self.flush_pending()) {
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
