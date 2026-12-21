use super::*;

#[cfg(test)]
mod tests;

impl Shared {
    pub(super) fn try_forward_lookup(
        &self,
        source: &SharedMailbox,
        cap: i64,
        reply: Reply,
    ) -> bool {
        let Some(pid) = source.inner.pid().decode_peer(cap) else {
            return false;
        };
        let Some(slot) = self.fast_slots.get(pid.slot as usize) else {
            return false;
        };
        let Some((index, generation)) = reply.external_parts() else {
            return false;
        };
        let submitted = slot.with_mailbox(pid.generation, self.fast_slot_contention(), |mailbox| {
            self.replies.try_forward(
                index,
                generation,
                &mailbox.inner.account,
                |target, max_steps| {
                    if source.is_stopping()
                        || source.is_retired()
                        || self.run_queues.draining.load(Ordering::Acquire)
                    {
                        return None;
                    }
                    self.publish_forward(mailbox, target, max_steps, reply)
                },
            )
        });
        let Some(enqueue) = submitted.flatten() else {
            return false;
        };
        if let Some(mailbox) = enqueue {
            self.run_queues
                .enqueue_request_pushed(mailbox, Some(source));
        }
        true
    }

    fn publish_forward(
        &self,
        mailbox: &SharedMailbox,
        target: &HandlerId,
        max_steps: u64,
        reply: Reply,
    ) -> Option<Option<SharedMailbox>> {
        validate_scalar_module(&mailbox.inner.module, false, target, &[]).ok()?;
        let account = &mailbox.inner.account;
        let bytes = account
            .reserve_envelope_raw(std::mem::size_of::<Envelope>() as u64)
            .ok()?;
        let Ok(message) = Envelope::from_parts(
            target.index as u16,
            target.fast_meta().fast_scalar(),
            &[],
            max_steps,
            None,
            reply,
            bytes,
            true,
            false,
        ) else {
            account.release_envelope_raw(u64::from(bytes), 1, false);
            return None;
        };
        match mailbox.try_push_fast_returning(&self.run_queues.closed, message) {
            Ok(active) => Some((!active).then(|| mailbox.clone())),
            Err((_, mut rejected)) => {
                rejected.refund(account);
                None
            }
        }
    }
}
