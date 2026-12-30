use super::*;

#[derive(Clone)]
pub struct TypedListReply {
    pub(super) inner: Arc<TypedListReplyContents>,
}

pub(super) struct TypedListReplyContents {
    pub(super) value: TypedValue,
    pub(super) stats: TypedValueStats,
    pub(super) origin: Option<TypedOrigin>,
    pub(super) _charge: Reservation,
}

impl TypedListReply {
    pub(crate) fn new(account: &ResourceAccount, value: TypedValue) -> Result<Self, String> {
        Self::new_charged(account, value, None)
    }

    pub(crate) fn new_charged(
        account: &ResourceAccount,
        value: TypedValue,
        prepaid: Option<Reservation>,
    ) -> Result<Self, String> {
        let stats = TypedValueStats::compute(&value);
        Self::new_with_stats(account, value, stats, None, prepaid)
    }

    pub(crate) fn new_with_stats(
        account: &ResourceAccount,
        value: TypedValue,
        stats: TypedValueStats,
        origin: Option<TypedOrigin>,
        prepaid: Option<Reservation>,
    ) -> Result<Self, String> {
        if account.level() != ResourceLevel::Process {
            return Err("typed list reply requires a process account".into());
        }
        let bytes = std::mem::size_of::<TypedListReplyContents>()
            .saturating_add(128)
            .saturating_add(stats.byte_size);
        let charge = finalize_typed_charge(account, prepaid, bytes as u64)?;
        Ok(Self {
            inner: Arc::new(TypedListReplyContents {
                value,
                stats,
                origin,
                _charge: charge,
            }),
        })
    }

    pub(crate) fn into_payload(self, arg_index: u8) -> TypedListPayload {
        TypedListPayload {
            source: ListSource::Reply(self),
            offset: arg_index,
        }
    }

    pub fn len(&self) -> usize {
        match &self.inner.value {
            TypedValue::IntList(v) => v.len(),
            TypedValue::SharedIntList(s) => s.len(),
            TypedValue::List(v) => v.len(),
            TypedValue::Map(v) => v.len(),
            TypedValue::SharedScalarMap(m) => m.len as usize,
            _ => 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[cfg(test)]
    pub(crate) fn value(&self) -> &TypedValue {
        &self.inner.value
    }
}

impl PartialEq for TypedListReply {
    fn eq(&self, other: &Self) -> bool {
        self.inner.value == other.inner.value
    }
}

impl Eq for TypedListReply {}

impl std::fmt::Debug for TypedListReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TypedListReply")
            .field(&self.inner.value)
            .finish()
    }
}
