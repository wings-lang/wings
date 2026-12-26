use wings_syntax::ast::*;

fn merge_used(a: (bool, bool), b: (bool, bool)) -> (bool, bool) {
    (a.0 || b.0, a.1 || b.1)
}

pub(super) fn rewrite_test_intrinsics_block(block: &mut Block) -> (bool, bool) {
    let mut used = (false, false);
    for stmt in &mut block.statements {
        used = merge_used(used, rewrite_test_intrinsics_stmt(stmt));
    }
    if let Some(tail) = &mut block.tail {
        used = merge_used(used, rewrite_test_intrinsics_expr(tail));
    }
    used
}

fn rewrite_test_intrinsics_stmt(stmt: &mut Statement) -> (bool, bool) {
    match stmt {
        Statement::Let { value, .. } | Statement::Assign { value, .. } | Statement::Expr(value) => {
            rewrite_test_intrinsics_expr(value)
        }
        Statement::LetElse {
            value,
            guards,
            else_branch,
            ..
        } => {
            let mut used = rewrite_test_intrinsics_expr(value);
            for (_, g) in guards {
                used = merge_used(used, rewrite_test_intrinsics_expr(g));
            }
            merge_used(used, rewrite_test_intrinsics_block(else_branch))
        }
        Statement::MapAssign { key, value, .. } => merge_used(
            rewrite_test_intrinsics_expr(key),
            rewrite_test_intrinsics_expr(value),
        ),
        Statement::While {
            condition, body, ..
        } => merge_used(
            rewrite_test_intrinsics_expr(condition),
            rewrite_test_intrinsics_block(body),
        ),
        Statement::ForRange {
            start, end, body, ..
        } => merge_used(
            merge_used(
                rewrite_test_intrinsics_expr(start),
                rewrite_test_intrinsics_expr(end),
            ),
            rewrite_test_intrinsics_block(body),
        ),
        Statement::ForList { list, body, .. } => merge_used(
            rewrite_test_intrinsics_expr(list),
            rewrite_test_intrinsics_block(body),
        ),
        Statement::ForMap { map, body, .. } => merge_used(
            rewrite_test_intrinsics_expr(map),
            rewrite_test_intrinsics_block(body),
        ),
    }
}

