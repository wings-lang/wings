use std::collections::HashSet;
use std::ffi::{CStr, c_void};
use std::ptr::NonNull;

use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyModule};
use llvm_sys::error::{LLVMDisposeErrorMessage, LLVMGetErrorMessage};
use llvm_sys::prelude::*;
use llvm_sys::target_machine::LLVMTargetMachineRef;
use llvm_sys::transforms::pass_builder::*;

use super::{
    FrameHints, FramePolicy, FrameRequirement, FunctionRecord, InlineRejections, take_message,
};

pub(super) const FRAME_THRESHOLDS_SYMBOL: &str = "wings_frame_thresholds";

pub struct ObjectBuffer {
    owner: NonNull<c_void>,
    data: *mut u8,
    size: usize,
}

impl ObjectBuffer {
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `ObjectBuffer` uniquely owns the underlying SmallVector until `Drop`.
        unsafe { std::slice::from_raw_parts_mut(self.data, self.size) }
    }
}

impl AsRef<[u8]> for ObjectBuffer {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: `ObjectBuffer` exclusively owns the SmallVector buffer until `Drop`,
        // and `emit_object` validated `data != null` and `0 < size <= isize::MAX`.
        unsafe { std::slice::from_raw_parts(self.data, self.size) }
    }
}

impl Drop for ObjectBuffer {
    fn drop(&mut self) {
        // SAFETY: `self.owner` was allocated by `wings_llvm_emit_object` and is freed once here.
        unsafe { wings_llvm_free_object(self.owner.as_ptr()) };
    }
}

pub struct ObjectEmission {
    pub bytes: ObjectBuffer,
    pub frames: FrameHints,
    pub rejected_inline: InlineRejections,
    pub needs_retry: bool,
}

pub struct ObjectProduct {
    result: Result<ObjectEmission, String>,
}

impl ObjectProduct {
    pub fn emit(self) -> Result<ObjectEmission, String> {
        self.result
    }
}

impl From<Result<ObjectEmission, String>> for ObjectProduct {
    fn from(result: Result<ObjectEmission, String>) -> Self {
        Self { result }
    }
}

unsafe extern "C" {
    fn wings_llvm_emit_object(
        target_machine: LLVMTargetMachineRef,
        module: LLVMModuleRef,
        names: *const *const std::ffi::c_char,
        function_count: usize,
        frame_sizes: *mut u64,
        object_data: *mut *mut u8,
        object_size: *mut usize,
        error: *mut *const std::ffi::c_char,
    ) -> *mut c_void;
    fn wings_llvm_free_object(owner: *mut c_void);
}

