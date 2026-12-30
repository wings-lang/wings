mod entries;
pub(crate) mod image;
mod lease;
pub(crate) use lease::ModuleLease;
pub(crate) mod path;
mod routes;

use image::LoadedCodeImage;
use routes::ActorRoutes;

pub(crate) use entries::{DirectHandlerMeta, HandlerFastMeta};
use entries::{optional_entry_symbol, required_entry_symbol};
use std::path::Path;
use std::sync::Arc;
use wings_abi::{DirectScalarEntry, ScalarEntry};
use wings_artifact::{
    ArtifactManifest, Handler, MAX_LIBRARY_BYTES, Manifest, direct_handler_symbol,
    direct_meta_symbol, handler_symbol, initializer_symbol, library_name,
};

use crate::{ResourceAccount, ResourceLevel, ScalarProcess, check_status};

const DIRECT_META_ENTRY_BYTES: usize = 16;

#[derive(Clone)]
pub struct ScalarModule {
    pub(crate) inner: Arc<ModuleData>,
}

pub(crate) struct ModuleData {
    pub manifest: Manifest,
    pub routes: ActorRoutes,
    pub initializer: ScalarEntry,
    pub entries: Box<[ScalarEntry]>,
    pub direct_entries: Box<[Option<DirectScalarEntry>]>,
    pub direct_meta: Box<[DirectHandlerMeta]>,
    pub aot_layouts: std::sync::OnceLock<Arc<crate::aot_heap::SharedAotLayouts>>,
    pub type_schemas: std::sync::OnceLock<Arc<wings_abi::TypeSchemas>>,
    pub _image: Option<Arc<LoadedCodeImage>>,
    pub lease: Option<Arc<ModuleLease>>,
}

type OpenedLibrary = (
    std::path::PathBuf,
    Arc<LoadedCodeImage>,
    Option<Arc<ModuleLease>>,
);

#[derive(Clone)]
pub struct HandlerId {
    pub(crate) module: ScalarModule,
    pub(crate) index: usize,
    pub(crate) meta: HandlerFastMeta,
}

impl ScalarModule {
    /// # Safety
    /// The library must contain trusted Wings scalar code matching its manifest.
    /// Entries must honor the ABI and execution controls without unwinding,
    /// out-of-bounds access, or exceeding the fixed execution stack. Failed
    /// slow paths must return normally without writing candidate output.
    /// Shadow frames and slots must be valid aligned live storage, with all
    /// live references published and the previous chain restored on every return.
    /// Code must not retain external callbacks, start background native threads,
    /// or run native destructors after its last module owner is dropped.
    /// Different processes may call entries concurrently on different threads.
    /// Code must not depend on loading-thread TLS or mutable native globals,
    /// and the library must permit final unloading on any owner thread.
    pub unsafe fn load_trusted(directory: &Path) -> Result<Self, String> {
        // SAFETY: Caller upholds `load_trusted`'s native-code and ABI contract.
        unsafe { Self::load_single(directory, None) }
    }

    /// # Safety
    /// The same native code and lifetime requirements as `load_trusted` apply.
    /// The trusted artifact must remain unchanged during validation and loading.
    pub unsafe fn load_accounted(
        directory: &Path,
        runtime: &ResourceAccount,
    ) -> Result<Self, String> {
        // SAFETY: Caller upholds `load_accounted`'s native-code and artifact-immutability contract.
        unsafe { Self::load_single(directory, Some(runtime)) }
    }

    /// # Safety
    /// Every actor in the artifact must satisfy the same trusted native code
    /// and lifetime requirements as `load_trusted`.
    pub unsafe fn load_bundle_trusted(directory: &Path) -> Result<(Vec<Self>, usize), String> {
        // SAFETY: Caller upholds `load_bundle_trusted`'s contract for every actor in the artifact.
        unsafe { Self::load_artifact(directory, None) }
    }

    /// # Safety
    /// Every actor in the artifact must satisfy the same trusted native code
    /// and lifetime requirements as `load_accounted`.
    pub unsafe fn load_bundle_accounted(
        directory: &Path,
        runtime: &ResourceAccount,
    ) -> Result<(Vec<Self>, usize), String> {
        // SAFETY: Caller upholds `load_bundle_accounted`'s contract for every actor in the artifact.
        unsafe { Self::load_artifact(directory, Some(runtime)) }
    }

