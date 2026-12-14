use super::{MAX_LIBRARY_BYTES, ModuleLease};
use crate::{ResourceAccount, ResourceLevel, Resources};

const MODULE_CONTROL_BYTES: u64 = 2 << 20;

impl ModuleLease {
    pub(super) fn new(vm: &ResourceAccount) -> Result<Self, String> {
        if vm.level() != ResourceLevel::Vm {
            return Err("module loading requires a VM resource account".into());
        }
        Ok(Self {
            vm: vm.clone(),
            _charge: vm.reserve(Resources {
                bytes: MODULE_CONTROL_BYTES,
                ..Resources::default()
            })?,
            _library_charge: None,
        })
    }

    pub(super) fn reserve_library(&mut self, length: u64) -> Result<(), String> {
        if length > MAX_LIBRARY_BYTES {
            return Err("artifact library must be a regular file of at most 64 MiB".into());
        }
        self._library_charge = Some(self.vm.reserve(Resources {
            bytes: length.div_ceil(4096) * 4096,
            ..Resources::default()
        })?);
        Ok(())
    }
}
