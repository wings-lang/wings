//! Minimal DWARF line-table metadata backed by LLVM's C DI builder.

use std::collections::HashMap;
use std::ffi::CString;
use std::path::Path;

use llvm_sys::debuginfo::*;
use llvm_sys::prelude::*;

pub(crate) struct DebugInfo {
    builder: LLVMDIBuilderRef,
    context: LLVMContextRef,
    files: Vec<LLVMMetadataRef>,
    compile_unit: LLVMMetadataRef,
    subprogram_files: HashMap<usize, u32>,
    lexical_blocks: HashMap<(usize, u32), LLVMMetadataRef>,
    locations: HashMap<(usize, u32, u32), LLVMMetadataRef>,
}

impl DebugInfo {
    pub(crate) fn new(module: LLVMModuleRef, paths: &[String]) -> Result<Self, String> {
        let Some((first, rest)) = paths.split_first() else {
            return Err("debug info requires at least one source file".into());
        };
        // SAFETY: `module` is a valid live LLVM module owned by `ObjectModule`.
        let builder = unsafe { LLVMCreateDIBuilder(module) };
        if builder.is_null() {
            return Err("LLVM could not create a debug info builder".into());
        }
        // SAFETY: `module` is non-null and bound to a live LLVM context.
        let context = unsafe { llvm_sys::core::LLVMGetModuleContext(module) };
        let mut files = Vec::with_capacity(paths.len());
        for path in std::iter::once(first).chain(rest) {
            files.push(create_file(builder, path));
        }
        let producer = b"wings\0";
        let flags = b"";
        // SAFETY: `builder` and `files[0]` belong to `module`; byte slices match their lengths.
        let compile_unit = unsafe {
            LLVMDIBuilderCreateCompileUnit(
                builder,
                LLVMDWARFSourceLanguage::LLVMDWARFSourceLanguageRust,
                files[0],
                producer.as_ptr().cast(),
                producer.len() - 1,
                0,
                flags.as_ptr().cast(),
                flags.len(),
                0,
                std::ptr::null(),
                0,
                LLVMDWARFEmissionKind::LLVMDWARFEmissionKindLineTablesOnly,
                0,
                0,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
            )
        };
        Ok(Self {
            builder,
            context,
            files,
            compile_unit,
            subprogram_files: HashMap::new(),
            lexical_blocks: HashMap::new(),
            locations: HashMap::new(),
        })
    }

    pub(crate) fn create_function(
        &mut self,
        function: LLVMValueRef,
        name: &str,
        file: u32,
        line: u32,
    ) -> Option<LLVMMetadataRef> {
        let file_meta = *self.files.get(file as usize)?;
        let name = CString::new(name).ok()?;
        let mut no_types: [LLVMMetadataRef; 0] = [];
        // SAFETY: `self.builder`, `self.compile_unit`, `file_meta`, and `function` all belong to
        // the same live module, and `name` is valid UTF-8 with an exact byte length.
        let subprogram = unsafe {
            let subroutine = LLVMDIBuilderCreateSubroutineType(
                self.builder,
                file_meta,
                no_types.as_mut_ptr(),
                0,
                LLVMDIFlagZero,
            );
            let subprogram = LLVMDIBuilderCreateFunction(
                self.builder,
                self.compile_unit,
                name.as_ptr(),
                name.as_bytes().len(),
                name.as_ptr(),
                name.as_bytes().len(),
                file_meta,
                line,
                subroutine,
                0,
                1,
                line,
                LLVMDIFlagZero,
                0,
            );
            LLVMSetSubprogram(function, subprogram);
            subprogram
        };
        self.subprogram_files.insert(subprogram as usize, file);
        Some(subprogram)
    }

    pub(crate) fn location(
        &mut self,
        scope: LLVMMetadataRef,
        file: u32,
        line: u32,
    ) -> Option<LLVMMetadataRef> {
        let base_file = *self.subprogram_files.get(&(scope as usize))?;
        let scope = if file == base_file {
            scope
        } else {
            let file_meta = *self.files.get(file as usize)?;
            let key = (scope as usize, file);
            if let Some(&block) = self.lexical_blocks.get(&key) {
                block
            } else {
                // SAFETY: `self.builder`, `scope`, and `file_meta` belong to the live module.
                let block = unsafe {
                    LLVMDIBuilderCreateLexicalBlock(self.builder, scope, file_meta, line, 0)
                };
                self.lexical_blocks.insert(key, block);
                block
            }
        };
        let key = (scope as usize, file, line);
        if let Some(&location) = self.locations.get(&key) {
            return Some(location);
        }
        // SAFETY: `self.context` and `scope` are live handles from the same LLVM context.
        let location = unsafe {
            LLVMDIBuilderCreateDebugLocation(self.context, line, 0, scope, std::ptr::null_mut())
        };
        self.locations.insert(key, location);
        Some(location)
    }

    pub(crate) fn finalize(&self) {
        // SAFETY: `self.builder` is live and finalized before module emission/disposal.
        unsafe { LLVMDIBuilderFinalize(self.builder) };
    }
}

impl Drop for DebugInfo {
    fn drop(&mut self) {
        // SAFETY: `self.builder` is uniquely owned by `self` and dropped before its module.
        unsafe { LLVMDisposeDIBuilder(self.builder) };
    }
}

fn create_file(builder: LLVMDIBuilderRef, path: &str) -> LLVMMetadataRef {
    let path = Path::new(path);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    let directory = path
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = CString::new(name).unwrap_or_else(|_| CString::new("").unwrap());
    let directory = CString::new(directory).unwrap_or_else(|_| CString::new("").unwrap());
    // SAFETY: `builder` is live and `name`/`directory` pointers match their byte lengths.
    unsafe {
        LLVMDIBuilderCreateFile(
            builder,
            name.as_ptr(),
            name.as_bytes().len(),
            directory.as_ptr(),
            directory.as_bytes().len(),
        )
    }
}