    unsafe fn load_single(
        directory: &Path,
        runtime: Option<&ResourceAccount>,
    ) -> Result<Self, String> {
        // SAFETY: Caller upholds the trusted native-code and ABI contract for `directory`.
        let (mut modules, _) = unsafe { Self::load_artifact(directory, runtime) }?;
        if modules.len() != 1 {
            return Err(format!(
                "expected single-actor artifact, found {} actors",
                modules.len()
            ));
        }
        Ok(modules.swap_remove(0))
    }

    unsafe fn load_artifact(
        directory: &Path,
        runtime: Option<&ResourceAccount>,
    ) -> Result<(Vec<Self>, usize), String> {
        let (resolved, library, lease) = Self::open_library(directory, runtime)?;
        let artifact = ArtifactManifest::read(&resolved)?;
        // SAFETY: Caller upholds the trusted native-code contract for `library` and `artifact`.
        unsafe { Self::resolve_artifact(artifact, library, lease) }
    }

    /// # Safety
    /// The embedded object must be trusted native code matching the supplied
    /// artifact manifest and must satisfy the execution contract of `load_trusted`.
    pub unsafe fn load_embedded_accounted(
        manifest: &[u8],
        object: &[u8],
        runtime: &ResourceAccount,
    ) -> Result<(Vec<Self>, usize), String> {
        let mut lease = ModuleLease::new(runtime)?;
        lease.reserve_library(object.len() as u64)?;
        let artifact = ArtifactManifest::decode(manifest)?;
        let library = Arc::new(LoadedCodeImage::load_bytes(object, Some(runtime))?);
        lease.release_library();
        // SAFETY: Caller guarantees `object` is trusted native code matching `manifest`.
        unsafe { Self::resolve_artifact(artifact, library, Some(Arc::new(lease))) }
    }

    unsafe fn resolve_artifact(
        artifact: ArtifactManifest,
        library: Arc<LoadedCodeImage>,
        lease: Option<Arc<ModuleLease>>,
    ) -> Result<(Vec<Self>, usize), String> {
        let entry_idx = artifact
            .actors
            .iter()
            .position(|actor| actor.process == artifact.entry)
            .ok_or("artifact entry actor missing")?;
        let mut modules = Vec::new();
        modules
            .try_reserve_exact(artifact.actors.len())
            .map_err(|error| error.to_string())?;
        let mut http = artifact.http_route;
        let mut rpc = artifact.rpc.map(Vec::into_boxed_slice);
        for (actor_idx, manifest) in artifact.actors.into_iter().enumerate() {
            let mut routes = ActorRoutes::from_manifest(
                &manifest.process,
                &artifact.exports,
                artifact.pid_targets.as_deref(),
            );
            if actor_idx == entry_idx {
                routes.http = http.take();
                routes.rpc = rpc.take();
            }
            // SAFETY: Caller guarantees `library` contains trusted entries matching `manifest`.
            let module = unsafe {
                Self::resolve_symbols(
                    manifest,
                    routes,
                    Arc::clone(&library),
                    lease.clone(),
                    actor_idx,
                )
            }?;
            modules.push(module);
        }
        Ok((modules, entry_idx))
    }

    fn open_library(
        directory: &Path,
        runtime: Option<&ResourceAccount>,
    ) -> Result<OpenedLibrary, String> {
        let mut lease = runtime.map(ModuleLease::new).transpose()?;
        let directory = if lease.is_some() {
            crate::module::path::resolve(directory)?
        } else {
            directory
                .canonicalize()
                .map_err(|error| error.to_string())?
        };
        let library_path = directory.join(library_name());
        let metadata = library_path
            .symlink_metadata()
            .map_err(|error| error.to_string())?;
        if !metadata.is_file() || metadata.len() > MAX_LIBRARY_BYTES {
            return Err("artifact library must be a regular file of at most 64 MiB".into());
        }
        if let Some(lease) = lease.as_mut() {
            lease.reserve_library(metadata.len())?;
        }
        let image = Arc::new(LoadedCodeImage::load(
            &library_path,
            metadata.len(),
            lease.as_ref().map(|l| &l.runtime),
        )?);
        if let Some(lease) = lease.as_mut() {
            lease.release_library();
        }
        Ok((directory, image, lease.map(Arc::new)))
    }

