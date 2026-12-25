use std::collections::{HashMap, HashSet};

use wings_abi::{HandlerKind, MAX_SUPERVISOR_DEPTH, SupervisorSpec, validate_supervisor_spec};

use crate::{Handler, Manifest};

pub(crate) fn validate_manifest_supervisor(
    spec: &SupervisorSpec,
    handlers: &[Handler],
) -> Result<(), String> {
    validate_supervisor_spec(spec)?;
    let mut start_indices = HashSet::new();
    for child in &spec.children {
        if !start_indices.insert(child.start_handler) {
            return Err("duplicate supervisor start_handler index".into());
        }
        let Some(start) = handlers.get(usize::from(child.start_handler)) else {
            return Err("supervisor child start_handler index is out of range".into());
        };
        if start.kind != HandlerKind::Supervisor
            || start.reply.is_some()
            || start.completion.is_some()
            || !start.context.is_empty()
            || start.source_parameters.is_some()
            || !start.parameters.is_empty()
        {
            return Err("invalid supervisor child start handler signature".into());
        }
    }
    Ok(())
}

pub(crate) fn validate_bundle_supervisors(actors: &[Manifest]) -> Result<(), String> {
    let by_name: HashMap<&str, &Manifest> = actors
        .iter()
        .map(|actor| (actor.process.as_str(), actor))
        .collect();
    for actor in actors {
        let Some(spec) = &actor.supervisor else {
            continue;
        };
        for child in &spec.children {
            if !by_name.contains_key(child.actor.as_str()) {
                return Err(format!(
                    "supervisor '{}' references unknown child actor '{}'",
                    actor.process, child.actor
                ));
            }
        }
        if let Some(dyn_spec) = &spec.dynamic
            && !by_name.contains_key(dyn_spec.actor.as_str())
        {
            return Err(format!(
                "supervisor '{}' references unknown dynamic child actor '{}'",
                actor.process, dyn_spec.actor
            ));
        }
    }
    fn check_tree<'a>(
        name: &'a str,
        by_name: &HashMap<&'a str, &'a Manifest>,
        visiting: &mut HashSet<&'a str>,
        depth: usize,
    ) -> Result<(), String> {
        if depth > MAX_SUPERVISOR_DEPTH {
            return Err(format!(
                "supervisor nesting depth exceeds {MAX_SUPERVISOR_DEPTH}"
            ));
        }
        let Some(manifest) = by_name.get(name) else {
            return Ok(());
        };
        let Some(spec) = &manifest.supervisor else {
            return Ok(());
        };
        if !visiting.insert(name) {
            return Err(format!("cyclic supervision tree involving '{name}'"));
        }
        for child in &spec.children {
            check_tree(child.actor.as_str(), by_name, visiting, depth + 1)?;
        }
        if let Some(dyn_spec) = &spec.dynamic {
            check_tree(dyn_spec.actor.as_str(), by_name, visiting, depth + 1)?;
        }
        visiting.remove(name);
        Ok(())
    }
    let mut visiting = HashSet::new();
    for actor in actors {
        if actor.supervisor.is_some() {
            check_tree(actor.process.as_str(), &by_name, &mut visiting, 0)?;
        }
    }
    Ok(())
}
