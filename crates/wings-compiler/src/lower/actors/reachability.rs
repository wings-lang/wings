use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::supervisor;
use crate::lower::*;
use wings_sema::project::Target;

pub(crate) fn retain_called_procedures(program: &mut Program) -> Result<(), String> {
    let mut called = vec![false; program.functions.len()];
    let mut pending = vec![&program.initializer];
    pending.extend(program.handlers.iter().map(|handler| &handler.function));
    while let Some(body) = pending.pop() {
        for instruction in &body.instructions {
            if let Operation::Call { function, .. } = instruction.operation {
                let seen = called
                    .get_mut(function)
                    .ok_or("unknown managed function call")?;
                if !*seen {
                    *seen = true;
                    pending.push(&program.functions[function].function);
                }
            }
        }
    }
    if called.iter().all(|live| *live) {
        return Ok(());
    }
    let mut remap = vec![0; called.len()];
    for (index, procedure) in std::mem::take(&mut program.functions)
        .into_iter()
        .enumerate()
    {
        if called[index] {
            remap[index] = program.functions.len();
            program.functions.push(procedure);
        }
    }
    let handlers = program
        .handlers
        .iter_mut()
        .map(|handler| &mut handler.function);
    let functions = program.functions.iter_mut().map(|item| &mut item.function);
    for body in std::iter::once(&mut program.initializer)
        .chain(handlers)
        .chain(functions)
    {
        for instruction in &mut body.instructions {
            if let Operation::Call { function, .. } = &mut instruction.operation {
                *function = remap[*function];
            }
        }
    }
    Ok(())
}

pub fn lower_app(analysis: &Analysis) -> Result<Vec<Program>, String> {
    if analysis.diagnostics.iter().any(|d| d.is_error()) {
        return Err("lowering requires a diagnostic-free analysis".into());
    }
    let live = retained(analysis);
    if !(1..=32).contains(&live.len()) {
        return Err("application bundle requires 1..=32 actors".into());
    }
    let service_plan = services::ServicePlan::build(analysis, &live)?;
    let mut external = build_external_actors(analysis)?;
    external.retain(|actor| live.contains(actor.name.as_str()));
    let mut programs = Vec::with_capacity(live.len());
    for (index, actor) in analysis.parsed.program.actors.iter().enumerate() {
        if live.contains(actor.name.text.as_str()) {
            programs.push(lower_actor(analysis, index, &external, &service_plan)?);
        }
    }
    for (index, supervisor) in analysis.parsed.program.supervisors.iter().enumerate() {
        if live.contains(supervisor.name.text.as_str()) {
            programs.push(supervisor::lower_supervisor(analysis, index, &external)?);
        }
    }
    Ok(programs)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EdgeKind {
    Reference,
    PidReply,
    Child,
}

impl EdgeKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Reference => "actor reference",
            Self::PidReply => "pid reply target",
            Self::Child => "supervised child",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    Entry,
    Export,
    Edge { from: String, kind: EdgeKind },
}

pub(crate) struct Retention {
    pub live: BTreeSet<String>,
    pub origins: BTreeMap<String, Origin>,
    pub all_retained: bool,
    pub all_reason: &'static str,
    pub declared: BTreeSet<String>,
}

impl Retention {
    pub(crate) fn reason(&self, name: &str) -> String {
        if self.all_retained {
            return self.all_reason.to_string();
        }
        describe_origin(name, &self.origins)
    }
}

fn describe_origin(name: &str, origins: &BTreeMap<String, Origin>) -> String {
    match origins.get(name) {
        Some(Origin::Entry) => format!("entry {name}"),
        Some(Origin::Export) => format!("export {name}"),
        Some(Origin::Edge { from, kind }) => format!(
            "{} -> {} ({})",
            describe_origin(from, origins),
            name,
            kind.label()
        ),
        None => "unknown".to_string(),
    }
}

fn edges(analysis: &Analysis) -> BTreeMap<String, Vec<(String, EdgeKind)>> {
    let program = &analysis.parsed.program;
    let mut edges: BTreeMap<String, Vec<(String, EdgeKind)>> = BTreeMap::new();
    for (actor, table) in program.actors.iter().zip(&analysis.actor_tables) {
        let targets = edges.entry(actor.name.text.clone()).or_default();
        for target in &table.targets {
            targets.push((target.clone(), EdgeKind::Reference));
        }
        for handler in &table.handlers {
            let reply = match handler.reply.as_ref() {
                Some(Type::Optional(inner)) => Some(inner.as_ref()),
                other => other,
            };
            if let Some(Type::ActorPid(target)) = reply {
                targets.push((target.clone(), EdgeKind::PidReply));
            }
        }
    }
    for (supervisor, schema) in program.supervisors.iter().zip(&analysis.supervisor_schemas) {
        let targets = edges.entry(supervisor.name.text.clone()).or_default();
        for child in &schema.children {
            targets.push((child.actor.clone(), EdgeKind::Child));
        }
        if let Some(dyn_child) = &schema.dynamic {
            targets.push((dyn_child.actor.clone(), EdgeKind::Child));
        }
    }
    edges
}

pub(crate) fn retention(analysis: &Analysis) -> Retention {
    let edges = edges(analysis);
    let declared: BTreeSet<String> = edges.keys().cloned().collect();
    let Some(Target::App(start)) = &analysis.target else {
        return Retention {
            live: declared.clone(),
            origins: BTreeMap::new(),
            all_retained: true,
            all_reason: "no configured start; all actors and supervisors are retained",
            declared,
        };
    };
    let mut pending = VecDeque::new();
    let mut origins = BTreeMap::new();
    pending.push_back((start.clone(), Origin::Entry));
    for (_, name) in &analysis.actor_exports {
        pending.push_back((name.clone(), Origin::Export));
    }
    let mut live = BTreeSet::new();
    while let Some((name, origin)) = pending.pop_front() {
        if !live.insert(name.clone()) {
            continue;
        }
        origins.insert(name.clone(), origin);
        let Some(targets) = edges.get(&name) else {
            return Retention {
                live: declared.clone(),
                origins: BTreeMap::new(),
                all_retained: true,
                all_reason: "application entry or export is missing; all actors and supervisors are retained",
                declared,
            };
        };
        for (target, kind) in targets {
            pending.push_back((
                target.clone(),
                Origin::Edge {
                    from: name.clone(),
                    kind: *kind,
                },
            ));
        }
    }
    Retention {
        live,
        origins,
        all_retained: false,
        all_reason: "",
        declared,
    }
}

pub(crate) fn retained(analysis: &Analysis) -> BTreeSet<String> {
    retention(analysis).live
}