    unsafe fn resolve_symbols(
        manifest: Manifest,
        routes: ActorRoutes,
        image: Arc<LoadedCodeImage>,
        lease: Option<Arc<ModuleLease>>,
        actor_index: usize,
    ) -> Result<Self, String> {
        let init_sym = initializer_symbol(actor_index);
        let meta_sym = direct_meta_symbol(actor_index);
        let init_ptr = required_entry_symbol(&image, &init_sym, "initializer")?;
        // SAFETY: `init_ptr` is a validated RX symbol in `image` with the `ScalarEntry` ABI signature.
        let initializer: ScalarEntry = unsafe { std::mem::transmute(init_ptr) };
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(manifest.handlers.len())
            .map_err(|error| error.to_string())?;
        let mut direct_entries = Vec::new();
        direct_entries
            .try_reserve_exact(manifest.handlers.len())
            .map_err(|error| error.to_string())?;
        for index in 0..manifest.handlers.len() {
            let h_sym = handler_symbol(actor_index, index);
            let d_sym = direct_handler_symbol(actor_index, index);
            let h_ptr = required_entry_symbol(&image, &h_sym, "handler")?;
            // SAFETY: `h_ptr` is a validated RX symbol in `image` with the `ScalarEntry` ABI signature.
            entries.push(unsafe { std::mem::transmute::<*const u8, ScalarEntry>(h_ptr) });
            let direct = optional_entry_symbol(&image, &d_sym)?.map(|ptr| {
                // SAFETY: `ptr` is a validated RX symbol in `image` with the `DirectScalarEntry` signature.
                unsafe { std::mem::transmute::<*const u8, DirectScalarEntry>(ptr) }
            });
            direct_entries.push(direct);
        }
        let mut direct_meta = Vec::new();
        if let Some(meta_ptr) = image.symbol(&meta_sym) {
            let metadata_bytes = manifest
                .handlers
                .len()
                .checked_mul(DIRECT_META_ENTRY_BYTES)
                .ok_or("direct metadata size overflow")?;
            let available = image
                .symbol_available(&meta_sym)
                .ok_or_else(|| format!("direct metadata has no mapped section: {meta_sym}"))?;
            if available < metadata_bytes {
                return Err(format!(
                    "direct metadata symbol is shorter than the manifest: {meta_sym}"
                ));
            }
            direct_meta
                .try_reserve_exact(manifest.handlers.len())
                .map_err(|error| error.to_string())?;
            let base_ptr = meta_ptr.cast::<u64>();
            for (index, handler) in manifest.handlers.iter().enumerate() {
                let has_ref_boundary = handler
                    .reply
                    .is_some_and(wings_abi::ValueType::is_reference)
                    || handler.parameters.iter().any(|(_, ty)| ty.is_reference());
                direct_meta.push(if has_ref_boundary {
                    DirectHandlerMeta::default()
                } else {
                    // SAFETY: `available >= manifest.handlers.len() * 16` bounds `(index * 2 + 1) * 8 + 8`.
                    let (base_steps, flags) = unsafe {
                        (
                            base_ptr.add(index * 2).read_unaligned(),
                            base_ptr.add(index * 2 + 1).read_unaligned(),
                        )
                    };
                    DirectHandlerMeta { base_steps, flags }
                });
            }
        }
        Ok(Self {
            inner: Arc::new(ModuleData {
                manifest,
                routes,
                initializer,
                entries: entries.into_boxed_slice(),
                direct_entries: direct_entries.into_boxed_slice(),
                direct_meta: direct_meta.into_boxed_slice(),
                aot_layouts: std::sync::OnceLock::new(),
                type_schemas: std::sync::OnceLock::new(),
                _image: Some(image),
                lease,
            }),
        })
    }

    pub(crate) fn validate_runtime(&self, account: &ResourceAccount) -> Result<(), String> {
        if self
            .inner
            .lease
            .as_ref()
            .is_some_and(|lease| !lease.runtime.same_runtime(account))
        {
            return Err("module belongs to a different runtime account".into());
        }
        if self.inner.lease.is_none() && account.has_accounted_root() {
            return Err("accounted runtime requires an accounted module".into());
        }
        Ok(())
    }

    pub(crate) fn validate_pool(&self, pool: &crate::StackPool) -> Result<(), String> {
        if let Some(account) = pool.account() {
            self.validate_runtime(account)?;
        }
        if self.inner.lease.is_some()
            && !pool
                .account()
                .is_some_and(|account| account.level() == ResourceLevel::Process)
        {
            return Err("accounted module requires a process-accounted stack pool".into());
        }
        Ok(())
    }

