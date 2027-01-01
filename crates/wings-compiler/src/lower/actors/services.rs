use std::collections::{BTreeMap, BTreeSet, HashMap};

use wings_sema::{Analysis, Type};
use wings_source::{SourceId, Span};
use wings_syntax::ast::ExprKind;

mod walk;
use walk::{collect_reassigned_states, eval_expr_candidates, walk_block};

#[derive(Clone, Debug, Default)]
pub(crate) struct ServicePlan {
    /// Canonical implementation tag per `(service_name, actor_name)`.
    pub(crate) tags: BTreeMap<(String, String), i64>,
    /// Ordered concrete actor candidates per service call-site `(source, expr_span)`.
    pub(crate) callsite_candidates: HashMap<(SourceId, Span), Vec<String>>,
}

impl ServicePlan {
    pub(crate) fn tag_for(&self, service: &str, actor: &str) -> Result<i64, String> {
        self.tags
            .get(&(service.to_owned(), actor.to_owned()))
            .copied()
            .ok_or_else(|| {
                format!("missing implementation tag for actor '{actor}' implementing '{service}'")
            })
    }

    pub(crate) fn candidates_at(&self, source: SourceId, span: Span) -> Option<&[String]> {
        self.callsite_candidates
            .get(&(source, span))
            .map(Vec::as_slice)
    }

