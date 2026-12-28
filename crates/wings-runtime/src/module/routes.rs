use super::ScalarModule;

#[derive(Default)]
pub(crate) struct ActorRoutes {
    pub(super) http: Option<wings_artifact::HttpTable>,
    pub(super) rpc: Option<Box<[usize]>>,
    names: Box<[String]>,
    lookups: Option<Box<[String]>>,
}

impl ActorRoutes {
    pub(super) fn from_manifest(
        actor: &str,
        exports: &[(String, String)],
        pid_targets: Option<&[(String, String)]>,
    ) -> Self {
        let names = exports
            .iter()
            .filter(|(_, target)| target == actor)
            .map(|(name, _)| name.clone())
            .collect();
        let lookups = pid_targets.map(|targets| {
            targets
                .iter()
                .filter(|(_, target)| target == actor)
                .map(|(method, _)| method.clone())
                .collect()
        });
        Self {
            http: None,
            rpc: None,
            names,
            lookups,
        }
    }

    pub(super) fn accepts(&self, name: &str, lookup: &str) -> bool {
        self.names.iter().any(|export| export == name)
            && self
                .lookups
                .as_ref()
                .is_none_or(|methods| methods.iter().any(|method| method == lookup))
    }
}

impl ScalarModule {
    pub(crate) fn http_table(&self) -> Option<&wings_artifact::HttpTable> {
        self.inner.routes.http.as_ref()
    }

    pub(crate) fn rpc_allowlist(&self) -> Option<&[usize]> {
        self.inner.routes.rpc.as_deref()
    }

    pub fn accepts_route(&self, name: &str, lookup: &str) -> bool {
        self.inner.routes.accepts(name, lookup)
    }
}

#[cfg(test)]
mod tests {
    use super::ActorRoutes;
    use crate::module::{ModuleData, ScalarModule};
    use std::sync::Arc;
    use wings_artifact::Manifest;

    fn module_with_routes(routes: ActorRoutes) -> ScalarModule {
        unsafe extern "C" fn entry(
            _state: i64,
            _a0: i64,
            _a1: i64,
            _a2: i64,
            _arguments: *const i64,
            _context: *mut wings_abi::ScalarContext,
        ) -> u32 {
            wings_abi::STATUS_OK
        }
        ScalarModule {
            inner: Arc::new(ModuleData {
                routes,
                manifest: Manifest {
                    format: wings_artifact::FORMAT_VERSION,
                    abi: wings_abi::SCALAR_ABI_VERSION,
                    target: wings_abi::host_target().unwrap().into(),
                    process: "Worker".into(),
                    schemas: wings_abi::TypeSchemas::default(),
                    state: wings_abi::ValueType::Int,
                    init_parameters: Vec::new(),
                    init_source_parameters: None,
                    handlers: Vec::new(),
                    functions: Vec::new(),
                    uses_heap: false,
                    capabilities: Vec::new(),
                    supervisor: None,
                },
                initializer: entry,
                entries: Box::new([]),
                direct_entries: Box::new([]),
                direct_meta: Box::new([]),
                aot_layouts: std::sync::OnceLock::new(),
                type_schemas: std::sync::OnceLock::new(),
                _image: None,
                lease: None,
            }),
        }
    }

    #[test]
    fn unrestricted_lookups_allow_exported_and_deny_non_exported() {
        let exports = vec![
            ("Worker".to_string(), "Worker".to_string()),
            ("Alias".to_string(), "Worker".to_string()),
            ("Other".to_string(), "Other".to_string()),
        ];
        let routes = ActorRoutes::from_manifest("Worker", &exports, None);
        assert!(routes.lookups.is_none());
        let module = module_with_routes(routes);

        assert!(module.accepts_route("Worker", "find"));
        assert!(module.accepts_route("Worker", "anything"));
        assert!(module.accepts_route("Alias", "lookup"));

        assert!(!module.accepts_route("Other", "find"));
        assert!(!module.accepts_route("Missing", "find"));
    }

    #[test]
    fn empty_pid_targets_deny_all_lookups_even_for_exported_names() {
        let exports = vec![
            ("Worker".to_string(), "Worker".to_string()),
            ("Other".to_string(), "Other".to_string()),
        ];

        // Explicit empty slice: Some([]) denies every lookup.
        let routes = ActorRoutes::from_manifest("Worker", &exports, Some(&[]));
        assert!(routes.lookups.as_deref().is_some_and(<[String]>::is_empty));
        let module = module_with_routes(routes);
        assert!(!module.accepts_route("Worker", "find"));
        assert!(!module.accepts_route("Worker", ""));
        assert!(!module.accepts_route("Other", "find"));

        // Non-empty slice targeting only another actor also yields Some([]) for "Worker".
        let targets = vec![("find".to_string(), "Other".to_string())];
        let filtered = ActorRoutes::from_manifest("Worker", &exports, Some(&targets));
        assert!(
            filtered
                .lookups
                .as_deref()
                .is_some_and(<[String]>::is_empty)
        );
        let module = module_with_routes(filtered);
        assert!(!module.accepts_route("Worker", "find"));
        assert!(!module.accepts_route("Other", "find"));
    }

    #[test]
    fn explicit_pid_targets_allow_matching_and_deny_mismatched_lookup_or_export() {
        let exports = vec![
            ("Worker".to_string(), "Worker".to_string()),
            ("Alias".to_string(), "Worker".to_string()),
            ("Other".to_string(), "Other".to_string()),
        ];
        let targets = vec![
            ("find".to_string(), "Worker".to_string()),
            ("find_other".to_string(), "Other".to_string()),
        ];
        let routes = ActorRoutes::from_manifest("Worker", &exports, Some(&targets));
        let module = module_with_routes(routes);

        assert!(module.accepts_route("Worker", "find"));
        assert!(module.accepts_route("Alias", "find"));

        assert!(!module.accepts_route("Worker", "other"));
        assert!(!module.accepts_route("Worker", "find_other"));
        assert!(!module.accepts_route("Other", "find"));
        assert!(!module.accepts_route("Missing", "find"));
    }
}
