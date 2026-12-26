use std::collections::{BTreeMap, BTreeSet, HashMap};

use wings_sema::{Analysis, Type};
use wings_source::{SourceId, Span};
use wings_syntax::ast::{Block, Expr, ExprKind, Statement};

#[derive(Clone, Debug, Default)]
pub(super) struct ServicePlan {
    /// Canonical implementation tag per `(service_name, actor_name)`.
    pub(super) tags: BTreeMap<(String, String), i64>,
    /// Ordered concrete actor candidates per service call-site `(source, expr_span)`.
    pub(super) callsite_candidates: HashMap<(SourceId, Span), Vec<String>>,
}

impl ServicePlan {
    pub(super) fn tag_for(&self, service: &str, actor: &str) -> Result<i64, String> {
        self.tags
            .get(&(service.to_owned(), actor.to_owned()))
            .copied()
            .ok_or_else(|| {
                format!("missing implementation tag for actor '{actor}' implementing '{service}'")
            })
    }

    pub(super) fn candidates_at(&self, source: SourceId, span: Span) -> Option<&[String]> {
        self.callsite_candidates
            .get(&(source, span))
            .map(Vec::as_slice)
    }

    pub(super) fn build(analysis: &Analysis, live: &BTreeSet<String>) -> Result<Self, String> {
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

        let mut param_candidates: BTreeMap<(String, usize), BTreeSet<String>> = BTreeMap::new();
        let mut state_candidates: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();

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
                    if matches!(param_ty, Type::ServicePid(_)) {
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
                    if matches!(state_ty, Type::ServicePid(_)) {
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
                                    if matches!(param_ty, Type::ServicePid(_)) {
                                        let cands =
                                            eval_expr_candidates(arg, source, env, analysis);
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
                            let cands: Vec<String> =
                                eval_expr_candidates(target, source, env, analysis)
                                    .into_iter()
                                    .collect();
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

fn state_env(
    actor_name: &str,
    states: &[(String, Type)],
    state_candidates: &BTreeMap<(String, String), BTreeSet<String>>,
) -> HashMap<String, BTreeSet<String>> {
    let mut env = HashMap::new();
    for (state_name, state_ty) in states {
        if matches!(state_ty, Type::ServicePid(_)) {
            let cands = state_candidates
                .get(&(actor_name.to_owned(), state_name.clone()))
                .cloned()
                .unwrap_or_default();
            env.insert(state_name.clone(), cands);
        }
    }
    env
}

fn eval_expr_candidates(
    expr: &Expr,
    source: SourceId,
    env: &HashMap<String, BTreeSet<String>>,
    analysis: &Analysis,
) -> BTreeSet<String> {
    if let Some((_, concrete)) = analysis.service_injections.get(&(source, expr.span)) {
        let mut set = BTreeSet::new();
        set.insert(concrete.clone());
        return set;
    }
    match &expr.kind {
        ExprKind::Name(name) => env.get(&name.text).cloned().unwrap_or_default(),
        ExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            let mut out = block_tail_candidates(then_branch, source, env, analysis);
            if let Some(else_blk) = else_branch {
                out.extend(block_tail_candidates(else_blk, source, env, analysis));
            }
            out
        }
        ExprKind::Match { arms, .. } => {
            let mut out = BTreeSet::new();
            for arm in arms {
                out.extend(block_tail_candidates(&arm.body, source, env, analysis));
            }
            out
        }
        _ => BTreeSet::new(),
    }
}

fn block_tail_candidates(
    block: &Block,
    source: SourceId,
    env: &HashMap<String, BTreeSet<String>>,
    analysis: &Analysis,
) -> BTreeSet<String> {
    let mut local = env.clone();
    for stmt in &block.statements {
        if let Statement::Let { name, value, .. } = stmt {
            let cands = eval_expr_candidates(value, source, &local, analysis);
            if !cands.is_empty() {
                local.insert(name.text.clone(), cands);
            }
        }
    }
    block
        .tail
        .as_deref()
        .map(|tail| eval_expr_candidates(tail, source, &local, analysis))
        .unwrap_or_default()
}

fn walk_block<F>(
    block: &Block,
    source: SourceId,
    env: &mut HashMap<String, BTreeSet<String>>,
    analysis: &Analysis,
    visit: &mut F,
) -> Result<(), String>
where
    F: FnMut(&Expr, &HashMap<String, BTreeSet<String>>) -> Result<(), String>,
{
    let mut local = env.clone();
    for stmt in &block.statements {
        match stmt {
            Statement::Let { name, value, .. } => {
                walk_expr(value, source, &local, analysis, visit)?;
                let cands = eval_expr_candidates(value, source, &local, analysis);
                if !cands.is_empty() {
                    local.insert(name.text.clone(), cands);
                }
            }
            Statement::LetElse {
                value,
                guards,
                else_branch,
                ..
            } => {
                walk_expr(value, source, &local, analysis, visit)?;
                for (_, g) in guards {
                    walk_expr(g, source, &local, analysis, visit)?;
                }
                walk_block(else_branch, source, &mut local, analysis, visit)?;
            }
            Statement::Assign { target, value, .. } => {
                walk_expr(value, source, &local, analysis, visit)?;
                if target.fields.is_empty() {
                    let cands = eval_expr_candidates(value, source, &local, analysis);
                    if !cands.is_empty() {
                        local
                            .entry(target.base.text.clone())
                            .or_default()
                            .extend(cands);
                    }
                }
            }
            Statement::MapAssign { key, value, .. } => {
                walk_expr(key, source, &local, analysis, visit)?;
                walk_expr(value, source, &local, analysis, visit)?;
            }
            Statement::While {
                condition, body, ..
            } => {
                walk_expr(condition, source, &local, analysis, visit)?;
                walk_block(body, source, &mut local, analysis, visit)?;
            }
            Statement::ForRange {
                start, end, body, ..
            } => {
                walk_expr(start, source, &local, analysis, visit)?;
                walk_expr(end, source, &local, analysis, visit)?;
                walk_block(body, source, &mut local, analysis, visit)?;
            }
            Statement::ForList { list, body, .. } => {
                walk_expr(list, source, &local, analysis, visit)?;
                walk_block(body, source, &mut local, analysis, visit)?;
            }
            Statement::ForMap { map, body, .. } => {
                walk_expr(map, source, &local, analysis, visit)?;
                walk_block(body, source, &mut local, analysis, visit)?;
            }
            Statement::Expr(expr) => walk_expr(expr, source, &local, analysis, visit)?,
        }
    }
    if let Some(tail) = &block.tail {
        walk_expr(tail, source, &local, analysis, visit)?;
    }
    Ok(())
}

fn walk_expr<F>(
    expr: &Expr,
    source: SourceId,
    env: &HashMap<String, BTreeSet<String>>,
    analysis: &Analysis,
    visit: &mut F,
) -> Result<(), String>
where
    F: FnMut(&Expr, &HashMap<String, BTreeSet<String>>) -> Result<(), String>,
{
    match &expr.kind {
        ExprKind::Send {
            target, arguments, ..
        } => {
            walk_expr(target, source, env, analysis, visit)?;
            for arg in arguments {
                walk_expr(arg, source, env, analysis, visit)?;
            }
        }
        ExprKind::Ask {
            target,
            arguments,
            timeout,
            then_args,
            ..
        } => {
            walk_expr(target, source, env, analysis, visit)?;
            walk_expr(timeout, source, env, analysis, visit)?;
            for arg in arguments.iter().chain(then_args) {
                walk_expr(arg, source, env, analysis, visit)?;
            }
        }
        ExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            walk_expr(condition, source, env, analysis, visit)?;
            walk_block(then_branch, source, &mut env.clone(), analysis, visit)?;
            if let Some(else_blk) = else_branch {
                walk_block(else_blk, source, &mut env.clone(), analysis, visit)?;
            }
        }
        ExprKind::IfLet {
            value,
            guards,
            then_branch,
            else_branch,
            ..
        } => {
            walk_expr(value, source, env, analysis, visit)?;
            for (_, g) in guards {
                walk_expr(g, source, env, analysis, visit)?;
            }
            walk_block(then_branch, source, &mut env.clone(), analysis, visit)?;
            if let Some(else_blk) = else_branch {
                walk_block(else_blk, source, &mut env.clone(), analysis, visit)?;
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            walk_expr(scrutinee, source, env, analysis, visit)?;
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    walk_expr(guard, source, env, analysis, visit)?;
                }
                walk_block(&arm.body, source, &mut env.clone(), analysis, visit)?;
            }
        }
        ExprKind::Spawn { arguments, .. }
        | ExprKind::Call { arguments, .. }
        | ExprKind::StaticCall { arguments, .. } => {
            for arg in arguments {
                walk_expr(arg, source, env, analysis, visit)?;
            }
        }
        ExprKind::MethodCall {
            receiver,
            arguments,
            ..
        } => {
            walk_expr(receiver, source, env, analysis, visit)?;
            for arg in arguments {
                walk_expr(arg, source, env, analysis, visit)?;
            }
        }
        ExprKind::SendAfter {
            target,
            delay,
            arguments,
            ..
        } => {
            walk_expr(target, source, env, analysis, visit)?;
            walk_expr(delay, source, env, analysis, visit)?;
            for arg in arguments {
                walk_expr(arg, source, env, analysis, visit)?;
            }
        }
        ExprKind::Return(Some(inner))
        | ExprKind::Negate(inner)
        | ExprKind::Not(inner)
        | ExprKind::Propagate(inner)
        | ExprKind::Field { value: inner, .. } => {
            walk_expr(inner, source, env, analysis, visit)?;
        }
        ExprKind::Binary { left, right, .. } => {
            walk_expr(left, source, env, analysis, visit)?;
            walk_expr(right, source, env, analysis, visit)?;
        }
        _ => {}
    }
    visit(expr, env)
}
