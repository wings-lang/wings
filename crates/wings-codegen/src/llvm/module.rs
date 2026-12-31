use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::sync::OnceLock;

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target::*;
use llvm_sys::target_machine::*;
use llvm_sys::{LLVMAttributeFunctionIndex, LLVMLinkage};

use super::debug::DebugInfo;
use super::{AbiParam, Type};

mod data;
mod emission;
pub use data::DataDescription;
pub use emission::{ObjectBuffer, ObjectProduct};

static LLVM_NATIVE_INITIALIZED: OnceLock<bool> = OnceLock::new();
const MAX_PARAMETERS: usize = 80;

#[derive(Clone, Debug)]
pub struct Signature {
    pub params: Vec<AbiParam>,
    pub returns: Vec<AbiParam>,
    pub managed_context: bool,
}

impl Signature {
    pub fn new() -> Self {
        Self {
            params: Vec::new(),
            returns: Vec::new(),
            managed_context: false,
        }
    }

    pub(crate) fn lower(&self, context: LLVMContextRef) -> super::SigRef {
        let context_parameters = usize::from(self.managed_context);
        let parameter_count = self.params.len() + context_parameters;
        assert!(
            parameter_count <= MAX_PARAMETERS,
            "too many function parameters"
        );
        let mut parameter_types: Vec<LLVMTypeRef> = self
            .params
            .iter()
            .map(|parameter| parameter.ty.llvm(context))
            .collect();
        if self.managed_context {
            parameter_types.push(Type::I64.llvm(context));
        }
        let return_type = match self.returns.len() {
            // SAFETY: `context` is the live `ObjectModule` LLVM context.
            0 => unsafe { LLVMVoidTypeInContext(context) },
            1 => self.returns[0].ty.llvm(context),
            2 => {
                let mut fields = [
                    self.returns[0].ty.llvm(context),
                    self.returns[1].ty.llvm(context),
                ];
                // SAFETY: `context` is live and `fields` holds 2 valid LLVM type handles.
                unsafe { LLVMStructTypeInContext(context, fields.as_mut_ptr(), 2, 0) }
            }
            _ => unreachable!("managed functions have at most two results"),
        };
        // SAFETY: `return_type` and every element of `parameter_types` belong to `context`.
        let function_type = unsafe {
            LLVMFunctionType(
                return_type,
                parameter_types.as_mut_ptr(),
                parameter_types.len() as u32,
                0,
            )
        };
        let mut params = [None; MAX_PARAMETERS];
        for (index, parameter) in self.params.iter().enumerate() {
            params[index] = Some(parameter.ty);
        }
        if self.managed_context {
            params[self.params.len()] = Some(Type::I64);
        }
        let mut returns = [None; 2];
        for (index, parameter) in self.returns.iter().enumerate().take(2) {
            returns[index] = Some(parameter.ty);
        }
        super::SigRef {
            function_type,
            parameter_count,
            return_count: self.returns.len(),
            params,
            returns,
            managed_context: self.managed_context,
        }
    }
}

impl Default for Signature {
    fn default() -> Self {
        Self::new()
    }
}

/// PEI-final stack frames and stable compilation decisions from previous passes.
pub type FrameHints = HashMap<String, u32>;
pub type InlineRejections = HashSet<String>;

#[derive(Clone, Default)]
pub struct FrameFeedback {
    pub hints: FrameHints,
    pub inline_rejections: InlineRejections,
}

#[derive(Clone, Copy, Debug)]
pub struct FuncId {
    pub(crate) function: LLVMValueRef,
    pub(crate) signature: super::SigRef,
    pub(crate) index: usize,
    pub(crate) frame_hint: Option<u32>,
}

pub type FuncRef = FuncId;

#[derive(Clone, Copy, Debug)]
pub enum FramePolicy {
    Reject,
    InlineCandidate,
}

struct FrameRequirement {
    function: usize,
    logical_name: String,
    max_bytes: u32,
    policy: FramePolicy,
}