    pub fn manifest(&self) -> &Manifest {
        &self.inner.manifest
    }

    pub(crate) fn shared_type_schemas(&self) -> Arc<wings_abi::TypeSchemas> {
        Arc::clone(
            self.inner
                .type_schemas
                .get_or_init(|| Arc::new(self.inner.manifest.schemas.clone())),
        )
    }

    pub fn handler(&self, name: &str) -> Result<HandlerId, String> {
        match self.handler_checked(name) {
            Ok(id) => Ok(id),
            Err(crate::RuntimeError::UnknownHandler) => Err(format!("unknown handler {name}")),
            Err(err) => Err(String::from(err)),
        }
    }

    pub(crate) fn handler_checked(&self, name: &str) -> Result<HandlerId, crate::RuntimeError> {
        if !wings_artifact::valid_name(name) {
            return Err(crate::RuntimeError::InvalidArguments(
                "invalid handler name",
            ));
        }
        let index = self
            .inner
            .manifest
            .handlers
            .iter()
            .position(|handler| handler.name == name)
            .ok_or(crate::RuntimeError::UnknownHandler)?;
        let meta = HandlerFastMeta::from_schema(&self.inner.manifest.handlers[index]);
        Ok(HandlerId {
            module: self.clone(),
            index,
            meta,
        })
    }

    pub(crate) fn handler_by_index(&self, index: usize) -> Result<HandlerId, crate::RuntimeError> {
        let schema = self
            .inner
            .manifest
            .handlers
            .get(index)
            .ok_or(crate::RuntimeError::InvalidHandler)?;
        Ok(HandlerId {
            module: self.clone(),
            index,
            meta: HandlerFastMeta::from_schema(schema),
        })
    }

    pub fn raw_initializer(&self) -> ScalarEntry {
        self.inner.initializer
    }

    pub fn raw_handler_entry(&self, index: usize) -> Option<ScalarEntry> {
        self.inner.entries.get(index).copied()
    }

    pub fn has_symbol(&self, name: &str) -> bool {
        self.inner
            ._image
            .as_ref()
            .is_some_and(|image| image.symbol(name).is_some())
    }

    pub fn instantiate(&self) -> Result<ScalarProcess, String> {
        if self.inner.lease.is_some() {
            return Err(
                "accounted module requires an explicitly configured process-accounted stack pool"
                    .into(),
            );
        }
        self.instantiate_in_pool(&crate::execution::default_stack_pool()?)
    }

    pub fn instantiate_in_pool(&self, pool: &crate::StackPool) -> Result<ScalarProcess, String> {
        self.instantiate_owned(pool, None)
    }

    fn instantiate_owned(
        &self,
        pool: &crate::StackPool,
        heap: Option<Box<crate::aot_heap::AotHeap>>,
    ) -> Result<ScalarProcess, String> {
        self.instantiate_owned_with_args_budget(
            pool,
            heap,
            &[],
            crate::message_values::ListPayload::empty_ref(),
            &crate::message_values::BytePayload::default(),
            crate::MessageTransferBudget::default(),
        )
    }

    fn validate_init_payload(
        &self,
        arguments: &[i64],
        lists: &crate::message_values::ListPayload,
        bytes: &crate::message_values::BytePayload,
        budget: crate::MessageTransferBudget,
    ) -> Result<bool, String> {
        crate::message_values::validate_message_payload_with_budget(
            &self.inner.manifest.init_parameters,
            arguments,
            false,
            true,
            lists,
            bytes,
            self.inner.manifest.schema_set(),
            budget,
        )
        .map_err(String::from)?;
        let m = &self.inner.manifest;
        Ok(m.uses_heap
            || m.state.is_reference()
            || m.init_parameters.iter().any(|(_, ty)| ty.is_reference()))
    }

