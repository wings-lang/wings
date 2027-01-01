use std::collections::{BTreeSet, HashMap};

use wings_sema::Analysis;
use wings_source::SourceId;
use wings_syntax::ast::{Block, Expr, ExprKind, Statement};

pub(super) fn collect_reassigned_states(
    block: &Block,
    actor_name: &str,
    state_names: &BTreeSet<&str>,
    out: &mut BTreeSet<(String, String)>,
) {
    for stmt in &block.statements {
        match stmt {
            Statement::Assign { target, .. } if state_names.contains(target.base.text.as_str()) => {
                out.insert((actor_name.to_owned(), target.base.text.clone()));
            }
            Statement::LetElse { else_branch, .. }
            | Statement::While {
                body: else_branch, ..
            }
            | Statement::ForRange {
                body: else_branch, ..
            }
            | Statement::ForList {
                body: else_branch, ..
            }
            | Statement::ForMap {
                body: else_branch, ..
            } => collect_reassigned_states(else_branch, actor_name, state_names, out),
            Statement::Expr(expr) | Statement::Let { value: expr, .. } => {
                collect_reassigned_expr(expr, actor_name, state_names, out);
            }
            _ => {}
        }
    }
    if let Some(tail) = &block.tail {
        collect_reassigned_expr(tail, actor_name, state_names, out);
    }
}

fn collect_reassigned_expr(
    expr: &Expr,
    actor_name: &str,
    state_names: &BTreeSet<&str>,
    out: &mut BTreeSet<(String, String)>,
) {
    match &expr.kind {
        ExprKind::If {
            then_branch,
            else_branch,
            ..
        }
        | ExprKind::IfLet {
            then_branch,
            else_branch,
            ..
        } => {
            collect_reassigned_states(then_branch, actor_name, state_names, out);
            if let Some(b) = else_branch {
                collect_reassigned_states(b, actor_name, state_names, out);
            }
        }
        ExprKind::Match { arms, .. } => {
            for arm in arms {
                collect_reassigned_states(&arm.body, actor_name, state_names, out);
            }
        }
        _ => {}
    }
}

pub(super) fn eval_expr_candidates(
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

pub(super) fn walk_block<F>(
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
        | ExprKind::Field { value: inner, .. }
        | ExprKind::Argument { value: inner, .. }
        | ExprKind::Monitor { target: inner, .. }
        | ExprKind::Closure { body: inner, .. } => {
            walk_expr(inner, source, env, analysis, visit)?;
        }
        ExprKind::Binary { left, right, .. } => {
            walk_expr(left, source, env, analysis, visit)?;
            walk_expr(right, source, env, analysis, visit)?;
        }
        ExprKind::NamedStaticCall { fields, .. } => {
            for (_, val) in fields {
                walk_expr(val, source, env, analysis, visit)?;
            }
        }
        ExprKind::HostcallAsync {
            capability,
            payload,
            timeout,
            then_args,
            ..
        } => {
            walk_expr(capability, source, env, analysis, visit)?;
            walk_expr(payload, source, env, analysis, visit)?;
            walk_expr(timeout, source, env, analysis, visit)?;
            for arg in then_args {
                walk_expr(arg, source, env, analysis, visit)?;
            }
        }
        ExprKind::Slice {
            receiver,
            start,
            end,
        } => {
            walk_expr(receiver, source, env, analysis, visit)?;
            if let Some(s) = start {
                walk_expr(s, source, env, analysis, visit)?;
            }
            if let Some(e) = end {
                walk_expr(e, source, env, analysis, visit)?;
            }
        }
        ExprKind::ListComprehension {
            list,
            conditions,
            body,
            ..
        } => {
            walk_expr(list, source, env, analysis, visit)?;
            for (_, cond) in conditions {
                walk_expr(cond, source, env, analysis, visit)?;
            }
            walk_expr(body, source, env, analysis, visit)?;
        }
        ExprKind::StructInit { base, fields, .. } => {
            if let Some(base) = base {
                walk_expr(base, source, env, analysis, visit)?;
            }
            for (_, val) in fields {
                walk_expr(val, source, env, analysis, visit)?;
            }
        }
        ExprKind::Map(entries) => {
            for (k, v) in entries {
                walk_expr(k, source, env, analysis, visit)?;
                walk_expr(v, source, env, analysis, visit)?;
            }
        }
        ExprKind::List { elements, tail } => {
            for elem in elements {
                walk_expr(elem, source, env, analysis, visit)?;
            }
            if let Some(tail) = tail {
                walk_expr(tail, source, env, analysis, visit)?;
            }
        }
        _ => {}
    }
    visit(expr, env)
}
