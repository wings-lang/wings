use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use wings_abi::ValueType;

use super::{BundleManifest, Manifest};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpTable {
    pub lookup: usize,
    pub target: usize,
    pub actions: Vec<usize>,
}

impl BundleManifest {
    pub fn compile_route(&self, spec: &str) -> Result<HttpTable, String> {
        let mut parts = spec.split(':');
        let (Some(method), Some(alias), Some(names), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("http_route requires lookup:Actor:handler,...".into());
        };
        let entry = self
            .actors
            .iter()
            .find(|actor| actor.process == self.entry)
            .ok_or("missing route entry")?;
        let lookup = entry
            .handlers
            .iter()
            .position(|handler| handler.name == method)
            .ok_or_else(|| format!("unknown route lookup {method}"))?;
        let (_, actor) = self
            .exports
            .iter()
            .find(|(name, _)| name == alias)
            .ok_or_else(|| format!("unknown route export {alias}"))?;
        let target = self
            .actors
            .iter()
            .position(|item| item.process == *actor)
            .ok_or("missing route target")?;
        let actions = names
            .split(',')
            .map(|name| {
                self.actors[target]
                    .handlers
                    .iter()
                    .position(|handler| handler.name == name)
                    .ok_or_else(|| format!("unknown route handler {name}"))
            })
            .collect::<Result<_, _>>()?;
        Ok(HttpTable {
            lookup,
            target,
            actions,
        })
    }
}

impl HttpTable {
    pub(super) fn validate(&self, bundle: &BundleManifest, entry: &Manifest) -> Result<(), String> {
        let lookup = entry
            .handlers
            .get(self.lookup)
            .ok_or("invalid route lookup")?;
        let target = bundle
            .actors
            .get(self.target)
            .ok_or("invalid route target")?;
        if lookup.is_system()
            || lookup.reply != Some(ValueType::Pid)
            || !matches!(lookup.parameters.as_slice(), [(_, ValueType::Int)])
            || lookup
                .source_parameters
                .as_ref()
                .is_some_and(|types| types != &[ValueType::Int])
            || !bundle
                .pid_targets
                .iter()
                .any(|(method, actor)| method == &lookup.name && actor == &target.process)
            || !bundle
                .exports
                .iter()
                .any(|(_, actor)| actor == &target.process)
        {
            return Err(
                "http_route requires an integer lookup returning the exported actor PID".into(),
            );
        }
        if self.actions.is_empty() || self.actions.len() > target.handlers.len() {
            return Err("invalid route handler count".into());
        }
        let mut seen = HashSet::new();
        for &index in &self.actions {
            let handler = target.handlers.get(index).ok_or("invalid route handler")?;
            if !seen.insert(index)
                || handler.is_system()
                || matches!(handler.reply, None | Some(ValueType::Pid))
            {
                return Err("http_route requires distinct public RPC replies".into());
            }
        }
        Ok(())
    }
}
