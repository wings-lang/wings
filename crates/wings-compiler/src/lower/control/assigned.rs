use crate::lower::*;

pub(crate) fn collect_assigned_block(
    block: &Block,
    shadowed: &mut BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    let mut local_shadow = shadowed.clone();
    for statement in &block.statements {
        match statement {
            Statement::Let { name, value, .. } => {
                collect_assigned_expr(value, &local_shadow, out);
                if name.text != "_" && !name.text.is_empty() {
                    local_shadow.insert(name.text.clone());
                }
            }
            Statement::LetElse {
                pattern,
                value,
                guards,
                else_branch,
                ..
            } => {
                collect_assigned_expr(value, &local_shadow, out);
                collect_assigned_block(else_branch, &mut local_shadow.clone(), out);
                collect_pattern_bindings(pattern, &mut local_shadow);
                for (guard_pat, guard_expr) in guards {
                    collect_assigned_expr(guard_expr, &local_shadow, out);
                    if let Some(guard_pat) = guard_pat {
                        collect_pattern_bindings(guard_pat, &mut local_shadow);
                    }
                }
            }
            Statement::Assign { target, value, .. } => {
                collect_assigned_expr(value, &local_shadow, out);
                if !local_shadow.contains(&target.base.text) {
                    out.insert(target.base.text.clone());
                }
            }
            Statement::MapAssign {
                target, key, value, ..
            } => {
                collect_assigned_expr(key, &local_shadow, out);
                collect_assigned_expr(value, &local_shadow, out);
                if !local_shadow.contains(&target.base.text) {
                    out.insert(target.base.text.clone());
                }
            }
            Statement::Expr(expr) => collect_assigned_expr(expr, &local_shadow, out),
            Statement::While {
                condition, body, ..
            } => {
                collect_assigned_expr(condition, &local_shadow, out);
                collect_assigned_block(body, &mut local_shadow, out);
            }
            Statement::ForRange {
                binding,
                start,
                end,
                body,
                ..
            } => {
                collect_assigned_expr(start, &local_shadow, out);
                collect_assigned_expr(end, &local_shadow, out);
                let mut inner_shadow = local_shadow.clone();
                if binding.text != "_" && !binding.text.is_empty() {
                    inner_shadow.insert(binding.text.clone());
                }
                collect_assigned_block(body, &mut inner_shadow, out);
            }
            Statement::ForList {
                binding,
                list,
                body,
                ..
            } => {
                collect_assigned_expr(list, &local_shadow, out);
                let mut inner_shadow = local_shadow.clone();
                if binding.text != "_" && !binding.text.is_empty() {
                    inner_shadow.insert(binding.text.clone());
                }
                collect_assigned_block(body, &mut inner_shadow, out);
            }
            Statement::ForMap {
                key,
                value,
                map,
                body,
                ..
            } => {
                collect_assigned_expr(map, &local_shadow, out);
                let mut inner_shadow = local_shadow.clone();
                if key.text != "_" && !key.text.is_empty() {
                    inner_shadow.insert(key.text.clone());
                }
                if value.text != "_" && !value.text.is_empty() {
                    inner_shadow.insert(value.text.clone());
                }
                collect_assigned_block(body, &mut inner_shadow, out);
            }
        }
    }
    if let Some(tail) = &block.tail {
        collect_assigned_expr(tail, &local_shadow, out);
    }
}

pub(crate) fn collect_assigned_arm(arm: &MatchArm, out: &mut BTreeSet<String>) {
    let mut shadowed = BTreeSet::new();
    collect_pattern_bindings(&arm.pattern, &mut shadowed);
    if let Some(guard) = &arm.guard {
        collect_assigned_expr(guard, &shadowed, out);
    }
    collect_assigned_block(&arm.body, &mut shadowed, out);
}

pub(crate) fn collect_pattern_bindings(pattern: &MatchPattern, shadowed: &mut BTreeSet<String>) {
    match pattern {
        MatchPattern::Bytes(parts, _) => shadowed.extend(
            parts
                .iter()
                .filter_map(|part| part.binding().map(|name| name.text.clone())),
        ),
        MatchPattern::Binding(name) => {
            if name.text != "_" && !name.text.is_empty() {
                shadowed.insert(name.text.clone());
            }
        }
        MatchPattern::ConsList { head, tail, .. } => {
            collect_pattern_bindings(head, shadowed);
            collect_pattern_bindings(tail, shadowed);
        }
        MatchPattern::Tuple { elements, .. } => {
            for p in elements {
                collect_pattern_bindings(p, shadowed);
            }
        }
        MatchPattern::Struct { fields, .. } => {
            for (_, p) in fields {
                collect_pattern_bindings(p, shadowed);
            }
        }
        MatchPattern::Or { patterns, .. } => {
            if let Some(first) = patterns.first() {
                collect_pattern_bindings(first, shadowed);
            }
        }
        MatchPattern::EnumVariant { args, .. } => match args {
            wings_syntax::ast::EnumPatternArgs::Unit => {}
            wings_syntax::ast::EnumPatternArgs::Tuple(subpats) => {
                for p in subpats {
                    collect_pattern_bindings(p, shadowed);
                }
            }
            wings_syntax::ast::EnumPatternArgs::Named(fields) => {
                for (_, p) in fields {
                    collect_pattern_bindings(p, shadowed);
                }
            }
        },
        _ => {}
    }
}

