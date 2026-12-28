use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use wings_abi::ValueType;

use super::{ArtifactManifest, Manifest};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpTable {
    pub lookup: usize,
    pub target: usize,
    pub actions: Vec<usize>,
}

impl ArtifactManifest {
    pub fn compile_rpc(&self, names: &[String]) -> Result<Vec<usize>, String> {
        let entry = self
            .actors
            .iter()
            .find(|actor| actor.process == self.entry)
            .ok_or("missing rpc entry")?;
        let mut indices = Vec::with_capacity(names.len());
        let mut seen = HashSet::new();
        for name in names {
            let index = entry
                .handlers
                .iter()
                .position(|handler| handler.name == *name)
                .ok_or_else(|| format!("unknown rpc handler '{name}'"))?;
            let handler = &entry.handlers[index];
            if handler.is_system() || !handler.public {
                return Err(format!(
                    "rpc handler '{name}' must be declared 'pub on' on entry actor '{}'",
                    entry.process
                ));
            }
            if !seen.insert(index) {
                return Err(format!("duplicate rpc handler '{name}'"));
            }
            indices.push(index);
        }
        Ok(indices)
    }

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
        if entry.handlers[lookup].is_system() || !entry.handlers[lookup].public {
            return Err(format!(
                "http_route lookup '{method}' must be declared 'pub on'"
            ));
        }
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
                let index = self.actors[target]
                    .handlers
                    .iter()
                    .position(|handler| handler.name == name)
                    .ok_or_else(|| format!("unknown route handler {name}"))?;
                let handler = &self.actors[target].handlers[index];
                if handler.is_system() || !handler.public {
                    return Err(format!(
                        "http_route handler '{name}' must be declared 'pub on'"
                    ));
                }
                Ok(index)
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
    pub(super) fn validate(
        &self,
        artifact: &ArtifactManifest,
        entry: &Manifest,
    ) -> Result<(), String> {
        let lookup = entry
            .handlers
            .get(self.lookup)
            .ok_or("invalid route lookup")?;
        let target = artifact
            .actors
            .get(self.target)
            .ok_or("invalid route target")?;
        let lookup_allowed = match &artifact.pid_targets {
            None => true,
            Some(targets) => targets
                .iter()
                .any(|(method, actor)| method == &lookup.name && actor == &target.process),
        };
        if lookup.is_system()
            || !lookup.public
            || lookup.reply != Some(ValueType::Pid)
            || !matches!(lookup.parameters.as_slice(), [(_, ValueType::Int)])
            || lookup
                .source_parameters
                .as_ref()
                .is_some_and(|types| types != &[ValueType::Int])
            || !lookup_allowed
            || !artifact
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
                || !handler.public
                || matches!(handler.reply, None | Some(ValueType::Pid))
            {
                return Err("http_route requires distinct public RPC replies".into());
            }
        }
        Ok(())
    }
}
