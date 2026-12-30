use super::MAX_LIBRARY_BYTES;
use crate::{Reservation, ResourceAccount, ResourceLevel, Resources};

pub(super) const MODULE_CONTROL_BYTES: u64 = 2 << 20;

pub(crate) struct ModuleLease {
    pub(super) runtime: ResourceAccount,
    pub(super) _charge: Reservation,
    pub(super) _library_charge: Option<Reservation>,
    pub(super) _image_charge: Option<Reservation>,
}

impl ModuleLease {
    pub(super) fn new(runtime: &ResourceAccount) -> Result<Self, String> {
        if runtime.level() != ResourceLevel::Runtime {
            return Err("module loading requires a runtime resource account".into());
        }
        Ok(Self {
            runtime: runtime.clone(),
            _charge: runtime.reserve(Resources {
                bytes: MODULE_CONTROL_BYTES,
                ..Resources::default()
            })?,
            _library_charge: None,
            _image_charge: None,
        })
    }

    pub(super) fn reserve_library(&mut self, length: u64) -> Result<(), String> {
        if length > MAX_LIBRARY_BYTES {
            return Err("artifact library must be a regular file of at most 64 MiB".into());
        }
        self._library_charge = Some(self.runtime.reserve(Resources {
            bytes: length.div_ceil(4096) * 4096,
            ..Resources::default()
        })?);
        Ok(())
    }

    pub(super) fn reserve_image(&mut self, image_bytes: u64) -> Result<(), String> {
        if image_bytes > MAX_LIBRARY_BYTES {
            return Err("mapped module image exceeds 64 MiB".into());
        }
        self._image_charge = Some(self.runtime.reserve(Resources {
            bytes: image_bytes,
            ..Resources::default()
        })?);
        Ok(())
    }

    pub(super) fn release_library(&mut self) {
        self._library_charge = None;
    }
}
