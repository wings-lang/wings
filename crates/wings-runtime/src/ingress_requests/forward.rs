use super::*;
use crate::HandlerId;

pub(super) enum Forward {
    Lookup { target: HandlerId, max_steps: u64 },
    Sent(ValueType),
}

impl Pending {
    pub(super) fn resolved_type(&self, original: ValueType) -> ValueType {
        match self.forward {
            Some(Forward::Sent(reply)) => reply,
            _ => original,
        }
    }
}

impl ReplyTable {
    pub(crate) fn try_forward<T>(
        &self,
        index: u16,
        generation: u32,
        account: &ResourceAccount,
        submit: impl FnOnce(&HandlerId, u64) -> Option<T>,
    ) -> Option<T> {
        let slot_ref = &self.slots[usize::from(index)];
        let mut slot = slot_ref.lock();
        if slot_ref.gen_phase.load(Ordering::Acquire)
            != pack_generation_phase(generation, PHASE_PENDING)
        {
            return None;
        }
        let pending = slot.pending.as_mut()?;
        let Forward::Lookup { target, max_steps } = pending.forward.as_ref()? else {
            return None;
        };
        if Instant::now() >= pending.deadline {
            return None;
        }
        let reply = target.fast_meta().reply?;
        let result = pending
            .charge
            .forward_request(account, || submit(target, *max_steps));
        pending.forward = result.as_ref().map(|_| Forward::Sent(reply));
        result
    }
}
