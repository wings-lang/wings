//! Static local-path diagnostics for resource handles (`ReplyTo<T>`, `req`, `timer`, `monitor`).
//!
//! Emits warnings only on provable single-path misuse with two source spans:
//! - `W003`: duplicate `.reply()` on the same `ReplyTo<T>` handle, or discarding `defer_reply()` directly
//! - `W004`: overwriting a locally tracked `req` handle before cancelling or handing it off
//! - `W005`: overwriting a locally tracked `timer`/`monitor` handle or reusing it after `.cancel()`

use std::collections::HashMap;

use wings_source::Span;
use wings_syntax::ast::{Block, Expr, ExprKind, Statement};

use super::Checker;

#[derive(Clone, Copy, PartialEq, Eq)]
enum HandleKind {
    ReplyTo,
    Req,
    TimerOrMonitor,
}

#[derive(Clone, Copy)]
struct HandleState {
    kind: HandleKind,
    span: Span,
    consumed: Option<Span>,
    escaped: bool,
}

#[derive(Clone, Default)]
struct HandleFlow {
    locals: HashMap<String, HandleState>,
    diverged: bool,
}

impl HandleFlow {
    fn join(mut self, other: Self) -> Self {
        match (self.diverged, other.diverged) {
            (true, true) => self,
            (true, false) => other,
            (false, true) => self,
            (false, false) => {
                // Keep only facts provable on both branches.
                self.locals.retain(|name, state| {
                    if let Some(other_state) = other.locals.get(name) {
                        if state.kind != other_state.kind {
                            return false;
                        }
                        state.escaped |= other_state.escaped;
                        if state.consumed.is_none() || other_state.consumed.is_none() {
                            state.consumed = None;
                        }
                        true
                    } else {
                        false
                    }
                });
                self
            }
        }
    }
}

fn classify_handle_creation(expr: &Expr) -> Option<HandleKind> {
    match &expr.kind {
        ExprKind::Call { callee, .. } if callee.text == "defer_reply" => Some(HandleKind::ReplyTo),
        ExprKind::Ask {
            fallible: false, ..
        }
        | ExprKind::HostcallAsync { .. } => Some(HandleKind::Req),
        ExprKind::SendAfter {
            fallible: false, ..
        }
        | ExprKind::Monitor { .. } => Some(HandleKind::TimerOrMonitor),
        _ => None,
    }
}

impl Checker {
    pub(super) fn check_handler_resource_handles(&mut self, body: &Block) {
        let _ = self.walk_handle_block(body, HandleFlow::default(), true);
    }

    fn mark_escaped(&self, expr: &Expr, flow: &mut HandleFlow) {
        if let ExprKind::Name(name) = &expr.kind
            && let Some(entry) = flow.locals.get_mut(&name.text)
        {
            entry.escaped = true;
        }
    }

    fn walk_handle_block(
        &mut self,
        block: &Block,
        mut flow: HandleFlow,
        is_handler_root: bool,
    ) -> HandleFlow {
        for stmt in &block.statements {
            if flow.diverged {
                break;
            }
            flow = self.walk_handle_stmt(stmt, flow);
        }
        if !flow.diverged
            && let Some(tail) = &block.tail
        {
            self.mark_escaped(tail, &mut flow);
            flow = self.walk_handle_expr(tail, flow, false);
        }
        if is_handler_root && !flow.diverged {
            for (name, state) in &flow.locals {
                if state.kind == HandleKind::ReplyTo && state.consumed.is_none() && !state.escaped {
                    self.warn_related(
                        "W003",
                        format!(
                            "deferred reply handle '{name}' is neither returned, stored, nor replied to"
                        ),
                        state.span,
                        block.span,
                    );
                }
            }
        }
        flow
    }

