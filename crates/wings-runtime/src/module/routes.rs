use super::ScalarModule;

#[derive(Default)]
pub(crate) struct ActorRoutes {
    pub(super) http: Option<wings_artifact::HttpTable>,
    pub(super) rpc: Option<Box<[usize]>>,
    names: Box<[String]>,
    lookups: Option<Box<[String]>>,
}

impl ActorRoutes {
    pub(super) fn single(actor: &str) -> Self {
        Self {
            http: None,
            rpc: None,
            names: Box::new([actor.to_owned()]),
            lookups: None,
        }
    }

    pub(super) fn bundle(
        actor: &str,
        exports: &[(String, String)],
        pid_targets: &[(String, String)],
    ) -> Self {
        let names_for = |items: &[(String, String)]| {
            items
                .iter()
                .filter(|(_, target)| target == actor)
                .map(|(name, _)| name.clone())
                .collect()
        };
        Self {
            http: None,
            rpc: None,
            names: names_for(exports),
            lookups: Some(names_for(pid_targets)),
        }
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
        let routes = &self.inner.routes;
        routes.names.iter().any(|export| export == name)
            && routes
                .lookups
                .as_ref()
                .is_none_or(|methods| methods.iter().any(|method| method == lookup))
    }
}