fn rewrite_test_intrinsics_expr(expr: &mut Expr) -> (bool, bool) {
    let span = expr.span;
    match &mut expr.kind {
        ExprKind::Call { callee, arguments }
            if callee.text == "test_seed" && arguments.is_empty() =>
        {
            expr.kind = ExprKind::Name(Name {
                text: "__wings_test_seed".into(),
                span,
            });
            (true, false)
        }
        ExprKind::Call { callee, arguments }
            if callee.text == "test_replay_input" && arguments.is_empty() =>
        {
            expr.kind = ExprKind::Name(Name {
                text: "__wings_test_replay_input".into(),
                span,
            });
            (false, true)
        }
        ExprKind::Call { arguments, .. }
        | ExprKind::Spawn { arguments, .. }
        | ExprKind::StaticCall { arguments, .. } => {
            arguments.iter_mut().fold((false, false), |acc, arg| {
                merge_used(acc, rewrite_test_intrinsics_expr(arg))
            })
        }
        ExprKind::NamedStaticCall { fields, .. } => {
            fields.iter_mut().fold((false, false), |acc, (_, arg)| {
                merge_used(acc, rewrite_test_intrinsics_expr(arg))
            })
        }
        ExprKind::MethodCall {
            receiver,
            arguments,
            ..
        } => {
            let mut used = rewrite_test_intrinsics_expr(receiver);
            for arg in arguments {
                used = merge_used(used, rewrite_test_intrinsics_expr(arg));
            }
            used
        }
        ExprKind::InterpolatedString(parts) => {
            parts
                .iter_mut()
                .fold((false, false), |acc, part| match part {
                    InterpolatedPart::Literal(_) => acc,
                    InterpolatedPart::Expr(inner) => {
                        merge_used(acc, rewrite_test_intrinsics_expr(inner))
                    }
                })
        }
        ExprKind::List { elements, tail } => {
            let mut used = elements.iter_mut().fold((false, false), |acc, elem| {
                merge_used(acc, rewrite_test_intrinsics_expr(elem))
            });
            if let Some(tail) = tail {
                used = merge_used(used, rewrite_test_intrinsics_expr(tail));
            }
            used
        }
        ExprKind::ListComprehension {
            list,
            conditions,
            body,
            ..
        } => {
            let mut used = rewrite_test_intrinsics_expr(list);
            for (_, cond) in conditions {
                used = merge_used(used, rewrite_test_intrinsics_expr(cond));
            }
            merge_used(used, rewrite_test_intrinsics_expr(body))
        }
        ExprKind::Map(entries) => entries.iter_mut().fold((false, false), |acc, (k, v)| {
            merge_used(
                merge_used(acc, rewrite_test_intrinsics_expr(k)),
                rewrite_test_intrinsics_expr(v),
            )
        }),
        ExprKind::StructInit { base, fields, .. } => {
            let mut used = base
                .as_mut()
                .map_or((false, false), |b| rewrite_test_intrinsics_expr(b));
            for (_, value) in fields {
                used = merge_used(used, rewrite_test_intrinsics_expr(value));
            }
            used
        }
        ExprKind::Field { value, .. }
        | ExprKind::Argument { value, .. }
        | ExprKind::Propagate(value)
        | ExprKind::Negate(value)
        | ExprKind::Not(value) => rewrite_test_intrinsics_expr(value),
        ExprKind::Slice {
            receiver,
            start,
            end,
        } => {
            let mut used = rewrite_test_intrinsics_expr(receiver);
            if let Some(s) = start {
                used = merge_used(used, rewrite_test_intrinsics_expr(s));
            }
            if let Some(e) = end {
                used = merge_used(used, rewrite_test_intrinsics_expr(e));
            }
            used
        }
        ExprKind::Send {
            target, arguments, ..
        } => {
            let mut used = rewrite_test_intrinsics_expr(target);
            for arg in arguments {
                used = merge_used(used, rewrite_test_intrinsics_expr(arg));
            }
            used
        }
        ExprKind::SendAfter {
            target,
            delay,
            arguments,
            ..
        } => {
            let mut used = merge_used(
                rewrite_test_intrinsics_expr(target),
                rewrite_test_intrinsics_expr(delay),
            );
            for arg in arguments {
                used = merge_used(used, rewrite_test_intrinsics_expr(arg));
            }
            used
        }
        ExprKind::Monitor { target, .. } => rewrite_test_intrinsics_expr(target),
        ExprKind::Ask {
            target,
            arguments,
            timeout,
            then_args,
            ..
        } => {
            let mut used = merge_used(
                rewrite_test_intrinsics_expr(target),
                rewrite_test_intrinsics_expr(timeout),
            );
            for arg in arguments.iter_mut().chain(then_args.iter_mut()) {
                used = merge_used(used, rewrite_test_intrinsics_expr(arg));
            }
            used
        }
        ExprKind::HostcallAsync {
            capability,
            payload,
            timeout,
            then_args,
            ..
        } => {
            let mut used = merge_used(
                merge_used(
                    rewrite_test_intrinsics_expr(capability),
                    rewrite_test_intrinsics_expr(payload),
                ),
                rewrite_test_intrinsics_expr(timeout),
            );
            for arg in then_args {
                used = merge_used(used, rewrite_test_intrinsics_expr(arg));
            }
            used
        }
        ExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            let mut used = merge_used(
                rewrite_test_intrinsics_expr(condition),
                rewrite_test_intrinsics_block(then_branch),
            );
            if let Some(branch) = else_branch {
                used = merge_used(used, rewrite_test_intrinsics_block(branch));
            }
            used
        }
        ExprKind::IfLet {
            value,
            guards,
            then_branch,
            else_branch,
            ..
        } => {
            let mut used = rewrite_test_intrinsics_expr(value);
            for (_, g) in guards {
                used = merge_used(used, rewrite_test_intrinsics_expr(g));
            }
            used = merge_used(used, rewrite_test_intrinsics_block(then_branch));
            if let Some(branch) = else_branch {
                used = merge_used(used, rewrite_test_intrinsics_block(branch));
            }
            used
        }
        ExprKind::Match { scrutinee, arms } => {
            let mut used = rewrite_test_intrinsics_expr(scrutinee);
            for arm in arms {
                if let Some(g) = &mut arm.guard {
                    used = merge_used(used, rewrite_test_intrinsics_expr(g));
                }
                used = merge_used(used, rewrite_test_intrinsics_block(&mut arm.body));
            }
            used
        }
        ExprKind::Closure { body, .. } => rewrite_test_intrinsics_expr(body),
        ExprKind::Return(Some(value)) => rewrite_test_intrinsics_expr(value),
        ExprKind::Binary { left, right, .. } => merge_used(
            rewrite_test_intrinsics_expr(left),
            rewrite_test_intrinsics_expr(right),
        ),
        _ => (false, false),
    }
}
