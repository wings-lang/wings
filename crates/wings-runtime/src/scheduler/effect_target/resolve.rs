use super::*;

pub(crate) enum ResolvedExportTarget {
    Handler(HandlerId),
    Init(ScalarModule),
    Single {
        module: ScalarModule,
        ty: wings_abi::ValueType,
    },
}

impl ResolvedExportTarget {
    pub(crate) fn as_export_target(&self) -> Option<crate::aot_heap::ExportTarget<'_>> {
        match self {
            Self::Handler(handler) => Some(crate::aot_heap::ExportTarget::Params {
                params: &handler.schema().parameters,
                schemas: handler.module.manifest().schema_set(),
            }),
            Self::Init(module) => Some(crate::aot_heap::ExportTarget::Params {
                params: &module.manifest().init_parameters,
                schemas: module.manifest().schema_set(),
            }),
            Self::Single { module, ty } => Some(crate::aot_heap::ExportTarget::Single {
                ty: *ty,
                schemas: module.manifest().schema_set(),
            }),
        }
    }
}

pub(crate) fn resolve_self_module_export_target(
    module: &ScalarModule,
    op: wings_abi::EffectOp,
    handler: usize,
) -> Option<ResolvedExportTarget> {
    use wings_abi::EffectOp;
    match op {
        EffectOp::SendSelf
        | EffectOp::Send
        | EffectOp::SendAfterSelf
        | EffectOp::SendAfter
        | EffectOp::Request => module
            .handler_by_index(handler)
            .ok()
            .map(ResolvedExportTarget::Handler),
        EffectOp::SpawnSelf => Some(ResolvedExportTarget::Init(module.clone())),
        _ => None,
    }
}

impl EffectSendTarget {
    pub(crate) fn resolve_export_target(
        &self,
        op: wings_abi::EffectOp,
        target: i64,
        handler: usize,
    ) -> Option<ResolvedExportTarget> {
        use wings_abi::EffectOp;
        match op {
            EffectOp::SendSelf
            | EffectOp::Send
            | EffectOp::SendAfterSelf
            | EffectOp::SendAfter
            | EffectOp::Request => self
                .mailbox
                .inner
                .module
                .handler_by_index(handler)
                .ok()
                .map(ResolvedExportTarget::Handler),
            EffectOp::SendActor | EffectOp::SendAfterActor | EffectOp::RequestActor => {
                let (actor_idx, h_idx) = wings_abi::decode_actor_handler(handler);
                let reg_mod = self.shared.registered_module(actor_idx)?;
                reg_mod
                    .handler_by_index(h_idx)
                    .ok()
                    .map(ResolvedExportTarget::Handler)
            }
            EffectOp::SpawnSelf => Some(ResolvedExportTarget::Init(
                self.mailbox.inner.module.clone(),
            )),
            EffectOp::SpawnActor | EffectOp::SuperviseStartDynamic => self
                .shared
                .registered_module(handler)
                .map(ResolvedExportTarget::Init),
            EffectOp::SuperviseSpawn => {
                let (actor_idx, _) = wings_abi::decode_actor_handler(handler);
                self.shared
                    .registered_module(actor_idx)
                    .map(ResolvedExportTarget::Init)
            }
            EffectOp::CompleteReply => {
                let id = wings_abi::decode_reply_handle(self.shared.identity, target)?;
                let ty = self
                    .shared
                    .deferred_replies
                    .peek_reply_type(self.mailbox.inner.pid(), id)?;
                Some(ResolvedExportTarget::Single {
                    module: self.mailbox.inner.module.clone(),
                    ty,
                })
            }
            _ => None,
        }
    }
}

pub(in crate::scheduler) fn next_identity(counter: &AtomicU64) -> Result<u64, String> {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        if current >= i64::MAX as u64 {
            return Err("scheduler identity exhausted".into());
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Ok(current),
            Err(value) => current = value,
        }
    }
}

pub(in crate::scheduler) fn storage<Value>(
    capacity: usize,
    mut initialize: impl FnMut() -> Value,
) -> Result<Box<[Value]>, String> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(capacity)
        .map_err(|error| error.to_string())?;
    if values.capacity() != capacity {
        return Err("allocator changed scheduler fixed capacity".into());
    }
    values.resize_with(capacity, &mut initialize);
    Ok(values.into_boxed_slice())
}

#[cfg(test)]
mod tests {
    use super::{next_identity, storage};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn next_identity_hands_out_increasing_ids_and_rejects_exhaustion() {
        let counter = AtomicU64::new(7);
        assert_eq!(next_identity(&counter).unwrap(), 7);
        assert_eq!(next_identity(&counter).unwrap(), 8);
        assert_eq!(counter.load(Ordering::Relaxed), 9);

        let exhausted = AtomicU64::new(i64::MAX as u64);
        assert_eq!(
            next_identity(&exhausted).unwrap_err(),
            "scheduler identity exhausted"
        );
        // The counter is never advanced past the saturation point.
        assert_eq!(exhausted.load(Ordering::Relaxed), i64::MAX as u64);
        assert!(next_identity(&exhausted).is_err());
    }

    #[test]
    fn storage_initializes_exact_capacity_and_zero_capacity_boxes() {
        let mut calls = 0usize;
        let values: Box<[usize]> = storage(3, || {
            calls += 1;
            calls * 10
        })
        .unwrap();
        assert_eq!(values.as_ref(), [10, 20, 30]);
        assert_eq!(calls, 3);

        let empty: Box<[u8]> = storage(0, || 1).unwrap();
        assert!(empty.is_empty());
    }
}