pub(crate) fn collect_assigned_expr(
    expr: &Expr,
    shadowed: &BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    match &expr.kind {
        ExprKind::InterpolatedString(parts) => {
            for part in parts {
                if let InterpolatedPart::Expr(inner) = part {
                    collect_assigned_expr(inner, shadowed, out);
                }
            }
        }
        ExprKind::List { elements, tail } => {
            for elem in elements {
                collect_assigned_expr(elem, shadowed, out);
            }
            if let Some(t) = tail {
                collect_assigned_expr(t, shadowed, out);
            }
        }
        ExprKind::ListComprehension {
            binding,
            list,
            conditions,
            body,
        } => {
            collect_assigned_expr(list, shadowed, out);
            let mut inner_shadow = shadowed.clone();
            if binding.text != "_" && !binding.text.is_empty() {
                inner_shadow.insert(binding.text.clone());
            }
            for (pattern, guard) in conditions {
                collect_assigned_expr(guard, &inner_shadow, out);
                if let Some(pattern) = pattern {
                    collect_pattern_bindings(pattern, &mut inner_shadow);
                }
            }
            collect_assigned_expr(body, &inner_shadow, out);
        }
        ExprKind::Map(entries) => {
            for (k, v) in entries {
                collect_assigned_expr(k, shadowed, out);
                collect_assigned_expr(v, shadowed, out);
            }
        }
        ExprKind::StructInit { base, fields, .. } => {
            for (_, val) in fields {
                collect_assigned_expr(val, shadowed, out);
            }
            if let Some(b) = base {
                collect_assigned_expr(b, shadowed, out);
            }
        }
        ExprKind::Argument { value, .. }
        | ExprKind::Field { value, .. }
        | ExprKind::Negate(value)
        | ExprKind::Not(value) => {
            collect_assigned_expr(value, shadowed, out);
        }
        ExprKind::Slice {
            receiver,
            start,
            end,
        } => {
            collect_assigned_expr(receiver, shadowed, out);
            if let Some(start) = start {
                collect_assigned_expr(start, shadowed, out);
            }
            if let Some(end) = end {
                collect_assigned_expr(end, shadowed, out);
            }
        }
        ExprKind::MethodCall {
            receiver,
            arguments,
            ..
        } => {
            collect_assigned_expr(receiver, shadowed, out);
            for arg in arguments {
                collect_assigned_expr(arg, shadowed, out);
            }
        }
        ExprKind::NamedStaticCall { fields, .. } => {
            for (_, val) in fields {
                collect_assigned_expr(val, shadowed, out);
            }
        }
        ExprKind::StaticCall { arguments, .. } | ExprKind::Call { arguments, .. } => {
            for arg in arguments {
                collect_assigned_expr(arg, shadowed, out);
            }
        }
        ExprKind::Send {
            target, arguments, ..
        } => {
            collect_assigned_expr(target, shadowed, out);
            for arg in arguments {
                collect_assigned_expr(arg, shadowed, out);
            }
        }
        ExprKind::SendAfter {
            target,
            delay,
            arguments,
            ..
        } => {
            collect_assigned_expr(target, shadowed, out);
            collect_assigned_expr(delay, shadowed, out);
            for arg in arguments {
                collect_assigned_expr(arg, shadowed, out);
            }
        }
        ExprKind::Monitor { target, .. } => {
            collect_assigned_expr(target, shadowed, out);
        }
        ExprKind::Ask {
            target,
            arguments,
            timeout,
            then_args,
            ..
        } => {
            collect_assigned_expr(target, shadowed, out);
            collect_assigned_expr(timeout, shadowed, out);
            for arg in arguments {
                collect_assigned_expr(arg, shadowed, out);
            }
            for arg in then_args {
                collect_assigned_expr(arg, shadowed, out);
            }
        }
        ExprKind::HostcallAsync {
            capability,
            payload,
            timeout,
            then_args,
            ..
        } => {
            collect_assigned_expr(capability, shadowed, out);
            collect_assigned_expr(payload, shadowed, out);
            collect_assigned_expr(timeout, shadowed, out);
            for arg in then_args {
                collect_assigned_expr(arg, shadowed, out);
            }
        }
        ExprKind::IfLet {
            pattern,
            value,
            guards,
            then_branch,
            else_branch,
        } => {
            collect_assigned_expr(value, shadowed, out);
            let mut inner_shadow = shadowed.clone();
            collect_pattern_bindings(pattern, &mut inner_shadow);
            for (pattern, guard) in guards {
                collect_assigned_expr(guard, &inner_shadow, out);
                if let Some(pattern) = pattern {
                    collect_pattern_bindings(pattern, &mut inner_shadow);
                }
            }
            collect_assigned_block(then_branch, &mut inner_shadow, out);
            if let Some(else_blk) = else_branch {
                let mut else_shadow = shadowed.clone();
                collect_assigned_block(else_blk, &mut else_shadow, out);
            }
        }
        ExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_assigned_expr(condition, shadowed, out);
            collect_assigned_block(then_branch, &mut shadowed.clone(), out);
            if let Some(else_blk) = else_branch {
                collect_assigned_block(else_blk, &mut shadowed.clone(), out);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            collect_assigned_expr(scrutinee, shadowed, out);
            for arm in arms {
                let mut arm_shadow = shadowed.clone();
                collect_pattern_bindings(&arm.pattern, &mut arm_shadow);
                if let Some(guard) = &arm.guard {
                    collect_assigned_expr(guard, &arm_shadow, out);
                }
                collect_assigned_block(&arm.body, &mut arm_shadow, out);
            }
        }
        ExprKind::Binary { .. } => {
            let mut rhs_stack = Vec::new();
            let mut current = expr;
            while let ExprKind::Binary { left, right, .. } = &current.kind {
                rhs_stack.push(right);
                current = left;
            }
            collect_assigned_expr(current, shadowed, out);
            for right in rhs_stack.into_iter().rev() {
                collect_assigned_expr(right, shadowed, out);
            }
        }
        ExprKind::Propagate(value) | ExprKind::Return(Some(value)) => {
            collect_assigned_expr(value, shadowed, out);
        }
        _ => {}
    }
}