    fn walk_handle_stmt(&mut self, stmt: &Statement, mut flow: HandleFlow) -> HandleFlow {
        match stmt {
            Statement::Let { name, value, .. } => {
                let created = classify_handle_creation(value);
                let checking_bool_result = name.text != "_";
                flow = self.walk_handle_expr(value, flow, checking_bool_result);
                if name.text == "_" {
                    if created == Some(HandleKind::ReplyTo) {
                        self.warn_related(
                            "W003",
                            "defer_reply() handle is immediately discarded; return or store it so the caller can receive a reply",
                            value.span,
                            name.span,
                        );
                    }
                } else if let Some(kind) = created {
                    flow.locals.insert(
                        name.text.clone(),
                        HandleState {
                            kind,
                            span: name.span,
                            consumed: None,
                            escaped: false,
                        },
                    );
                } else {
                    self.mark_escaped(value, &mut flow);
                }
                flow
            }
            Statement::Assign { target, value, .. } => {
                let created = classify_handle_creation(value);
                flow = self.walk_handle_expr(value, flow, false);
                self.mark_escaped(value, &mut flow);
                let base = &target.base.text;
                if let Some(prev) = flow.locals.get(base).copied()
                    && prev.consumed.is_none()
                    && !prev.escaped
                {
                    match prev.kind {
                        HandleKind::Req => self.warn_related(
                            "W004",
                            format!(
                                "local request handle '{base}' is overwritten without cancelling or storing the previous handle"
                            ),
                            target.base.span,
                            prev.span,
                        ),
                        HandleKind::TimerOrMonitor => self.warn_related(
                            "W005",
                            format!(
                                "local timer/monitor handle '{base}' is overwritten without cancelling or storing the previous handle"
                            ),
                            target.base.span,
                            prev.span,
                        ),
                        HandleKind::ReplyTo => self.warn_related(
                            "W003",
                            format!(
                                "deferred reply handle '{base}' is overwritten before replying or returning it"
                            ),
                            target.base.span,
                            prev.span,
                        ),
                    }
                }
                if let Some(kind) = created {
                    flow.locals.insert(
                        base.clone(),
                        HandleState {
                            kind,
                            span: target.base.span,
                            consumed: None,
                            escaped: false,
                        },
                    );
                } else {
                    flow.locals.remove(base);
                }
                flow
            }
            Statement::MapAssign { key, value, .. } => {
                flow = self.walk_handle_expr(key, flow, false);
                self.mark_escaped(value, &mut flow);
                self.walk_handle_expr(value, flow, false)
            }
            Statement::Expr(expr) => {
                if classify_handle_creation(expr) == Some(HandleKind::ReplyTo) {
                    self.warn_related(
                        "W003",
                        "defer_reply() handle is immediately discarded; return or store it so the caller can receive a reply",
                        expr.span,
                        expr.span,
                    );
                }
                self.walk_handle_expr(expr, flow, false)
            }
            Statement::LetElse {
                value,
                guards,
                else_branch,
                ..
            } => {
                flow = self.walk_handle_expr(value, flow, false);
                for (_, g) in guards {
                    flow = self.walk_handle_expr(g, flow, false);
                }
                let _ = self.walk_handle_block(else_branch, flow.clone(), false);
                flow
            }
            Statement::While {
                condition, body, ..
            } => {
                flow = self.walk_handle_expr(condition, flow, false);
                let after_body = self.walk_handle_block(body, flow.clone(), false);
                flow.join(after_body)
            }
            Statement::ForRange {
                start, end, body, ..
            } => {
                flow = self.walk_handle_expr(start, flow, false);
                flow = self.walk_handle_expr(end, flow, false);
                let after_body = self.walk_handle_block(body, flow.clone(), false);
                flow.join(after_body)
            }
            Statement::ForList { list, body, .. } => {
                flow = self.walk_handle_expr(list, flow, false);
                let after_body = self.walk_handle_block(body, flow.clone(), false);
                flow.join(after_body)
            }
            Statement::ForMap { map, body, .. } => {
                flow = self.walk_handle_expr(map, flow, false);
                let after_body = self.walk_handle_block(body, flow.clone(), false);
                flow.join(after_body)
            }
        }
    }

