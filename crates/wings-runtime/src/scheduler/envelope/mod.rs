pub(in crate::scheduler) mod payload;
pub(super) use payload::box_envelope_payload;
pub(crate) use payload::{BoxedEnvelopePayload, SingleSharedBytes};

use super::*;
use crate::RequestOutcome;

const FLAG_FAST_ELIGIBLE: u8 = 1 << 0;
const FLAG_CHARGE_MSG: u8 = 1 << 1;
const FLAG_CHARGE_GATED: u8 = 1 << 2;

const INLINE_ENVELOPE_ARGS: usize = crate::message_values::INLINE_MESSAGE_ARGUMENTS;

#[repr(C)]
pub(crate) struct Envelope {
    // Inline up to 4 scalar arguments; when `arg_len > 4`, `args[0]` holds the
    // raw pointer of a heap-allocated `Box<[i64]>` of length `arg_len`.
    args: [i64; INLINE_ENVELOPE_ARGS],
    pub(super) max_steps: u64,
    // List/byte payloads stay behind an 8-byte tagged pointer (`None` for scalar
    // messages) so envelope copies at claim, restore, and batch-pop stay small.
    pub(super) payload: Option<BoxedEnvelopePayload>,
    pub(super) reply: Reply,
    charge_bytes: u32,
    pub(super) handler: u16,
    arg_len: u8,
    flags: u8,
}

// Safety: overflow `args[0]` owns a unique heap-allocated `[i64]` slice.
unsafe impl Send for Envelope {}
unsafe impl Sync for Envelope {}

const _: () = assert!(std::mem::size_of::<Envelope>() == 64);