    pub(crate) fn instantiate_owned_with_args_budget(
        &self,
        pool: &crate::StackPool,
        heap: Option<Box<crate::aot_heap::AotHeap>>,
        arguments: &[i64],
        lists: &crate::message_values::ListPayload,
        bytes: &crate::message_values::BytePayload,
        budget: crate::MessageTransferBudget,
    ) -> Result<ScalarProcess, String> {
        self.validate_pool(pool)?;
        let needs_heap = self.validate_init_payload(arguments, lists, bytes, budget)?;
        let mut heap = match heap {
            Some(heap) => Some(heap),
            None if needs_heap => {
                let account = pool
                    .account()
                    .filter(|account| account.level() == ResourceLevel::Process)
                    .ok_or(
                        "heap-using modules require a process-accounted stack pool or an \
                         explicitly configured accounted heap",
                    )?;
                Some(self.allocate_heap(account, crate::DEFAULT_HEAP_RECORDS)?)
            }
            None => None,
        };
        if let Some(h) = heap.as_deref_mut() {
            h.set_transfer_budget(budget)?;
        }
        let (status, output, mut heap) =
            crate::execution::initialize_with_args(self, pool, heap, arguments, lists, bytes)?;
        check_status(status)?;
        crate::commit_state(self.inner.manifest.state, &mut heap, output.state)?;
        Ok(ScalarProcess {
            module: self.clone(),
            account: pool
                .account()
                .filter(|account| account.level() == ResourceLevel::Process)
                .cloned(),
            state: output.state,
            failed: false,
            heap,
            pool: Some(pool.clone()),
        })
    }

    pub(crate) fn shared_aot_layouts(
        &self,
    ) -> Result<Arc<crate::aot_heap::SharedAotLayouts>, String> {
        if let Some(existing) = self.inner.aot_layouts.get() {
            return Ok(Arc::clone(existing));
        }
        let built = crate::aot_heap::SharedAotLayouts::build(self.inner.manifest.schema_set())?;
        let _ = self.inner.aot_layouts.set(Arc::clone(&built));
        Ok(Arc::clone(self.inner.aot_layouts.get().unwrap_or(&built)))
    }

    fn allocate_heap(
        &self,
        account: &crate::ResourceAccount,
        capacity: usize,
    ) -> Result<Box<crate::aot_heap::AotHeap>, String> {
        let shared_layouts = self.shared_aot_layouts()?;
        crate::aot_heap::AotHeap::new_with_shared_layouts(account, capacity, &shared_layouts)
    }

    pub fn instantiate_with_heap(
        &self,
        pool: &crate::StackPool,
        account: &crate::ResourceAccount,
        capacity: usize,
    ) -> Result<ScalarProcess, String> {
        self.validate_runtime(account)?;
        if !pool.is_for_process(account) {
            return Err("AOT heap requires a stack pool bound to the same process account".into());
        }
        let heap = self.allocate_heap(account, capacity)?;
        self.instantiate_owned(pool, Some(heap))
    }

    pub(crate) fn instantiate_detached_with_args_budget(
        &self,
        account: &crate::ResourceAccount,
        heap_records: Option<usize>,
        arguments: &[i64],
        lists: &crate::message_values::ListPayload,
        bytes: &crate::message_values::BytePayload,
        budget: crate::MessageTransferBudget,
    ) -> Result<crate::DetachedProcess, String> {
        self.validate_runtime(account)?;
        let needs_heap = self.validate_init_payload(arguments, lists, bytes, budget)?;
        let heap_records = heap_records.or(needs_heap.then_some(crate::DEFAULT_HEAP_RECORDS));
        let mut heap = heap_records
            .map(|capacity| self.allocate_heap(account, capacity))
            .transpose()?;
        if let Some(h) = heap.as_deref_mut() {
            h.set_transfer_budget(budget)?;
        }
        let (status, output, mut heap) =
            crate::execution::initialize_direct_with_args(self, heap, arguments, lists, bytes)?;
        check_status(status)?;
        crate::commit_state(self.inner.manifest.state, &mut heap, output.state)?;
        Ok(crate::DetachedProcess::from_initialized(
            self.clone(),
            Some(account.clone()),
            output.state,
            heap,
        ))
    }
    #[inline]
    pub(crate) fn direct_max_steps(
        &self,
        index: usize,
        heap: Option<&crate::aot_heap::AotHeap>,
    ) -> Option<u64> {
        self.inner
            .direct_meta
            .get(index)
            .copied()
            .and_then(|meta| meta.max_steps(heap))
    }

    #[inline]
    pub(crate) fn direct_uses_inline_effects(&self, index: usize) -> bool {
        self.inner
            .direct_meta
            .get(index)
            .copied()
            .is_some_and(DirectHandlerMeta::uses_inline_effects)
    }
}

impl HandlerId {
    pub fn schema(&self) -> &Handler {
        &self.module.inner.manifest.handlers[self.index]
    }

    #[inline]
    pub(crate) fn fast_meta(&self) -> HandlerFastMeta {
        self.meta
    }
}

#[cfg(test)]
mod tests;