    fn walk_handle_expr(
        &mut self,
        expr: &Expr,
        mut flow: HandleFlow,
        checking_bool_result: bool,
    ) -> HandleFlow {
        match &expr.kind {
            ExprKind::MethodCall {
                receiver,
                method,
                arguments,
            } => {
                flow = self.walk_handle_expr(receiver, flow, false);
                for arg in arguments {
                    self.mark_escaped(arg, &mut flow);
                    flow = self.walk_handle_expr(arg, flow, false);
                }
                if let ExprKind::Name(recv_name) = &receiver.kind
                    && let Some(state) = flow.locals.get_mut(&recv_name.text)
                {
                    match (state.kind, method.text.as_str()) {
                        (HandleKind::ReplyTo, "reply") => {
                            if let Some(prev_reply) = state.consumed {
                                self.warn_related(
                                    "W003",
                                    format!(
                                        "duplicate .reply() on deferred reply handle '{}' on the same path",
                                        recv_name.text
                                    ),
                                    expr.span,
                                    prev_reply,
                                );
                            } else {
                                state.consumed = Some(expr.span);
                            }
                        }
                        (HandleKind::Req, "cancel") => {
                            // Cancellation on `req` is idempotent; mark consumed so overwrite is allowed.
                            state.consumed = state.consumed.or(Some(expr.span));
                        }
                        (HandleKind::TimerOrMonitor, "cancel" | "demonitor") => {
                            if let Some(prev_cancel) = state.consumed {
                                if !checking_bool_result {
                                    self.warn_related(
                                        "W005",
                                        format!(
                                            "timer/monitor handle '{}' is used after already being cancelled on the same path",
                                            recv_name.text
                                        ),
                                        expr.span,
                                        prev_cancel,
                                    );
                                }
                            } else {
                                state.consumed = Some(expr.span);
                            }
                        }
                        _ => {}
                    }
                }
                flow
            }
            ExprKind::Call { callee, arguments } => {
                for arg in arguments {
                    self.mark_escaped(arg, &mut flow);
                    flow = self.walk_handle_expr(arg, flow, false);
                }
                if callee.text == "fail" {
                    flow.diverged = true;
                }
                flow
            }
            ExprKind::Return(value) => {
                if let Some(inner) = value {
                    self.mark_escaped(inner, &mut flow);
                    flow = self.walk_handle_expr(inner, flow, false);
                }
                flow.diverged = true;
                flow
            }
            ExprKind::Break(_) | ExprKind::Continue(_) => {
                flow.diverged = true;
                flow
            }
            ExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                flow = self.walk_handle_expr(condition, flow, false);
                let then_flow = self.walk_handle_block(then_branch, flow.clone(), false);
                let else_flow = match else_branch {
                    Some(eb) => self.walk_handle_block(eb, flow, false),
                    None => flow,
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
                flow = self.walk_handle_expr(value, flow, false);
                for (_, g) in guards {
                    flow = self.walk_handle_expr(g, flow, false);
                }
                let then_flow = self.walk_handle_block(then_branch, flow.clone(), false);
                let else_flow = match else_branch {
                    Some(eb) => self.walk_handle_block(eb, flow, false),
                    None => flow,
                };
                then_flow.join(else_flow)
            }
            ExprKind::Match { scrutinee, arms } => {
                flow = self.walk_handle_expr(scrutinee, flow, false);
                let mut joined: Option<HandleFlow> = None;
                for arm in arms {
                    let mut arm_flow = flow.clone();
                    if let Some(g) = &arm.guard {
                        arm_flow = self.walk_handle_expr(g, arm_flow, false);
                    }
                    arm_flow = self.walk_handle_block(&arm.body, arm_flow, false);
                    joined = Some(match joined {
                        Some(prev) => prev.join(arm_flow),
                        None => arm_flow,
                    });
                }
                joined.unwrap_or(flow)
            }
            ExprKind::List { elements, tail } => {
                for elem in elements {
                    self.mark_escaped(elem, &mut flow);
                    flow = self.walk_handle_expr(elem, flow, false);
                }
                if let Some(t) = tail {
                    self.mark_escaped(t, &mut flow);
                    flow = self.walk_handle_expr(t, flow, false);
                }
                flow
            }
            ExprKind::Map(entries) => {
                for (k, v) in entries {
                    flow = self.walk_handle_expr(k, flow, false);
                    self.mark_escaped(v, &mut flow);
                    flow = self.walk_handle_expr(v, flow, false);
                }
                flow
            }
            ExprKind::StructInit { base, fields, .. } => {
                if let Some(b) = base {
                    flow = self.walk_handle_expr(b, flow, false);
                }
                for (_, v) in fields {
                    self.mark_escaped(v, &mut flow);
                    flow = self.walk_handle_expr(v, flow, false);
                }
                flow
            }
            ExprKind::Binary { left, right, .. } => {
                flow = self.walk_handle_expr(left, flow, false);
                self.walk_handle_expr(right, flow, false)
            }
            ExprKind::Field { value, .. }
            | ExprKind::Argument { value, .. }
            | ExprKind::Propagate(value)
            | ExprKind::Negate(value)
            | ExprKind::Not(value) => self.walk_handle_expr(value, flow, false),
            _ => flow,
        }
    }
}