struct FunctionRecord {
    name: CString,
    hint: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GlobalValue(pub(crate) LLVMValueRef);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DataId(pub(crate) usize);

struct DataEntry {
    name: String,
    linkage: Linkage,
    writable: bool,
    global: Option<LLVMValueRef>,
}

pub struct FunctionDecl {
    pub signature: Signature,
    pub(crate) identifier: Option<FuncId>,
}

impl FunctionDecl {
    fn new() -> Self {
        Self {
            signature: Signature::new(),
            identifier: None,
        }
    }
}

pub struct Context {
    pub func: FunctionDecl,
}

#[derive(Clone, Copy)]
pub struct TargetConfig;

impl TargetConfig {
    pub fn pointer_type(self) -> Type {
        Type::I64
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Linkage {
    Local,
    Export,
}

pub struct ObjectModule {
    context: LLVMContextRef,
    module: LLVMModuleRef,
    target_machine: LLVMTargetMachineRef,
    optimization: crate::OptimizationLevel,
    data: Vec<DataEntry>,
    functions: Vec<FunctionRecord>,
    frame_requirements: Vec<FrameRequirement>,
    frame_probes: Vec<(usize, u32)>,
    frame_threshold_placeholder: Option<LLVMValueRef>,
    frame_hints: FrameHints,
    inline_rejections: InlineRejections,
    anonymous_data: usize,
    debug: Option<DebugInfo>,
    current_debug_scope: Option<LLVMMetadataRef>,
}

pub trait Module {
    fn declare_function(
        &mut self,
        name: &str,
        linkage: Linkage,
        signature: &Signature,
    ) -> Result<FuncId, String>;
    fn declare_data(
        &mut self,
        name: &str,
        linkage: Linkage,
        writable: bool,
        thread_local: bool,
    ) -> Result<DataId, String>;
    fn define_data(&mut self, id: DataId, data: &DataDescription) -> Result<(), String>;
    fn declare_data_in_func(&self, id: DataId, function: &mut FunctionDecl) -> GlobalValue;
    fn declare_func_in_func(&self, id: FuncId, function: &mut FunctionDecl) -> FuncRef;
}

impl ObjectModule {
    pub fn new(
        feedback: FrameFeedback,
        optimization: crate::OptimizationLevel,
    ) -> Result<Self, String> {
        // SAFETY: LLVM native target initialization runs once under `OnceLock`.
        let initialized = *LLVM_NATIVE_INITIALIZED.get_or_init(|| unsafe {
            LLVM_InitializeNativeTarget() == 0 && LLVM_InitializeNativeAsmPrinter() == 0
        });
        if !initialized {
            return Err("LLVM native target initialization failed".into());
        }
        // SAFETY: `LLVMGetDefaultTargetTriple` returns an LLVM-allocated NUL-terminated string.
        let triple = unsafe {
            let pointer = LLVMGetDefaultTargetTriple();
            let value = CStr::from_ptr(pointer).to_string_lossy().into_owned();
            LLVMDisposeMessage(pointer);
            value
        };
        let triple_c = CString::new(triple).map_err(|error| error.to_string())?;
        let mut target = std::ptr::null_mut();
        let mut error = std::ptr::null_mut();
        // SAFETY: `triple_c` is NUL-terminated and out-pointers are valid stack locals.
        if unsafe { LLVMGetTargetFromTriple(triple_c.as_ptr(), &mut target, &mut error) } != 0 {
            return Err(take_message(error));
        }
        // Manifest validation records only the OS/architecture triple. Do not
        // specialize objects to the build machine's CPU: an artifact must load
        // on any host covered by that triple. Explicit feature levels require
        // a corresponding artifact capability record and loader validation.
        let cpu = c"generic";
        let features = c"";
        // SAFETY: `target` was resolved above and all C string pointers are NUL-terminated.
        let target_machine = unsafe {
            LLVMCreateTargetMachine(
                target,
                triple_c.as_ptr(),
                cpu.as_ptr(),
                features.as_ptr(),
                match optimization {
                    crate::OptimizationLevel::None => LLVMCodeGenOptLevel::LLVMCodeGenLevelNone,
                    crate::OptimizationLevel::Default => {
                        if cfg!(debug_assertions) {
                            LLVMCodeGenOptLevel::LLVMCodeGenLevelLess
                        } else {
                            LLVMCodeGenOptLevel::LLVMCodeGenLevelAggressive
                        }
                    }
                    crate::OptimizationLevel::Full => {
                        LLVMCodeGenOptLevel::LLVMCodeGenLevelAggressive
                    }
                },
                LLVMRelocMode::LLVMRelocPIC,
                LLVMCodeModel::LLVMCodeModelDefault,
            )
        };
        if target_machine.is_null() {
            return Err("LLVM could not create the native target machine".into());
        }
        let module_name = c"wings_scalar";
        // SAFETY: Creates a fresh LLVM context, module, and target data layout; temporary
        // layout strings/objects are disposed before returning owned handles.
        let (context, module) = unsafe {
            let context = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(module_name.as_ptr(), context);
            LLVMSetTarget(module, triple_c.as_ptr());
            let data_layout = LLVMCreateTargetDataLayout(target_machine);
            let layout_string = LLVMCopyStringRepOfTargetData(data_layout);
            LLVMSetDataLayout(module, layout_string);
            LLVMDisposeMessage(layout_string);
            LLVMDisposeTargetData(data_layout);
            (context, module)
        };
        Ok(Self {
            context,
            module,
            target_machine,
            optimization,
            data: Vec::new(),
            functions: Vec::new(),
            frame_requirements: Vec::new(),
            frame_probes: Vec::new(),
            frame_threshold_placeholder: None,
            frame_hints: feedback.hints,
            inline_rejections: feedback.inline_rejections,
            anonymous_data: 0,
            debug: None,
            current_debug_scope: None,
        })
    }

    pub fn enable_debug_info(&mut self, source_files: &[String]) -> Result<(), String> {
        self.debug = Some(DebugInfo::new(self.module, source_files)?);
        Ok(())
    }

    pub fn attach_debug_function(
        &mut self,
        function: LLVMValueRef,
        name: &str,
        source: Option<wings_ir::SourceLocation>,
    ) {
        self.current_debug_scope = match (self.debug.as_mut(), source) {
            (Some(debug), Some(source)) => {
                debug.create_function(function, name, source.file, source.line)
            }
            _ => None,
        };
    }

    pub fn debug_location(
        &mut self,
        source: Option<wings_ir::SourceLocation>,
    ) -> Option<LLVMMetadataRef> {
        let source = source?;
        let scope = self.current_debug_scope?;
        self.debug
            .as_mut()?
            .location(scope, source.file, source.line)
    }

    pub fn target_config(&self) -> TargetConfig {
        TargetConfig
    }

    pub fn make_signature(&self) -> Signature {
        Signature::new()
    }

    pub fn make_context(&self) -> Context {
        Context {
            func: FunctionDecl::new(),
        }
    }

    pub fn declare_anonymous_data(
        &mut self,
        writable: bool,
        thread_local: bool,
    ) -> Result<DataId, String> {
        let name = format!(".Lwings_literal_{}", self.anonymous_data);
        self.anonymous_data += 1;
        self.declare_data(&name, Linkage::Local, writable, thread_local)
    }

    pub fn define_function(&mut self, id: FuncId, context: &mut Context) -> Result<(), String> {
        context.func.identifier = Some(id);
        let frame_pointer = c"frame-pointer";
        let fp_mode = c"non-leaf";
        // SAFETY: `self.context` and `id.function` belong to this live `ObjectModule`.
        unsafe {
            let attribute = LLVMCreateStringAttribute(
                self.context,
                frame_pointer.as_ptr(),
                frame_pointer.count_bytes() as u32,
                fp_mode.as_ptr(),
                fp_mode.count_bytes() as u32,
            );
            LLVMAddAttributeAtIndex(id.function, LLVMAttributeFunctionIndex, attribute);
        }
        Ok(())
    }

    pub fn discard_function(&mut self, id: FuncId) {
        // SAFETY: `id.function` was declared in `self.module` and is abandoned before emission.
        unsafe { LLVMDeleteFunction(id.function) };
    }

    pub fn clear_context(&mut self, _context: &mut Context) {}

    pub fn inline_rejected(&self, name: &str) -> bool {
        self.inline_rejections.contains(name)
    }

    pub fn alloc_frame_probe(&mut self, function: FuncId, margin_bytes: u32) -> (GlobalValue, i32) {
        let placeholder = *self.frame_threshold_placeholder.get_or_insert_with(|| {
            let name =
                CString::new("__wings_frame_thresholds_placeholder").expect("valid C global name");
            let ty = Type::I64.llvm(self.context);
            // SAFETY: `self.module` and `ty` belong to `self.context`; `name` is NUL-terminated.
            unsafe {
                let global = LLVMAddGlobal(self.module, ty, name.as_ptr());
                LLVMSetLinkage(global, LLVMLinkage::LLVMInternalLinkage);
                LLVMSetGlobalConstant(global, 1);
                LLVMSetAlignment(global, 8);
                global
            }
        });
        let slot = self.frame_probes.len();
        self.frame_probes.push((function.index, margin_bytes));
        (GlobalValue(placeholder), (slot * 8) as i32)
    }

    pub fn require_frame(
        &mut self,
        function: FuncId,
        logical_name: &str,
        max_bytes: u32,
        policy: FramePolicy,
    ) {
        self.frame_requirements.push(FrameRequirement {
            function: function.index,
            logical_name: logical_name.to_string(),
            max_bytes,
            policy,
        });
    }

    pub fn finish(mut self) -> ObjectProduct {
        if let Some(placeholder) = self.frame_threshold_placeholder.take() {
            let count = self.frame_probes.len().max(1) as u64;
            let elem_ty = Type::I64.llvm(self.context);
            let name = CString::new(emission::FRAME_THRESHOLDS_SYMBOL)
                .expect("valid frame thresholds symbol");
            // SAFETY: `self.module`, `elem_ty`, and `placeholder` belong to `self.context`;
            // opaque pointers make `placeholder` and `final_global` RAUW-compatible.
            unsafe {
                let array_ty = LLVMArrayType2(elem_ty, count);
                let final_global = LLVMAddGlobal(self.module, array_ty, name.as_ptr());
                let init = LLVMConstNull(array_ty);
                LLVMSetLinkage(final_global, LLVMLinkage::LLVMInternalLinkage);
                LLVMSetInitializer(final_global, init);
                LLVMSetGlobalConstant(final_global, 1);
                LLVMSetAlignment(final_global, 8);
                LLVMReplaceAllUsesWith(placeholder, final_global);
                LLVMDeleteGlobal(placeholder);
            }
        }
        if let Some(debug) = &self.debug {
            debug.finalize();
        }
        let product = emission::emit_object(
            self.module,
            self.target_machine,
            self.optimization,
            &self.functions,
            &self.frame_requirements,
            &self.frame_probes,
            &self.frame_hints,
        );
        drop(self.debug.take());
        product
    }
}

impl Drop for ObjectModule {
    fn drop(&mut self) {
        drop(self.debug.take());
        // SAFETY: `ObjectModule` exclusively owns `target_machine`, `module`, and `context`;
        // `DebugInfo` is dropped above before disposing `module` and `context`.
        unsafe {
            LLVMDisposeTargetMachine(self.target_machine);
            LLVMDisposeModule(self.module);
            LLVMContextDispose(self.context);
        }
    }
}

impl Module for ObjectModule {
    fn declare_function(
        &mut self,
        name: &str,
        linkage: Linkage,
        signature: &Signature,
    ) -> Result<FuncId, String> {
        let frame_hint = self.frame_hints.get(name).copied();
        let name = CString::new(name).map_err(|error| error.to_string())?;
        let signature = signature.lower(self.context);
        let linkage_enum = match linkage {
            Linkage::Local => LLVMLinkage::LLVMInternalLinkage,
            Linkage::Export => LLVMLinkage::LLVMExternalLinkage,
        };
        // SAFETY: `self.module`, `self.context`, and `signature.function_type` are live handles.
        let function = unsafe {
            let function = LLVMAddFunction(self.module, name.as_ptr(), signature.function_type);
            LLVMSetLinkage(function, linkage_enum);
            let kind = LLVMGetEnumAttributeKindForName(c"noinline".as_ptr(), 8);
            let noinline = LLVMCreateEnumAttribute(self.context, kind, 0);
            LLVMAddAttributeAtIndex(function, LLVMAttributeFunctionIndex, noinline);
            function
        };
        let index = self.functions.len();
        self.functions.push(FunctionRecord {
            name,
            hint: frame_hint,
        });
        Ok(FuncId {
            function,
            signature,
            index,
            frame_hint,
        })
    }

    fn declare_data(
        &mut self,
        name: &str,
        linkage: Linkage,
        writable: bool,
        _thread_local: bool,
    ) -> Result<DataId, String> {
        let name = CString::new(name).map_err(|error| error.to_string())?;
        self.data.push(DataEntry {
            name: name.to_string_lossy().into_owned(),
            linkage,
            writable,
            global: None,
        });
        Ok(DataId(self.data.len() - 1))
    }

    fn define_data(&mut self, id: DataId, data: &DataDescription) -> Result<(), String> {
        let entry = self
            .data
            .get_mut(id.0)
            .ok_or_else(|| "unknown LLVM data declaration".to_string())?;
        if entry.global.is_some() {
            return Err("LLVM data was defined more than once".into());
        }
        let name = CString::new(entry.name.as_str()).map_err(|error| error.to_string())?;
        let bytes = data.bytes();
        let linkage = match entry.linkage {
            Linkage::Local => LLVMLinkage::LLVMPrivateLinkage,
            Linkage::Export => LLVMLinkage::LLVMExternalLinkage,
        };
        // SAFETY: `self.context` and `self.module` are live; `bytes` matches `bytes.len()`.
        let global = unsafe {
            let initializer = LLVMConstStringInContext2(
                self.context,
                bytes.as_ptr().cast::<std::ffi::c_char>(),
                bytes.len(),
                1,
            );
            let global = LLVMAddGlobal(self.module, LLVMTypeOf(initializer), name.as_ptr());
            LLVMSetLinkage(global, linkage);
            LLVMSetInitializer(global, initializer);
            LLVMSetAlignment(global, data.align());
            LLVMSetGlobalConstant(global, LLVMBool::from(!entry.writable));
            global
        };
        entry.global = Some(global);
        Ok(())
    }

    fn declare_data_in_func(&self, id: DataId, _function: &mut FunctionDecl) -> GlobalValue {
        GlobalValue(
            self.data[id.0]
                .global
                .expect("literal data must be defined before use"),
        )
    }

    fn declare_func_in_func(&self, id: FuncId, _function: &mut FunctionDecl) -> FuncRef {
        id
    }
}

fn take_message(message: *mut std::ffi::c_char) -> String {
    if message.is_null() {
        return "LLVM operation failed".into();
    }
    // SAFETY: Caller passes a non-null LLVM-allocated NUL-terminated error string.
    unsafe {
        let text = CStr::from_ptr(message).to_string_lossy().into_owned();
        LLVMDisposeMessage(message);
        text
    }
}
