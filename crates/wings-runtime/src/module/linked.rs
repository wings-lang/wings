use std::sync::Arc;

use wings_abi::{DirectScalarEntry, ScalarEntry};
use wings_artifact::{ArtifactManifest, Manifest, direct_meta_symbol};

use super::entries::DirectHandlerMeta;
use super::lease::ModuleLease;
use super::routes::ActorRoutes;
use super::{DIRECT_META_ENTRY_BYTES, ModuleData, ScalarModule};
use crate::ResourceAccount;

const _: () =
    assert!(std::mem::size_of::<Option<DirectScalarEntry>>() == std::mem::size_of::<*const ()>());

/// Static C ABI descriptor for one directly linked actor in a `build-exe` binary.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinkedActor {
    pub initializer: ScalarEntry,
    pub handlers: *const ScalarEntry,
    pub handler_count: usize,
    pub direct_handlers: *const Option<DirectScalarEntry>,
    pub direct_meta: *const u64,
    pub direct_meta_bytes: usize,
}

// SAFETY: `LinkedActor` points exclusively to immutable static code and read-only
// metadata tables linked into the executable image by the host linker.
unsafe impl Send for LinkedActor {}
// SAFETY: All referenced functions and read-only metadata tables are immutable.
unsafe impl Sync for LinkedActor {}

/// Decodes and validates a direct-handler metadata array against `manifest`.
///
/// # Safety
/// `meta_ptr` must be valid for `available` readable bytes.
pub(super) unsafe fn decode_direct_meta(
    manifest: &Manifest,
    meta_ptr: *const u8,
    available: usize,
    meta_sym: &str,
) -> Result<Vec<DirectHandlerMeta>, String> {
    let metadata_bytes = manifest
        .handlers
        .len()
        .checked_mul(DIRECT_META_ENTRY_BYTES)
        .ok_or("direct metadata size overflow")?;
    if available < metadata_bytes {
        return Err(format!(
            "direct metadata symbol is shorter than the manifest: {meta_sym}"
        ));
    }
    let mut direct_meta = Vec::new();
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
    Ok(direct_meta)
}

impl ScalarModule {
    /// Loads actors whose native object code was linked directly into the host
    /// executable by `wings build-exe`, avoiding anonymous executable mappings
    /// while preserving full manifest validation, metadata bounds checks, and
    /// runtime image accounting.
    ///
    /// # Safety
    /// Every function pointer and metadata table in `actors` must point to
    /// trusted, immutable static native code and read-only metadata matching
    /// `manifest`, honoring the execution contract of `load_trusted`.
    pub unsafe fn load_linked_accounted(
        manifest: &[u8],
        actors: &[LinkedActor],
        image_bytes: u64,
        runtime: &ResourceAccount,
    ) -> Result<(Vec<Self>, usize), String> {
        let mut lease = ModuleLease::new(runtime)?;
        lease.reserve_image(image_bytes)?;
        let artifact = ArtifactManifest::decode(manifest)?;
        if actors.len() != artifact.actors.len() {
            return Err(format!(
                "linked actor count ({}) does not match manifest ({})",
                actors.len(),
                artifact.actors.len()
            ));
        }
        let entry_idx = artifact
            .actors
            .iter()
            .position(|actor| actor.process == artifact.entry)
            .ok_or("artifact entry actor missing")?;
        let lease = Arc::new(lease);
        let mut modules = Vec::new();
        modules
            .try_reserve_exact(artifact.actors.len())
            .map_err(|error| error.to_string())?;
        let mut http = artifact.http_route;
        let mut rpc = artifact.rpc.map(Vec::into_boxed_slice);
        for (actor_idx, (actor_manifest, linked)) in
            artifact.actors.into_iter().zip(actors.iter()).enumerate()
        {
            if linked.handler_count != actor_manifest.handlers.len() {
                return Err(format!(
                    "linked handler count ({}) does not match manifest ({}) for actor {}",
                    linked.handler_count,
                    actor_manifest.handlers.len(),
                    actor_manifest.process
                ));
            }
            let mut entries = Vec::new();
            entries
                .try_reserve_exact(linked.handler_count)
                .map_err(|error| error.to_string())?;
            let mut direct_entries = Vec::new();
            direct_entries
                .try_reserve_exact(linked.handler_count)
                .map_err(|error| error.to_string())?;
            if linked.handler_count > 0 {
                if linked.handlers.is_null() || linked.direct_handlers.is_null() {
                    return Err(format!(
                        "missing linked handler table for actor {}",
                        actor_manifest.process
                    ));
                }
                // SAFETY: Caller guarantees `linked.handlers` and `linked.direct_handlers`
                // are static arrays of `linked.handler_count` entries matching the manifest.
                let handler_slice =
                    unsafe { std::slice::from_raw_parts(linked.handlers, linked.handler_count) };
                // SAFETY: Verified non-null and bounded by `linked.handler_count` above.
                let direct_slice = unsafe {
                    std::slice::from_raw_parts(linked.direct_handlers, linked.handler_count)
                };
                entries.extend_from_slice(handler_slice);
                direct_entries.extend_from_slice(direct_slice);
            }
            let direct_meta = if !linked.direct_meta.is_null() {
                // SAFETY: Caller guarantees `linked.direct_meta` points to `linked.direct_meta_bytes`
                // readable static metadata bytes.
                unsafe {
                    decode_direct_meta(
                        &actor_manifest,
                        linked.direct_meta.cast::<u8>(),
                        linked.direct_meta_bytes,
                        &direct_meta_symbol(actor_idx),
                    )?
                }
            } else {
                Vec::new()
            };
            let mut routes = ActorRoutes::from_manifest(
                &actor_manifest.process,
                &artifact.exports,
                artifact.pid_targets.as_deref(),
            );
            if actor_idx == entry_idx {
                routes.http = http.take();
                routes.rpc = rpc.take();
            }
            modules.push(Self {
                inner: Arc::new(ModuleData {
                    manifest: actor_manifest,
                    routes,
                    initializer: linked.initializer,
                    entries: entries.into_boxed_slice(),
                    direct_entries: direct_entries.into_boxed_slice(),
                    direct_meta: direct_meta.into_boxed_slice(),
                    aot_layouts: std::sync::OnceLock::new(),
                    type_schemas: std::sync::OnceLock::new(),
                    _image: None,
                    lease: Some(Arc::clone(&lease)),
                }),
            });
        }
        Ok((modules, entry_idx))
    }
}
