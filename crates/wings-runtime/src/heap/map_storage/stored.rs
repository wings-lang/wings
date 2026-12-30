use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InplaceOutcome {
    FullSuccess,
    PartialSuccess {
        reused_ancestors: u32,
        copied_nodes: u32,
    },
    PartialFallback {
        shared_depth: u32,
    },
    SlotShared,
    Unsupported,
    MissingKey,
    RootShared,
}

impl InplaceOutcome {
    #[inline]
    pub(crate) fn is_success(self) -> bool {
        matches!(self, Self::FullSuccess | Self::PartialSuccess { .. })
    }
}

pub(crate) struct StoredMap {
    pub(in crate::heap) root: Option<HamtNodeRef>,
    pub(crate) flags: u8,
    pub(crate) len: u32,
}

const _: () = assert!(std::mem::size_of::<StoredMap>() <= 16);

impl StoredMap {
    #[inline]
    pub(crate) fn empty(flags: u8) -> Self {
        let ref_flags = flags & (MAP_FLAG_KEY_STR | MAP_FLAG_VAL_REF);
        let stored_flags = if ref_flags == 0 {
            MAP_FLAG_ALL_BOOL_VALUES
        } else {
            ref_flags
        };
        Self {
            root: None,
            flags: stored_flags,
            len: 0,
        }
    }

    #[inline]
    pub(crate) fn ref_flags(&self) -> u8 {
        self.flags & (MAP_FLAG_KEY_STR | MAP_FLAG_VAL_REF)
    }

    #[inline]
    pub(crate) fn key_is_str(&self) -> bool {
        (self.flags & MAP_FLAG_KEY_STR) != 0
    }

    #[inline]
    pub(crate) fn val_is_ref(&self) -> bool {
        (self.flags & MAP_FLAG_VAL_REF) != 0
    }

    #[inline]
    pub(crate) fn all_bool_values(&self) -> bool {
        self.ref_flags() == 0 && (self.flags & MAP_FLAG_ALL_BOOL_VALUES) != 0
    }

    #[inline]
    pub(crate) fn root_clone(&self) -> Option<HamtNodeRef> {
        self.root.clone()
    }

    #[inline]
    pub(crate) fn subtree_bytes(&self) -> u64 {
        self.root
            .as_ref()
            .map_or(0, |root| u64::from(root.subtree_bytes()))
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    pub(crate) fn snapshot(&self) -> Self {
        Self {
            root: self.root.clone(),
            flags: self.flags,
            len: self.len,
        }
    }

    pub(crate) fn lookup(
        &self,
        hash: u64,
        key: u64,
        eq: &mut dyn FnMut(u64, u64) -> Result<bool, u32>,
    ) -> Result<Option<u64>, u32> {
        match &self.root {
            Some(root) => root.lookup(hash, key, 0, eq),
            None => Ok(None),
        }
    }

    pub(crate) fn entry_at(&self, index: usize) -> Option<MapEntry> {
        self.root.as_ref()?.entry_at(index)
    }

    pub(crate) fn read_window(&self, index: usize, output: &mut [(u64, u64)]) -> usize {
        let mut count = 0;
        if let Some(root) = &self.root {
            root.visit_window(index, output.len(), &mut |entry| {
                output[count] = (entry.key, entry.value);
                count += 1;
            });
        }
        count
    }
}

pub(crate) struct PreparedMap {
    pub(in crate::heap) map: StoredMap,
    pub(in crate::heap) new_node_bytes: u64,
}

impl PreparedMap {
    pub(crate) fn empty(flags: u8) -> Self {
        Self {
            map: StoredMap::empty(flags),
            new_node_bytes: 0,
        }
    }

    pub(crate) fn from_shared_scalar(root: Option<HamtNodeRef>, len: u32, all_bool: bool) -> Self {
        Self {
            map: StoredMap {
                root,
                flags: if all_bool {
                    MAP_FLAG_ALL_BOOL_VALUES
                } else {
                    0
                },
                len,
            },
            new_node_bytes: 0,
        }
    }
}
