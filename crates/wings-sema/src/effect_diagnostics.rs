use wings_source::{Diagnostic, MAX_DIAGNOSTICS, Span};
use wings_syntax::ast::{BinaryOperator, Block, Expr, ExprKind, InterpolatedPart, Statement};

use super::Checker;

#[derive(Clone, Copy)]
struct Flow {
    effect: Option<Span>,
    diverged: bool,
}

impl Flow {
    fn normal(effect: Option<Span>) -> Self {
        Self {
            effect,
            diverged: false,
        }
    }

    fn diverged() -> Self {
        Self {
            effect: None,
            diverged: true,
        }
    }

    fn join(self, other: Self) -> Self {
        match (self.diverged, other.diverged) {
            (true, true) => Self::diverged(),
            (true, false) => other,
            (false, true) => self,
            (false, false) => Self::normal(self.effect.or(other.effect)),
        }
    }
}

impl Checker {
    pub(super) fn warn_related(
        &mut self,
        code: &'static str,
        message: impl Into<String>,
        span: Span,
        related: Span,
    ) {
        if self.diagnostics.len() < MAX_DIAGNOSTICS {
            let mut diagnostic = Diagnostic::warning(code, message, span).with_related(related);
            diagnostic.source = self.current_source;
            self.diagnostics.push(diagnostic);
        }
    }

    pub(super) fn check_handler_effect_faults(&mut self, body: &Block) {
        let _ = self.walk_effect_block(body, Flow::normal(None));
    }

    fn walk_effect_block(&mut self, block: &Block, mut flow: Flow) -> Flow {
        for stmt in &block.statements {
            if flow.diverged {
                break;
            }
            flow = self.walk_effect_stmt(stmt, flow);
        }
        if !flow.diverged
            && let Some(tail) = &block.tail
        {
            flow = self.walk_effect_expr(tail, flow);
        }
        flow
    }

    fn walk_effect_stmt(&mut self, stmt: &Statement, flow: Flow) -> Flow {
        match stmt {
            Statement::Let { value, .. } => self.walk_effect_expr(value, flow),
            Statement::Assign { value, .. } => self.walk_effect_expr(value, flow),
            Statement::MapAssign { key, value, .. } => {
                let after_key = self.walk_effect_expr(key, flow);
                if after_key.diverged {
                    return after_key;
                }
                self.walk_effect_expr(value, after_key)
            }
            Statement::Expr(expr) => self.walk_effect_expr(expr, flow),
            Statement::LetElse {
                value,
                guards,
                else_branch,
                ..
            } => {
                let after_val = self.walk_effect_expr(value, flow);
                if after_val.diverged {
                    return after_val;
                }
                let mut cur = after_val;
                let mut any_else_eff = after_val.effect;
                for (_, guard) in guards {
                    cur = self.walk_effect_expr(guard, cur);
                    if cur.diverged {
                        break;
                    }
                    any_else_eff = any_else_eff.or(cur.effect);
                }
                let _ = self.walk_effect_block(else_branch, Flow::normal(any_else_eff));
                cur
            }
            Statement::While {
                condition, body, ..
            } => {
                let after_cond = self.walk_effect_expr(condition, flow);
                if after_cond.diverged {
                    return after_cond;
                }
                let body_flow = self.walk_effect_block(body, after_cond);
                // Second pass catches effect on iteration N followed by fail() on iteration N+1.
                if !body_flow.diverged && body_flow.effect.is_some() && after_cond.effect.is_none()
                {
                    let _ = self.walk_effect_expr(condition, body_flow);
                    let _ = self.walk_effect_block(body, body_flow);
                }
                after_cond.join(body_flow)
            }
            Statement::ForRange {
                start, end, body, ..
            } => {
                let f1 = self.walk_effect_expr(start, flow);
                if f1.diverged {
                    return f1;
                }
                let f2 = self.walk_effect_expr(end, f1);
                if f2.diverged {
                    return f2;
                }
                let body_flow = self.walk_effect_block(body, f2);
                if !body_flow.diverged && body_flow.effect.is_some() && f2.effect.is_none() {
                    let _ = self.walk_effect_block(body, body_flow);
                }
                f2.join(body_flow)
            }
            Statement::ForList { list, body, .. } => {
                let f1 = self.walk_effect_expr(list, flow);
                if f1.diverged {
                    return f1;
                }
                let body_flow = self.walk_effect_block(body, f1);
                if !body_flow.diverged && body_flow.effect.is_some() && f1.effect.is_none() {
                    let _ = self.walk_effect_block(body, body_flow);
                }
                f1.join(body_flow)
            }
            Statement::ForMap { map, body, .. } => {
                let f1 = self.walk_effect_expr(map, flow);
                if f1.diverged {
                    return f1;
                }
                let body_flow = self.walk_effect_block(body, f1);
                if !body_flow.diverged && body_flow.effect.is_some() && f1.effect.is_none() {
                    let _ = self.walk_effect_block(body, body_flow);
                }
                f1.join(body_flow)
            }
        }
    }

