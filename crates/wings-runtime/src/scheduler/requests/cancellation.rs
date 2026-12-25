use super::*;

#[derive(Clone)]
pub(in crate::scheduler) enum RequestCancel {
    Async(crate::CancellationToken),
    Deferred(Box<crate::scheduler::DeferredCancel>),
    Port(crate::port::PortRequest),
    Tcp(Arc<dyn crate::async_driver::NetworkRequest>),
}

impl RequestCancel {
    pub(in crate::scheduler) fn cancel(&self) {
        match self {
            Self::Async(token) => token.cancel(),
            Self::Deferred(token) => token.cancel(),
            Self::Port(request) => request.cancel(),
            Self::Tcp(request) => request.cancel(),
        }
    }
}

impl RequestHub {
    #[inline]
    pub(in crate::scheduler) fn attach_deferred(
        &self,
        key: RequestKey,
        token: crate::scheduler::DeferredCancel,
    ) -> bool {
        let (shard, local) = self.split_index(key.slot as usize);
        let mut inner = self.shards[shard]
            .inner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(slot) = inner
            .slots
            .get_mut(local)
            .filter(|slot| slot.generation == key.generation)
        else {
            return false;
        };
        let Some(pending) = slot.pending.as_mut().filter(|pending| {
            pending.publisher && pending.outcome.is_none() && !pending.owner_retired
        }) else {
            return false;
        };
        let Some(completion) = pending
            .completion
            .as_mut()
            .filter(|entry| entry.io_cancel.is_none())
        else {
            return false;
        };
        completion.io_cancel = Some(RequestCancel::Deferred(Box::new(token)));
        true
    }
}