impl Envelope {
    #[inline]
    pub(super) fn inline_send(handler: &HandlerId, row: &[i64], max_steps: u64) -> Self {
        let args = match row {
            [] => [0; INLINE_ENVELOPE_ARGS],
            [first] => [*first, 0, 0, 0],
            [first, second] => [*first, *second, 0, 0],
            [first, second, third] => [*first, *second, *third, 0],
            [first, second, third, fourth] => [*first, *second, *third, *fourth],
            _ => unreachable!("inline argument count checked before reservation"),
        };
        Self {
            args,
            max_steps,
            payload: None,
            reply: Reply::NONE,
            charge_bytes: size_of::<Self>() as u32,
            handler: handler.index as u16,
            arg_len: row.len() as u8,
            flags: FLAG_CHARGE_MSG
                | if handler.fast_meta().fast_scalar() {
                    FLAG_FAST_ELIGIBLE
                } else {
                    0
                },
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn from_parts(
        handler: u16,
        fast_eligible: bool,
        arguments: &[i64],
        max_steps: u64,
        payload: Option<BoxedEnvelopePayload>,
        reply: Reply,
        charge_bytes: u32,
        charge_msg: bool,
        charge_gated: bool,
    ) -> Result<Self, &'static str> {
        if arguments.len() > crate::message_values::MAX_ARGUMENTS {
            return Err("message argument limit exceeded");
        }
        let mut args = [0i64; INLINE_ENVELOPE_ARGS];
        if arguments.len() <= INLINE_ENVELOPE_ARGS {
            args[..arguments.len()].copy_from_slice(arguments);
        } else {
            let mut overflow = Vec::new();
            overflow
                .try_reserve_exact(arguments.len())
                .map_err(|_| "message argument allocation failed")?;
            if overflow.capacity() != arguments.len() {
                return Err("allocator changed message argument capacity");
            }
            overflow.extend_from_slice(arguments);
            let ptr = Box::into_raw(overflow.into_boxed_slice()).cast::<i64>();
            args[0] = ptr as usize as i64;
        }
        let mut flags = 0u8;
        if fast_eligible {
            flags |= FLAG_FAST_ELIGIBLE;
        }
        if charge_msg {
            flags |= FLAG_CHARGE_MSG;
        }
        if charge_gated {
            flags |= FLAG_CHARGE_GATED;
        }
        Ok(Self {
            args,
            max_steps,
            payload,
            reply,
            charge_bytes,
            handler,
            arg_len: arguments.len() as u8,
            flags,
        })
    }

    #[inline]
    pub(crate) fn handler_index(&self) -> usize {
        usize::from(self.handler)
    }

    #[inline]
    pub(crate) fn fast_eligible(&self) -> bool {
        (self.flags & FLAG_FAST_ELIGIBLE) != 0
    }

    #[inline]
    pub(crate) fn arguments_and_payload_mut(
        &mut self,
    ) -> (&[i64], Option<&mut BoxedEnvelopePayload>) {
        let len = usize::from(self.arg_len);
        let args = if len <= INLINE_ENVELOPE_ARGS {
            &self.args[..len]
        } else {
            let ptr = self.args[0] as usize as *const i64;
            unsafe { std::slice::from_raw_parts(ptr, len) }
        };
        (args, self.payload.as_mut())
    }

    #[inline]
    pub(crate) fn arguments(&self) -> &[i64] {
        let len = usize::from(self.arg_len);
        if len <= INLINE_ENVELOPE_ARGS {
            &self.args[..len]
        } else {
            let ptr = self.args[0] as usize as *const i64;
            // Safety: `arg_len > INLINE_ENVELOPE_ARGS` guarantees `args[0]`
            // holds a valid `Box<[i64]>` data pointer of length `len`.
            unsafe { std::slice::from_raw_parts(ptr, len) }
        }
    }

    #[inline]
    pub(super) fn take_charge(&mut self) -> (u32, u64, bool) {
        let bytes = self.charge_bytes;
        let msgs = u64::from((self.flags & FLAG_CHARGE_MSG) != 0);
        let gated = (self.flags & FLAG_CHARGE_GATED) != 0;
        self.charge_bytes = 0;
        self.flags &= !(FLAG_CHARGE_MSG | FLAG_CHARGE_GATED);
        (bytes, msgs, gated)
    }

    #[inline]
    pub(super) fn take_charge_handle(
        &mut self,
        account: &ResourceAccount,
    ) -> crate::resources::EnvelopeCharge {
        let (bytes, msgs, gated) = self.take_charge();
        crate::resources::EnvelopeCharge::from_raw(account, bytes, msgs != 0, gated)
    }

    #[inline]
    pub(super) fn refund(&mut self, account: &ResourceAccount) {
        let (bytes, msgs, gated) = self.take_charge();
        account.release_envelope_raw(u64::from(bytes), msgs, gated);
    }

    #[inline]
    pub(super) fn discard(mut self, account: &ResourceAccount, replies: &ReplyTable) {
        self.reply.abandon_external(replies);
        self.refund(account);
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn lists(&self) -> &ListPayload {
        self.payload
            .as_ref()
            .map_or(ListPayload::empty_ref(), BoxedEnvelopePayload::lists)
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn bytes(&self) -> &BytePayload {
        self.payload
            .as_ref()
            .and_then(BoxedEnvelopePayload::bytes_ref)
            .unwrap_or(BytePayload::empty_ref())
    }
}

impl Drop for Envelope {
    fn drop(&mut self) {
        let len = usize::from(self.arg_len);
        if len > INLINE_ENVELOPE_ARGS {
            let ptr = self.args[0] as usize as *mut i64;
            unsafe {
                drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)));
            }
            self.arg_len = 0;
        }
        debug_assert!(
            self.charge_bytes == 0 && (self.flags & FLAG_CHARGE_MSG) == 0,
            "Envelope dropped without refunding resource charge"
        );
    }
}

pub(super) fn envelope_fast_eligible(
    handler: &HandlerId,
    lists: &ListPayload,
    bytes: &BytePayload,
) -> bool {
    crate::execution::WorkerFibers::can_run_fast(handler, lists, bytes)
}