    fn walk_effect_exprs(&mut self, exprs: &[Expr], mut flow: Flow) -> Flow {
        for expr in exprs {
            if flow.diverged {
                break;
            }
            flow = self.walk_effect_expr(expr, flow);
        }
        flow
    }

    fn walk_effect_expr(&mut self, expr: &Expr, flow: Flow) -> Flow {
        if flow.diverged {
            return flow;
        }
        match &expr.kind {
            ExprKind::Send {
                target, arguments, ..
            } => {
                let f = self.walk_effect_expr(target, flow);
                let f = self.walk_effect_exprs(arguments, f);
                if f.diverged {
                    f
                } else {
                    Flow::normal(f.effect.or(Some(expr.span)))
                }
            }
            ExprKind::SendAfter {
                target,
                delay,
                arguments,
                ..
            } => {
                let f = self.walk_effect_expr(target, flow);
                let f = self.walk_effect_expr(delay, f);
                let f = self.walk_effect_exprs(arguments, f);
                if f.diverged {
                    f
                } else {
                    Flow::normal(f.effect.or(Some(expr.span)))
                }
            }
            ExprKind::Ask {
                target,
                arguments,
                timeout,
                then_args,
                ..
            } => {
                let f = self.walk_effect_expr(target, flow);
                let f = self.walk_effect_exprs(arguments, f);
                let f = self.walk_effect_expr(timeout, f);
                let f = self.walk_effect_exprs(then_args, f);
                if f.diverged {
                    f
                } else {
                    Flow::normal(f.effect.or(Some(expr.span)))
                }
            }
            ExprKind::Monitor { target, .. } => {
                let f = self.walk_effect_expr(target, flow);
                if f.diverged {
                    f
                } else {
                    Flow::normal(f.effect.or(Some(expr.span)))
                }
            }
            ExprKind::Spawn { arguments, .. } => {
                let f = self.walk_effect_exprs(arguments, flow);
                if f.diverged {
                    f
                } else {
                    Flow::normal(f.effect.or(Some(expr.span)))
                }
            }
            ExprKind::HostcallAsync {
                capability,
                payload,
                timeout,
                then_args,
                ..
            } => {
                let f = self.walk_effect_expr(capability, flow);
                let f = self.walk_effect_expr(payload, f);
                let f = self.walk_effect_expr(timeout, f);
                let f = self.walk_effect_exprs(then_args, f);
                if f.diverged {
                    f
                } else {
                    Flow::normal(f.effect.or(Some(expr.span)))
                }
            }
            ExprKind::Call { callee, arguments } => {
                let f = self.walk_effect_exprs(arguments, flow);
                if f.diverged {
                    return f;
                }
                if callee.text == "fail" {
                    if let Some(effect_span) = f.effect {
                        self.warn_related(
                            "W001",
                            "explicit fail() after a side effect on the same path: candidate state will roll back, but already-dispatched effects will not be undone",
                            expr.span,
                            effect_span,
                        );
                    }
                    return Flow::diverged();
                }
                if callee.text == "hostcall" {
                    return Flow::normal(f.effect.or(Some(expr.span)));
                }
                f
            }
            ExprKind::MethodCall {
                receiver,
                method,
                arguments,
            } => {
                let f = self.walk_effect_expr(receiver, flow);
                let f = self.walk_effect_exprs(arguments, f);
                if f.diverged {
                    return f;
                }
                if matches!(method.text.as_str(), "cancel" | "stop") {
                    return Flow::normal(f.effect.or(Some(expr.span)));
                }
                f
            }
            ExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let after_cond = self.walk_effect_expr(condition, flow);
                if after_cond.diverged {
                    return after_cond;
                }
                let then_flow = self.walk_effect_block(then_branch, after_cond);
                let else_flow = match else_branch {
                    Some(block) => self.walk_effect_block(block, after_cond),
                    None => after_cond,
                };
                then_flow.join(else_flow)
            }
            ExprKind::IfLet {
                value,
                guards,
                then_branch,
                else_branch,
                ..
            } => {
                let after_val = self.walk_effect_expr(value, flow);
                if after_val.diverged {
                    return after_val;
                }
                let mut cur = after_val;
                let mut else_eff = after_val.effect;
                for (_, guard) in guards {
                    cur = self.walk_effect_expr(guard, cur);
                    if cur.diverged {
                        break;
                    }
                    else_eff = else_eff.or(cur.effect);
                }
                let then_flow = if cur.diverged {
                    cur
                } else {
                    self.walk_effect_block(then_branch, cur)
                };
                let else_flow = match else_branch {
                    Some(block) => self.walk_effect_block(block, Flow::normal(else_eff)),
                    None => Flow::normal(else_eff),
                };
                then_flow.join(else_flow)
            }
            ExprKind::Match { scrutinee, arms } => {
                let after_scrut = self.walk_effect_expr(scrutinee, flow);
                if after_scrut.diverged {
                    return after_scrut;
                }
                let mut joined: Option<Flow> = None;
                for arm in arms {
                    let arm_flow = self.walk_effect_block(&arm.body, after_scrut);
                    joined = Some(match joined {
                        Some(prev) => prev.join(arm_flow),
                        None => arm_flow,
                    });
                }
                joined.unwrap_or(after_scrut)
            }
            ExprKind::Binary {
                operator,
                left,
                right,
            } => {
                let after_left = self.walk_effect_expr(left, flow);
                if after_left.diverged {
                    return after_left;
                }
                if matches!(
                    operator,
                    BinaryOperator::And | BinaryOperator::Or | BinaryOperator::Coalesce
                ) {
                    let after_right = self.walk_effect_expr(right, after_left);
                    after_left.join(after_right)
                } else {
                    self.walk_effect_expr(right, after_left)
                }
            }
            ExprKind::Return(value) => {
                if let Some(expr) = value {
                    let _ = self.walk_effect_expr(expr, flow);
                }
                Flow::diverged()
            }
            ExprKind::Break(_) | ExprKind::Continue(_) => Flow::diverged(),
            ExprKind::Propagate(inner)
            | ExprKind::Negate(inner)
            | ExprKind::Not(inner)
            | ExprKind::Field { value: inner, .. }
            | ExprKind::Argument { value: inner, .. } => self.walk_effect_expr(inner, flow),
            ExprKind::InterpolatedString(parts) => {
                let mut cur = flow;
                for part in parts {
                    if let InterpolatedPart::Expr(inner) = part {
                        cur = self.walk_effect_expr(inner, cur);
                    }
                }
                cur
            }
            ExprKind::List { elements, tail } => {
                let f = self.walk_effect_exprs(elements, flow);
                if let Some(t) = tail {
                    self.walk_effect_expr(t, f)
                } else {
                    f
                }
            }
            ExprKind::ListComprehension {
                list,
                conditions,
                body,
                ..
            } => {
                let mut cur = self.walk_effect_expr(list, flow);
                for (_, cond) in conditions {
                    cur = self.walk_effect_expr(cond, cur);
                }
                let body_flow = self.walk_effect_expr(body, cur);
                cur.join(body_flow)
            }
            ExprKind::Map(entries) => {
                let mut cur = flow;
                for (k, v) in entries {
                    cur = self.walk_effect_expr(k, cur);
                    cur = self.walk_effect_expr(v, cur);
                }
                cur
            }
            ExprKind::StructInit { base, fields, .. } => {
                let mut cur = flow;
                for (_, val) in fields {
                    cur = self.walk_effect_expr(val, cur);
                }
                if let Some(b) = base {
                    cur = self.walk_effect_expr(b, cur);
                }
                cur
            }
            ExprKind::Slice {
                receiver,
                start,
                end,
            } => {
                let mut cur = self.walk_effect_expr(receiver, flow);
                if let Some(s) = start {
                    cur = self.walk_effect_expr(s, cur);
                }
                if let Some(e) = end {
                    cur = self.walk_effect_expr(e, cur);
                }
                cur
            }
            ExprKind::StaticCall { arguments, .. } => self.walk_effect_exprs(arguments, flow),
            ExprKind::NamedStaticCall { fields, .. } => {
                let mut cur = flow;
                for (_, val) in fields {
                    cur = self.walk_effect_expr(val, cur);
                }
                cur
            }
            ExprKind::Closure { body, .. } => self.walk_effect_expr(body, flow),
            ExprKind::Path { .. }
            | ExprKind::Integer(_)
            | ExprKind::Duration(_)
            | ExprKind::Size(_)
            | ExprKind::Float(_)
            | ExprKind::String(_)
            | ExprKind::Bytes(_)
            | ExprKind::Boolean(_)
            | ExprKind::Unit
            | ExprKind::Null
            | ExprKind::SelfPid
            | ExprKind::Name(_)
            | ExprKind::FunctionValue { .. }
            | ExprKind::Error => flow,
        }
    }
}
