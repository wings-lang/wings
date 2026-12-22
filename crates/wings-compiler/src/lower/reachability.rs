use super::*;
use wings_sema::project::Target;

pub(crate) fn lower_app(analysis: &Analysis) -> Result<Vec<Program>, String> {
    if analysis.diagnostics.iter().any(|d| d.is_error()) {
        return Err("lowering requires a diagnostic-free analysis".into());
    }
    let live = retained(analysis);
    if !(1..=32).contains(&live.len()) {
        return Err("application bundle requires 1..=32 actors".into());
    }
    let mut external = build_external_actors(analysis)?;
    external.retain(|actor| live.contains(actor.name.as_str()));
    let mut programs = Vec::with_capacity(live.len());
    for (index, actor) in analysis.parsed.program.actors.iter().enumerate() {
        if live.contains(actor.name.text.as_str()) {
            programs.push(lower_actor(analysis, index, &external)?);
        }
    }
    for (index, supervisor) in analysis.parsed.program.supervisors.iter().enumerate() {
        if live.contains(supervisor.name.text.as_str()) {
            programs.push(supervisor::lower_supervisor(analysis, index, &external)?);
        }
    }
    Ok(programs)
}

pub(crate) fn retained(analysis: &Analysis) -> BTreeSet<&str> {
    let program = &analysis.parsed.program;
    let mut edges: HashMap<&str, Vec<&str>> = HashMap::new();
    for (actor, table) in program.actors.iter().zip(&analysis.actor_tables) {
        let targets = edges.entry(&actor.name.text).or_default();
        targets.extend(table.targets.iter().map(String::as_str));
        for handler in &table.handlers {
            let reply = match handler.reply.as_ref() {
                Some(Type::Optional(inner)) => Some(inner.as_ref()),
                other => other,
            };
            if let Some(Type::ActorPid(target)) = reply {
                targets.push(target);
            }
        }
    }
    for (supervisor, schema) in program.supervisors.iter().zip(&analysis.supervisor_schemas) {
        edges
            .entry(&supervisor.name.text)
            .or_default()
            .extend(schema.children.iter().map(|child| child.actor.as_str()));
    }
    let Some(Target::App(start)) = &analysis.target else {
        return edges.into_keys().collect();
    };
    let mut pending = vec![start.as_str()];
    pending.extend(analysis.actor_exports.iter().map(|(_, name)| name.as_str()));
    let mut live = BTreeSet::new();
    while let Some(name) = pending.pop() {
        if live.insert(name) {
            let Some(targets) = edges.get(name) else {
                return edges.into_keys().collect();
            };
            pending.extend(targets.iter().copied());
        }
    }
    live
}