    pub(crate) fn build(analysis: &Analysis, live: &BTreeSet<String>) -> Result<Self, String> {
        if analysis.services.is_empty() {
            return Ok(Self::default());
        }
        let actor_init_params: HashMap<&str, &[(String, Type)]> = analysis
            .parsed
            .program
            .actors
            .iter()
            .zip(&analysis.actor_tables)
            .map(|(actor, table)| (actor.name.text.as_str(), table.init_parameters.as_slice()))
            .collect();

        let mut service_actors: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (service_name, concrete_actor) in analysis.service_injections.values() {
            if live.contains(concrete_actor.as_str()) {
                service_actors
                    .entry(service_name.clone())
                    .or_default()
                    .insert(concrete_actor.clone());
            }
        }
        for (actor_name, impls) in &analysis.actor_implements {
            if live.contains(actor_name.as_str()) {
                for service_name in impls {
                    service_actors
                        .entry(service_name.clone())
                        .or_default()
                        .insert(actor_name.clone());
                }
            }
        }

        let mut param_candidates: BTreeMap<(String, usize), BTreeSet<String>> = BTreeMap::new();
        let mut state_candidates: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
        let mut reassigned_states: BTreeSet<(String, String)> = BTreeSet::new();

        for (actor_idx, actor) in analysis.parsed.program.actors.iter().enumerate() {
            if !live.contains(actor.name.text.as_str()) {
                continue;
            }
            let actor_name = actor.name.text.as_str();
            let source = analysis
                .sources
                .actors
                .get(actor_idx)
                .copied()
                .unwrap_or_default();
            let state_names: BTreeSet<&str> = analysis.actor_states[actor_idx]
                .iter()
                .map(|(n, _)| n.as_str())
                .collect();
            for handler in &actor.handlers {
                collect_reassigned_states(
                    &handler.body,
                    actor_name,
                    &state_names,
                    &mut reassigned_states,
                );
            }
            for (state_name, state_ty) in &analysis.actor_states[actor_idx] {
                if let Some(service_name) = direct_service_name(state_ty)
                    && (reassigned_states.contains(&(actor_name.to_owned(), state_name.clone()))
                        || matches!(state_ty, Type::Optional(_)))
                    && let Some(all_impls) = service_actors.get(service_name)
                {
                    state_candidates
                        .entry((actor_name.to_owned(), state_name.clone()))
                        .or_default()
                        .extend(all_impls.iter().cloned());
                }
            }
            let _ = source;
        }

        let mut changed = true;
        while changed {
            changed = false;
            for (actor_idx, actor) in analysis.parsed.program.actors.iter().enumerate() {
                if !live.contains(actor.name.text.as_str()) {
                    continue;
                }
                let actor_name = actor.name.text.as_str();
                let source = analysis
                    .sources
                    .actors
                    .get(actor_idx)
                    .copied()
                    .unwrap_or_default();
                let tables = &analysis.actor_tables[actor_idx];

                let mut init_env: HashMap<String, BTreeSet<String>> = HashMap::new();
                for (param_idx, (param_name, param_ty)) in tables.init_parameters.iter().enumerate()
                {
                    if direct_service_name(param_ty).is_some() {
                        let cands = param_candidates
                            .get(&(actor_name.to_owned(), param_idx))
                            .cloned()
                            .unwrap_or_default();
                        init_env.insert(param_name.clone(), cands);
                    }
                }
                for (state_decl, (state_name, state_ty)) in
                    actor.states.iter().zip(&analysis.actor_states[actor_idx])
                {
                    if direct_service_name(state_ty).is_some() {
                        let cands =
                            eval_expr_candidates(&state_decl.default, source, &init_env, analysis);
                        let entry = state_candidates
                            .entry((actor_name.to_owned(), state_name.clone()))
                            .or_default();
                        let before = entry.len();
                        entry.extend(cands.iter().cloned());
                        if entry.len() != before {
                            changed = true;
                        }
                        init_env.insert(state_name.clone(), entry.clone());
                    }
                }

                let base_env = state_env(
                    actor_name,
                    &analysis.actor_states[actor_idx],
                    &state_candidates,
                );
                for handler in &actor.handlers {
                    walk_block(
                        &handler.body,
                        source,
                        &mut base_env.clone(),
                        analysis,
                        &mut |expr, env| {
                            if let ExprKind::Spawn {
                                actor: target,
                                arguments,
                            } = &expr.kind
                                && let Some(params) = actor_init_params.get(target.text.as_str())
                            {
                                for (idx, (arg, (_, param_ty))) in
                                    arguments.iter().zip(params.iter()).enumerate()
                                {
                                    if let Some(svc_name) = direct_service_name(param_ty) {
                                        let mut cands =
                                            eval_expr_candidates(arg, source, env, analysis);
                                        if cands.is_empty()
                                            && !matches!(arg.kind, ExprKind::Null)
                                            && let Some(all_impls) = service_actors.get(svc_name)
                                        {
                                            cands = all_impls.clone();
                                        }
                                        if !cands.is_empty() {
                                            let entry = param_candidates
                                                .entry((target.text.clone(), idx))
                                                .or_default();
                                            let before = entry.len();
                                            entry.extend(cands);
                                            if entry.len() != before {
                                                changed = true;
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(())
                        },
                    )?;
                }
            }
        }

        let mut callsite_candidates: HashMap<(SourceId, Span), Vec<String>> = HashMap::new();
        for (actor_idx, actor) in analysis.parsed.program.actors.iter().enumerate() {
            if !live.contains(actor.name.text.as_str()) {
                continue;
            }
            let actor_name = actor.name.text.as_str();
            let source = analysis
                .sources
                .actors
                .get(actor_idx)
                .copied()
                .unwrap_or_default();
            let base_env = state_env(
                actor_name,
                &analysis.actor_states[actor_idx],
                &state_candidates,
            );
            for handler in &actor.handlers {
                walk_block(
                    &handler.body,
                    source,
                    &mut base_env.clone(),
                    analysis,
                    &mut |expr, env| {
                        let target = match &expr.kind {
                            ExprKind::Send { target, .. } | ExprKind::Ask { target, .. } => target,
                            _ => return Ok(()),
                        };
                        if let Some(service_name) =
                            analysis.target_services.get(&(source, expr.span))
                        {
                            let mut cands: Vec<String> =
                                eval_expr_candidates(target, source, env, analysis)
                                    .into_iter()
                                    .collect();
                            if cands.is_empty()
                                && let Some(all_impls) = service_actors.get(service_name)
                            {
                                cands = all_impls.iter().cloned().collect();
                            }
                            if cands.is_empty() {
                                return Err(format!(
                                    "cannot determine candidate implementations for service '{service_name}' in actor '{actor_name}'"
                                ));
                            }
                            callsite_candidates.insert((source, expr.span), cands);
                        }
                        Ok(())
                    },
                )?;
            }
        }

        let mut tags: BTreeMap<(String, String), i64> = BTreeMap::new();
        for (service_name, actors) in service_actors {
            for (idx, actor_name) in actors.into_iter().enumerate() {
                tags.insert((service_name.clone(), actor_name), idx as i64);
            }
        }

        Ok(Self {
            tags,
            callsite_candidates,
        })
    }
}

fn direct_service_name(ty: &Type) -> Option<&str> {
    match ty {
        Type::ServicePid(name) => Some(name.as_str()),
        Type::Optional(inner) => match inner.as_ref() {
            Type::ServicePid(name) => Some(name.as_str()),
            _ => None,
        },
        _ => None,
    }
}

fn state_env(
    actor_name: &str,
    states: &[(String, Type)],
    state_candidates: &BTreeMap<(String, String), BTreeSet<String>>,
) -> HashMap<String, BTreeSet<String>> {
    let mut env = HashMap::new();
    for (state_name, state_ty) in states {
        if direct_service_name(state_ty).is_some() {
            let cands = state_candidates
                .get(&(actor_name.to_owned(), state_name.clone()))
                .cloned()
                .unwrap_or_default();
            env.insert(state_name.clone(), cands);
        }
    }
    env
}