const REPLY_EXTERNAL_BIT: u64 = 1u64 << 63;
const REPLY_LOOKUP_BIT: u64 = 1u64 << 62;
const REPLY_SLOT_MASK: u64 = 0xFFFF;
const REPLY_GEN_SHIFT: u32 = 16;
const REPLY_GEN_MASK_47: u64 = (1u64 << 47) - 1;

/// 8-byte tagged reply handle carrying no `Arc<ReplyTable>` on the hot path.
///
/// Encoding:
/// - `0`: `None`
/// - `bit63 == 1`: `External { slot: u16 (bits 0..16), generation: u32 (bits 16..48), lookup: bit62 }`
/// - `bit63 == 0 && != 0`: `Language { slot: u16 (bits 0..16), generation: u47 (bits 16..63) }`
#[derive(Clone, Copy)]
#[repr(transparent)]
pub(super) struct Reply(u64);

const _: () = assert!(std::mem::size_of::<Reply>() == 8);

impl Reply {
    pub(super) const NONE: Self = Self(0);

    #[inline]
    pub(super) fn external(publisher: ReplyPublisher<'_>) -> Self {
        let (slot, generation) = publisher.into_parts();
        Self(REPLY_EXTERNAL_BIT | (u64::from(generation) << REPLY_GEN_SHIFT) | u64::from(slot))
    }

    pub(super) fn mark_lookup(&mut self) {
        self.0 |= REPLY_LOOKUP_BIT;
    }

    #[inline]
    pub(super) fn language(key: RequestKey) -> Self {
        debug_assert!(key.slot <= u32::from(u16::MAX));
        debug_assert!(key.generation != 0 && key.generation <= REPLY_GEN_MASK_47);
        Self((key.generation << REPLY_GEN_SHIFT) | (u64::from(key.slot) & REPLY_SLOT_MASK))
    }

    #[inline]
    pub(super) fn is_some(self) -> bool {
        self.0 != 0
    }

    #[inline]
    pub(super) fn is_language(self) -> bool {
        self.0 != 0 && (self.0 & REPLY_EXTERNAL_BIT) == 0
    }

    #[inline]
    pub(super) fn external_parts(&self) -> Option<(u16, u32)> {
        if (self.0 & REPLY_EXTERNAL_BIT) != 0 {
            let bits = self.0;
            let slot = (bits & REPLY_SLOT_MASK) as u16;
            let generation = ((bits >> REPLY_GEN_SHIFT) & 0xFFFF_FFFF) as u32;
            Some((slot, generation))
        } else {
            None
        }
    }

    #[inline]
    pub(super) fn trace(
        &self,
        replies: &ReplyTable,
        phase: u8,
        worker: Option<usize>,
        detail: u64,
    ) {
        if replies.request_trace_enabled()
            && let Some((slot, generation)) = self.external_parts()
        {
            replies.record_trace(slot, generation, phase, worker, detail);
        }
    }

    #[inline]
    pub(super) fn take_external_parts(&mut self) -> Option<(u16, u32)> {
        let parts = self.external_parts();
        if parts.is_some() {
            self.0 = 0;
        }
        parts
    }

    #[inline]
    pub(super) fn abandon_external(&mut self, table: &ReplyTable) {
        if let Some((slot, generation)) = self.take_external_parts() {
            table.abandon(slot, generation);
        }
    }

