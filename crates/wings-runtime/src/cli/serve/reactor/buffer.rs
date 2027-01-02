use super::json_arena::JsonScratch;
use super::*;

pub(in crate::cli::serve) struct CachedHandler {
    pub(in crate::cli::serve) module_ptr: usize,
    pub(in crate::cli::serve) name: [u8; 64],
    pub(in crate::cli::serve) len: usize,
    pub(in crate::cli::serve) id: wings_runtime::HandlerId,
}

#[derive(Default)]
pub(in crate::cli::serve) struct ReactorBuffers {
    pub(in crate::cli::serve) post_head: Option<http::PostHead>,
    pub(in crate::cli::serve) cached_handler: Option<CachedHandler>,
    pub(in crate::cli::serve) json: JsonScratch,
    pub(in crate::cli::serve) byte_args: Vec<u8>,
    pub(in crate::cli::serve) out: Vec<u8>,
}

impl ReactorBuffers {
    pub(in crate::cli::serve) fn resolve_handler<'a>(
        &'a mut self,
        module: &ScalarModule,
        name: &str,
        allowlist: RpcAllowlist,
    ) -> Result<&'a wings_runtime::HandlerId, RpcError> {
        let module_ptr = std::ptr::from_ref(module.manifest()) as usize;
        let name_bytes = name.as_bytes();
        if let Some(ref cached) = self.cached_handler
            && cached.module_ptr == module_ptr
            && cached.len == name_bytes.len()
            && &cached.name[..cached.len] == name_bytes
        {
            return Ok(&self.cached_handler.as_ref().unwrap().id);
        }
        if !wings_artifact::valid_name(name) {
            return Err(RpcError::BadRequest("invalid handler name".into()));
        }
        let id = module
            .handler(name)
            .map_err(|_| RpcError::UnknownHandler(name.to_string()))?;
        if !allowlist.allows(id.index) {
            return Err(RpcError::UnknownHandler(name.to_string()));
        }
        if name_bytes.len() <= 64 {
            let mut buf = [0u8; 64];
            buf[..name_bytes.len()].copy_from_slice(name_bytes);
            self.cached_handler = Some(CachedHandler {
                module_ptr,
                name: buf,
                len: name_bytes.len(),
                id,
            });
            return Ok(&self.cached_handler.as_ref().unwrap().id);
        }
        self.cached_handler = Some(CachedHandler {
            module_ptr: 0,
            name: [0; 64],
            len: 0,
            id,
        });
        Ok(&self.cached_handler.as_ref().unwrap().id)
    }

    #[inline]
    pub(super) fn shrink_if_oversized(&mut self) {
        if self.byte_args.capacity() > REACTOR_BUFFER_SHRINK_THRESHOLD {
            self.byte_args.clear();
            self.byte_args.shrink_to(REACTOR_BUFFER_SHRINK_THRESHOLD);
        }
        if self.out.capacity() > REACTOR_BUFFER_SHRINK_THRESHOLD {
            self.out.clear();
            self.out.shrink_to(REACTOR_BUFFER_SHRINK_THRESHOLD);
        }
    }
}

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
            let pos = self.read_pos as usize;
            self.read_buf.copy_within(pos.., 0);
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
        let limit = self.max_write_buf();
        if !admit(
            &self.account,
            &mut self.write_buf,
            &mut self.write_charge,
            head.len().saturating_add(body.len()),
            limit,
        ) {
            self.set_close_after_write(true);
            return;
        }
        self.write_buf.extend_from_slice(head);
        self.write_buf.extend_from_slice(body);
    }

    pub(in crate::cli::serve) fn queue_http_json_bounded(
        &mut self,
        status: u16,
        text: &str,
        body: &[u8],
        max_response_bytes: usize,
        close: bool,
        now: Instant,
    ) {
        if body.len() > max_response_bytes {
            self.queue_http_json(
                500,
                "Internal Server Error",
                b"{\"error\":\"response exceeds HTTP response size limit\"}\n",
                close,
                now,
            );
            return;
        }
        self.queue_http_json(status, text, body, close, now);
    }

    pub(in crate::cli::serve) fn queue_http_json(
        &mut self,
        status: u16,
        text: &str,
        body: &[u8],
        close: bool,
        now: Instant,
    ) {
        const HEADER_BYTES: usize = 192;
        let mut header = [0u8; HEADER_BYTES];
        let mut remaining = &mut header[..];
        if http::write_http_head(&mut remaining, status, text, body.len(), close).is_err() {
            self.set_close_after_write(true);
            return;
        }
        let used = HEADER_BYTES - remaining.len();
        let total = used + body.len();
        if !self.has_write_pending() && !self.has_unconsumed_read() && total <= 512 {
            let mut stack = [0u8; 512];
            stack[..used].copy_from_slice(&header[..used]);
            stack[used..total].copy_from_slice(body);
            let mut written = 0usize;
            while written < total {
                match self.stream.write(&stack[written..total]) {
                    Ok(0) => {
                        self.set_close_after_write(true);
                        return;
                    }
                    Ok(n) => {
                        written += n;
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => {
                        self.set_close_after_write(true);
                        return;
                    }
                }
            }
            if written > 0 {
                self.last_activity = now;
            }
            if written < total {
                self.queue_bytes(&[], &stack[written..total]);
                self.set_write_progress_at(Some(self.last_activity));
            }
            if close {
                self.set_close_after_write(true);
            }
            return;
        }
        self.queue_bytes(&header[..used], body);
        if close {
            self.set_close_after_write(true);
        }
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