pub(super) fn emit_object(
    module: LLVMModuleRef,
    target_machine: LLVMTargetMachineRef,
    optimization: crate::OptimizationLevel,
    functions: &[FunctionRecord],
    frame_requirements: &[FrameRequirement],
    frame_probes: &[(usize, u32)],
    frame_hints: &FrameHints,
) -> ObjectProduct {
    // Verify before optimizing: the custom IR builder performs no structural
    // validation of its own, so invalid IR must be rejected here with a
    // readable diagnostic instead of reaching the pass pipeline, where it can
    // crash LLVM or miscompile silently.
    let mut error = std::ptr::null_mut();
    // SAFETY: `module` is a live LLVM module owned by `ObjectModule`; `error` is a valid out-pointer.
    let verified = unsafe {
        LLVMVerifyModule(
            module,
            LLVMVerifierFailureAction::LLVMReturnStatusAction,
            &mut error,
        )
    };
    if verified != 0 {
        let message = take_message(error);
        return Err(format!("LLVM module verification failed: {message}")).into();
    }
    let passes = match optimization {
        crate::OptimizationLevel::None => None,
        crate::OptimizationLevel::Default => Some(if cfg!(debug_assertions) {
            c"function(sroa,simplifycfg,early-cse)"
        } else {
            c"default<O3>"
        }),
        crate::OptimizationLevel::Full => Some(c"default<O3>"),
    };
    if let Some(passes) = passes {
        // SAFETY: `module` and `target_machine` are valid live handles, `passes` is NUL-terminated,
        // and any returned `LLVMErrorRef` message is copied and disposed immediately.
        let pass_error = unsafe {
            let options = LLVMCreatePassBuilderOptions();
            let err = LLVMRunPasses(module, passes.as_ptr(), target_machine, options);
            LLVMDisposePassBuilderOptions(options);
            err
        };
        if !pass_error.is_null() {
            // SAFETY: `pass_error` is a non-null `LLVMErrorRef` owned by this call.
            let message = unsafe {
                let error_message = LLVMGetErrorMessage(pass_error);
                let message = CStr::from_ptr(error_message).to_string_lossy().into_owned();
                LLVMDisposeErrorMessage(error_message);
                message
            };
            return Err(format!("LLVM optimization failed: {message}")).into();
        }
        #[cfg(any(debug_assertions, test))]
        {
            let mut post_error = std::ptr::null_mut();
            // SAFETY: `module` remains live after `LLVMRunPasses`; `post_error` is a valid out-pointer.
            let post_verified = unsafe {
                LLVMVerifyModule(
                    module,
                    LLVMVerifierFailureAction::LLVMReturnStatusAction,
                    &mut post_error,
                )
            };
            if post_verified != 0 {
                let message = take_message(post_error);
                return Err(format!(
                    "LLVM module verification failed after optimization: {message}"
                ))
                .into();
            }
        }
    }
    let name_ptrs: Vec<*const std::ffi::c_char> = functions
        .iter()
        .map(|function| function.name.as_ptr())
        .collect();
    let mut frame_sizes = vec![u64::MAX; functions.len()];
    let mut object_data = std::ptr::null_mut();
    let mut object_size = 0usize;
    let mut error = std::ptr::null();
    // SAFETY: `target_machine` and `module` are live; `name_ptrs` and `frame_sizes` both have
    // length `functions.len()`, and out-pointers stay valid for the duration of the FFI call.
    let owner = unsafe {
        wings_llvm_emit_object(
            target_machine,
            module,
            name_ptrs.as_ptr(),
            name_ptrs.len(),
            frame_sizes.as_mut_ptr(),
            &mut object_data,
            &mut object_size,
            &mut error,
        )
    };
    let Some(owner) = NonNull::new(owner) else {
        let message = if error.is_null() {
            "LLVM object emission failed".to_string()
        } else {
            // SAFETY: On null return `wings_llvm_emit_object` sets `error` to a NUL-terminated C string.
            unsafe { CStr::from_ptr(error) }
                .to_string_lossy()
                .into_owned()
        };
        return Err(message).into();
    };
    let mut bytes = ObjectBuffer {
        owner,
        data: object_data,
        size: object_size,
    };
    if object_data.is_null() || object_size == 0 || object_size > isize::MAX as usize {
        return Err("LLVM returned an invalid object buffer".into()).into();
    }

    let mut needs_retry = false;
    let declared_names: HashSet<String> = functions
        .iter()
        .map(|function| function.name.to_string_lossy().into_owned())
        .collect();
    for previous_name in frame_hints.keys() {
        if !declared_names.contains(previous_name) {
            needs_retry = true;
        }
    }

    let mut frames = FrameHints::new();
    let mut rejected_inline = InlineRejections::new();
    for (index, function) in functions.iter().enumerate() {
        if frame_sizes[index] == u64::MAX {
            if function.hint.is_some() {
                needs_retry = true;
            }
            continue;
        }
        let size = u32::try_from(frame_sizes[index]).unwrap_or(u32::MAX);
        frames.insert(function.name.to_string_lossy().into_owned(), size);
    }
    for requirement in frame_requirements {
        let Some(&size) = frame_sizes.get(requirement.function) else {
            continue;
        };
        if size == u64::MAX {
            continue;
        }
        let size = u32::try_from(size).unwrap_or(u32::MAX);
        match requirement.policy {
            FramePolicy::Reject if size > requirement.max_bytes => {
                return Err(format!(
                    "scalar stack frame for {} requires {size} bytes, limit is {}",
                    requirement.logical_name, requirement.max_bytes
                ))
                .into();
            }
            FramePolicy::InlineCandidate if size > requirement.max_bytes => {
                needs_retry = true;
                if let Some(function) = functions.get(requirement.function) {
                    rejected_inline.insert(function.name.to_string_lossy().into_owned());
                }
            }
            _ => {}
        }
    }
    if !needs_retry && !frame_probes.is_empty() {
        for &(fn_index, _) in frame_probes {
            if frame_sizes.get(fn_index).copied().unwrap_or(u64::MAX) == u64::MAX {
                needs_retry = true;
                break;
            }
        }
    }
    if !needs_retry && !frame_probes.is_empty() {
        let required_bytes = frame_probes.len() * std::mem::size_of::<u64>();
        let (file_off, available) = match wings_artifact::find_rodata_symbol_file_range(
            bytes.as_ref(),
            FRAME_THRESHOLDS_SYMBOL,
        ) {
            Ok(range) => range,
            Err(err) => return Err(err).into(),
        };
        if available < required_bytes {
            return Err("emitted frame threshold table is shorter than expected".into()).into();
        }
        let slice = bytes.as_mut_slice();
        for (slot, &(fn_index, margin)) in frame_probes.iter().enumerate() {
            let measured = u32::try_from(frame_sizes[fn_index]).unwrap_or(u32::MAX);
            let threshold = u64::from(measured.saturating_add(margin));
            let pos = file_off + slot * std::mem::size_of::<u64>();
            slice[pos..pos + 8].copy_from_slice(&threshold.to_le_bytes());
        }
    }
    Ok(ObjectEmission {
        bytes,
        frames,
        rejected_inline,
        needs_retry,
    })
    .into()
}