    #[inline]
    pub(super) fn complete_fast(
        &mut self,
        shared: &Shared,
        source: &SharedMailbox,
        worker_index: Option<usize>,
        outcome: RequestOutcome,
    ) {
        if self.0 & (REPLY_EXTERNAL_BIT | REPLY_LOOKUP_BIT) == REPLY_EXTERNAL_BIT | REPLY_LOOKUP_BIT
            && let RequestOutcome::Reply(cap) = outcome
        {
            let target_reply = Self(self.0 & !REPLY_LOOKUP_BIT);
            if shared.try_forward_lookup(source, cap, target_reply) {
                *self = Self::NONE;
                return;
            }
        }
        if let Some((slot, generation)) = self.take_external_parts() {
            // Record before waking the driver so `observed` cannot precede the
            // reply-publish boundary due to a concurrent polling thread.
            shared.replies.record_trace(
                slot,
                generation,
                crate::request_trace::PHASE_REPLY_PUBLISH,
                worker_index,
                0,
            );
            shared.replies.complete(slot, generation, outcome);
        } else if let Some(key) = self.take_language() {
            shared.complete_language_reply(worker_index, key, outcome);
        }
    }

    #[inline]
    pub(super) fn take_language(&mut self) -> Option<RequestKey> {
        if self.is_language() {
            let bits = self.0;
            self.0 = 0;
            Some(RequestKey {
                slot: (bits & REPLY_SLOT_MASK) as u32,
                generation: (bits >> REPLY_GEN_SHIFT) & REPLY_GEN_MASK_47,
            })
        } else {
            None
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct RequestKey {
    pub(super) slot: u32,
    pub(super) generation: u64,
}

pub(super) struct RequestSlot {
    pub(super) generation: u64,
    pub(super) pending: Option<Pending>,
    pub(super) deadline_key: Option<(u64, u32)>,
    pub(super) last_retired: Option<(SchedulerPid, u64)>,
}

pub(super) struct Pending {
    pub(super) owner: SchedulerPid,
    pub(super) target: SchedulerPid,
    pub(super) capability: i64,
    pub(super) deadline: Instant,
    /// When the request was made, on the process-wide monotonic clock; `0`
    /// when unknown.
    pub(super) created_ns: u64,
    pub(super) outcome: Option<crate::RequestOutcome>,
    pub(super) publisher: bool,
    pub(super) delivering: bool,
    pub(super) owner_retired: bool,
    pub(super) completion: Option<Completion>,
    pub(super) _charge: Reservation,
}

impl Pending {
    pub(super) fn cancel_io(&self) {
        if let Some(token) = self
            .completion
            .as_ref()
            .and_then(|entry| entry.io_cancel.as_ref())
        {
            token.cancel();
        }
    }

    pub(super) fn cancel(&mut self, now: Instant) {
        self.cancel_io();
        self.outcome = Some(if now >= self.deadline {
            crate::RequestOutcome::TimedOut
        } else {
            crate::RequestOutcome::Cancelled
        });
    }
}

#[derive(Clone)]
pub(super) enum IoCancel {
    Port(crate::port::PortRequest),
    Tcp(Arc<dyn crate::async_driver::NetworkRequest>),
}

impl IoCancel {
    fn cancel(&self) {
        match self {
            Self::Port(request) => request.cancel(),
            Self::Tcp(request) => request.cancel(),
        }
    }
}

pub(super) struct Completion {
    pub(super) io_cancel: Option<IoCancel>,
    pub(super) owner_account: ResourceAccount,
    pub(super) handler: HandlerId,
    pub(super) max_steps: u64,
    pub(super) charge: Reservation,
    pub(super) context: Option<Box<crate::message_values::CompletionContext>>,
}

#[inline]
pub(super) fn validate_scalar_module(
    module: &ScalarModule,
    stopping: bool,
    handler: &HandlerId,
    arguments: &[i64],
) -> Result<(), String> {
    if stopping || !Arc::ptr_eq(&module.inner, &handler.module.inner) {
        return Err("scheduler handler identity, phase or arguments mismatch".into());
    }
    let meta = handler.fast_meta();
    if meta.is_system() {
        return Err("scheduler handler identity, phase or arguments mismatch".into());
    }
    if meta.all_plain_int() && arguments.len() == usize::from(meta.param_count) {
        return Ok(());
    }
    crate::message_values::validate_scalar_arguments(&handler.schema().parameters, arguments)
        .map_err(|err| format!("scheduler {err}"))
}

pub(super) fn validate_scalar(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
) -> Result<(), String> {
    validate_scalar_module(
        actor.module(),
        actor.mailbox.is_stopping(),
        handler,
        arguments,
    )
}

pub(super) fn validate(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    system: bool,
    lists: &ListPayload,
    bytes: &BytePayload,
) -> Result<(), String> {
    validate_checked(actor, handler, arguments, system, lists, bytes).map_err(|err| match err {
        crate::RuntimeError::InvalidArguments(msg) => format!("scheduler {msg}"),
        other => String::from(other),
    })
}

pub(super) fn validate_checked(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    system: bool,
    lists: &ListPayload,
    bytes: &BytePayload,
) -> Result<(), crate::RuntimeError> {
    let schema = handler.schema();
    if actor.mailbox.is_stopping() {
        return Err(crate::RuntimeError::StalePid);
    }
    if !Arc::ptr_eq(&actor.module().inner, &handler.module.inner) || schema.is_system() != system {
        return Err(crate::RuntimeError::Other(
            "scheduler handler identity, phase or arguments mismatch",
        ));
    }
    crate::message_values::validate_message_payload_with_schemas(
        &schema.parameters,
        arguments,
        system,
        true,
        lists,
        bytes,
        &actor.module().manifest().records,
        &actor.module().manifest().list_schemas,
        &actor.module().manifest().map_schemas,
    )
    .map_err(crate::RuntimeError::InvalidArguments)
}

pub(super) fn envelope_precopied(
    account: &ResourceAccount,
    handler: &HandlerId,
    arguments: &[i64],
    max_steps: u64,
    reply: Reply,
) -> Result<Envelope, String> {
    let charge_bytes = account.reserve_envelope_raw(
        std::mem::size_of::<Envelope>() as u64 + MessageArguments::overflow_bytes(arguments.len()),
    )?;
    let fast_eligible = handler.fast_meta().fast_scalar();
    match Envelope::from_parts(
        handler.index as u16,
        fast_eligible,
        arguments,
        max_steps,
        None,
        reply,
        charge_bytes,
        true,
        false,
    ) {
        Ok(env) => Ok(env),
        Err(err) => {
            account.release_envelope_raw(u64::from(charge_bytes), 1, false);
            Err(err.into())
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn envelope(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    max_steps: u64,
    lists: ListPayload,
    bytes: BytePayload,
    system: bool,
    reply: Reply,
) -> Result<Envelope, String> {
    envelope_checked(
        actor, handler, arguments, max_steps, lists, bytes, system, reply,
    )
    .map_err(String::from)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn envelope_checked(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    max_steps: u64,
    lists: ListPayload,
    bytes: BytePayload,
    _system: bool,
    reply: Reply,
) -> Result<Envelope, crate::RuntimeError> {
    delayed_envelope_checked(actor, handler, arguments, max_steps, lists, bytes, reply)
}

pub(super) fn delayed_envelope_checked(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    max_steps: u64,
    lists: ListPayload,
    mut bytes: BytePayload,
    reply: Reply,
) -> Result<Envelope, crate::RuntimeError> {
    bytes.transfer_checked(actor.account())?;
    let charge_bytes = actor.account().reserve_envelope_raw(
        std::mem::size_of::<Envelope>() as u64
            + MessageArguments::overflow_bytes(arguments.len())
            + lists.overflow_bytes(),
    )?;
    let fast_eligible = envelope_fast_eligible(handler, &lists, &bytes);
    match Envelope::from_parts(
        handler.index as u16,
        fast_eligible,
        arguments,
        max_steps,
        box_envelope_payload(lists, bytes),
        reply,
        charge_bytes,
        true,
        false,
    ) {
        Ok(env) => Ok(env),
        Err(err) => {
            actor
                .account()
                .release_envelope_raw(u64::from(charge_bytes), 1, false);
            Err(crate::RuntimeError::Other(err))
        }
    }
}
