use std::collections::{HashMap, HashSet};

use wings_source::{SourceId, Span};
use wings_syntax::ast::{
    Actor, Block, Expr, ExprKind, Function, Handler, HandlerKind, InterpolatedPart, Statement,
};

use super::{EffectKind, EffectSite, ErrorPathKind, ErrorPathSite, HandlerEffectSummary};

#[derive(Clone, Copy)]
pub(super) struct FnEntry<'a> {
    pub(super) func: &'a Function,
    pub(super) source: SourceId,
}

fn is_result_namespace(ns: &str) -> bool {
    ns == "Result" || ns.starts_with("Result$")
}

struct Collector<'a> {
    states: HashSet<&'a str>,
    actor_fns: HashMap<&'a str, FnEntry<'a>>,
    top_fns: &'a HashMap<&'a str, FnEntry<'a>>,
    effects: Vec<EffectSite>,
    error_paths: Vec<ErrorPathSite>,
    visiting: HashSet<&'a str>,
    chain: Vec<String>,
    current_source: SourceId,
}

impl<'a> Collector<'a> {
    fn push_effect(&mut self, kind: EffectKind, span: Span) {
        self.effects.push(EffectSite {
            kind,
            source: self.current_source,
            span,
            chain: self.chain.clone(),
        });
    }

    fn push_error_path(&mut self, kind: ErrorPathKind, span: Span) {
        self.error_paths.push(ErrorPathSite {
            kind,
            source: self.current_source,
            span,
            chain: self.chain.clone(),
        });
    }

    fn walk_block(&mut self, block: &'a Block, locals: &HashSet<&'a str>) {
        let mut scope = locals.clone();
        for stmt in &block.statements {
            self.walk_stmt(stmt, &mut scope);
        }
        if let Some(tail) = &block.tail {
            self.walk_expr(tail, &scope);
        }
    }

    fn walk_stmt(&mut self, stmt: &'a Statement, locals: &mut HashSet<&'a str>) {
        match stmt {
            Statement::Let { name, value, .. } => {
                self.walk_expr(value, locals);
                locals.insert(name.text.as_str());
            }
            Statement::LetElse {
                value,
                guards,
                else_branch,
                ..
            } => {
                self.walk_expr(value, locals);
                for (_, g) in guards {
                    self.walk_expr(g, locals);
                }
                self.walk_block(else_branch, locals);
            }
            Statement::Assign { target, value, .. } => {
                self.walk_expr(value, locals);
                let base = target.base.text.as_str();
                if !locals.contains(base) && self.states.contains(base) {
                    self.push_effect(EffectKind::StateWrite(base.to_owned()), target.base.span);
                }
            }
            Statement::MapAssign {
                target,
                key,
                value,
                span,
                ..
            } => {
                self.walk_expr(key, locals);
                self.walk_expr(value, locals);
                let base = target.base.text.as_str();
                if !locals.contains(base) && self.states.contains(base) {
                    self.push_effect(EffectKind::StateWrite(base.to_owned()), *span);
                }
            }
            Statement::While {
                condition, body, ..
            } => {
                self.walk_expr(condition, locals);
                self.walk_block(body, locals);
            }
            Statement::ForRange {
                binding,
                start,
                end,
                body,
                ..
            } => {
                self.walk_expr(start, locals);
                self.walk_expr(end, locals);
                let mut inner = locals.clone();
                inner.insert(binding.text.as_str());
                self.walk_block(body, &inner);
            }
            Statement::ForList {
                binding,
                list,
                body,
                ..
            } => {
                self.walk_expr(list, locals);
                let mut inner = locals.clone();
                inner.insert(binding.text.as_str());
                self.walk_block(body, &inner);
            }
            Statement::ForMap {
                key,
                value,
                map,
                body,
                ..
            } => {
                self.walk_expr(map, locals);
                let mut inner = locals.clone();
                inner.insert(key.text.as_str());
                inner.insert(value.text.as_str());
                self.walk_block(body, &inner);
            }
            Statement::Expr(expr) => self.walk_expr(expr, locals),
        }
    }

    fn walk_expr(&mut self, expr: &'a Expr, locals: &HashSet<&'a str>) {
        match &expr.kind {
            ExprKind::Name(name) => {
                let text = name.text.as_str();
                if !locals.contains(text) && self.states.contains(text) {
                    self.push_effect(EffectKind::StateRead(text.to_owned()), name.span);
                }
            }
            ExprKind::Send {
                target,
                arguments,
                fallible,
                ..
            } => {
                self.walk_expr(target, locals);
                for arg in arguments {
                    self.walk_expr(arg, locals);
                }
                self.push_effect(EffectKind::Send, expr.span);
                if *fallible {
                    self.push_error_path(ErrorPathKind::PreAdmissionReject, expr.span);
                }
            }
            ExprKind::Ask {
                target,
                arguments,
                timeout,
                then_args,
                fallible,
                ..
            } => {
                self.walk_expr(target, locals);
                for arg in arguments {
                    self.walk_expr(arg, locals);
                }
                self.walk_expr(timeout, locals);
                for arg in then_args {
                    self.walk_expr(arg, locals);
                }
                self.push_effect(EffectKind::Ask, expr.span);
                if *fallible {
                    self.push_error_path(ErrorPathKind::PreAdmissionReject, expr.span);
                }
            }
            ExprKind::Spawn { arguments, .. } => {
                for arg in arguments {
                    self.walk_expr(arg, locals);
                }
                self.push_effect(EffectKind::Spawn, expr.span);
            }
            ExprKind::SendAfter {
                target,
                delay,
                arguments,
                fallible,
                ..
            } => {
                self.walk_expr(target, locals);
                self.walk_expr(delay, locals);
                for arg in arguments {
                    self.walk_expr(arg, locals);
                }
                self.push_effect(EffectKind::Timer, expr.span);
                if *fallible {
                    self.push_error_path(ErrorPathKind::PreAdmissionReject, expr.span);
                }
            }
            ExprKind::Monitor { target, .. } => {
                self.walk_expr(target, locals);
                self.push_effect(EffectKind::Monitor, expr.span);
            }
            ExprKind::HostcallAsync {
                capability,
                payload,
                timeout,
                then_args,
                ..
            } => {
                self.walk_expr(capability, locals);
                self.walk_expr(payload, locals);
                self.walk_expr(timeout, locals);
                for arg in then_args {
                    self.walk_expr(arg, locals);
                }
                match &capability.kind {
                    ExprKind::String(name) => self.push_effect(
                        EffectKind::HostIo {
                            capability: name.clone(),
                            asynchronous: true,
                        },
                        expr.span,
                    ),
                    _ => self.push_effect(
                        EffectKind::Unknown("dynamic hostcall_async capability".to_owned()),
                        expr.span,
                    ),
                }
            }
            ExprKind::Call { callee, arguments } => {
                for arg in arguments {
                    self.walk_expr(arg, locals);
                }
                let name = callee.text.as_str();
                match name {
                    "fail" => self.push_error_path(ErrorPathKind::ActorFault, expr.span),
                    "defer_reply" => self.push_effect(EffectKind::Reply, expr.span),
                    "hostcall" => match arguments.first().map(|arg| &arg.kind) {
                        Some(ExprKind::String(cap)) => self.push_effect(
                            EffectKind::HostIo {
                                capability: cap.clone(),
                                asynchronous: false,
                            },
                            expr.span,
                        ),
                        _ => self.push_effect(
                            EffectKind::Unknown("dynamic hostcall capability".to_owned()),
                            expr.span,
                        ),
                    },
                    "gc" | "assert_eq" | "run_actor" => {}
                    _ => {
                        if let Some(entry) = self
                            .actor_fns
                            .get(name)
                            .or_else(|| self.top_fns.get(name))
                            .copied()
                        {
                            if self.visiting.insert(name) {
                                let prev_source = self.current_source;
                                self.current_source = entry.source;
                                self.chain.push(name.to_owned());
                                let mut fn_locals: HashSet<&'a str> = entry
                                    .func
                                    .parameters
                                    .iter()
                                    .map(|p| p.name.text.as_str())
                                    .collect();
                                if !self.actor_fns.contains_key(name) {
                                    for s in &self.states {
                                        fn_locals.insert(*s);
                                    }
                                }
                                self.walk_block(&entry.func.body, &fn_locals);
                                self.chain.pop();
                                self.current_source = prev_source;
                                self.visiting.remove(name);
                            }
                        } else if locals.contains(name) {
                            self.push_effect(
                                EffectKind::Unknown(format!("indirect call '{name}'")),
                                expr.span,
                            );
                        }
                    }
                }
            }
            ExprKind::MethodCall {
                receiver,
                method,
                arguments,
            } => {
                self.walk_expr(receiver, locals);
                for arg in arguments {
                    self.walk_expr(arg, locals);
                }
                match method.text.as_str() {
                    "cancel" | "stop" => self.push_effect(EffectKind::Cancel, expr.span),
                    "reply" => self.push_effect(EffectKind::Reply, expr.span),
                    _ => {}
                }
            }
            ExprKind::Propagate(inner) => {
                self.walk_expr(inner, locals);
                self.push_error_path(ErrorPathKind::ResultErr, expr.span);
            }
            ExprKind::StaticCall {
                namespace,
                method,
                arguments,
            } => {
                for arg in arguments {
                    self.walk_expr(arg, locals);
                }
                if is_result_namespace(&namespace.text) && method.text == "Err" {
                    self.push_error_path(ErrorPathKind::ResultErr, expr.span);
                } else if namespace.text == "Reply" {
                    self.push_error_path(ErrorPathKind::PostAdmissionReply, expr.span);
                }
            }
            ExprKind::Path { namespace, member } => {
                if is_result_namespace(&namespace.text) && member.text == "Err" {
                    self.push_error_path(ErrorPathKind::ResultErr, expr.span);
                } else if namespace.text == "Reply" {
                    self.push_error_path(ErrorPathKind::PostAdmissionReply, expr.span);
                }
            }
            ExprKind::NamedStaticCall { fields, .. } => {
                for (_, v) in fields {
                    self.walk_expr(v, locals);
                }
            }
            ExprKind::InterpolatedString(parts) => {
                for part in parts {
                    if let InterpolatedPart::Expr(inner) = part {
                        self.walk_expr(inner, locals);
                    }
                }
            }
            ExprKind::List { elements, tail } => {
                for elem in elements {
                    self.walk_expr(elem, locals);
                }
                if let Some(t) = tail {
                    self.walk_expr(t, locals);
                }
            }
            ExprKind::ListComprehension {
                binding,
                list,
                conditions,
                body,
            } => {
                self.walk_expr(list, locals);
                let mut inner = locals.clone();
                inner.insert(binding.text.as_str());
                for (_, cond) in conditions {
                    self.walk_expr(cond, &inner);
                }
                self.walk_expr(body, &inner);
            }
            ExprKind::Map(entries) => {
                for (k, v) in entries {
                    self.walk_expr(k, locals);
                    self.walk_expr(v, locals);
                }
            }
            ExprKind::StructInit { base, fields, .. } => {
                if let Some(b) = base {
                    self.walk_expr(b, locals);
                }
                for (_, v) in fields {
                    self.walk_expr(v, locals);
                }
            }
            ExprKind::Field { value, .. }
            | ExprKind::Argument { value, .. }
            | ExprKind::Negate(value)
            | ExprKind::Not(value) => self.walk_expr(value, locals),
            ExprKind::Slice {
                receiver,
                start,
                end,
            } => {
                self.walk_expr(receiver, locals);
                if let Some(s) = start {
                    self.walk_expr(s, locals);
                }
                if let Some(e) = end {
                    self.walk_expr(e, locals);
                }
            }
            ExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.walk_expr(condition, locals);
                self.walk_block(then_branch, locals);
                if let Some(eb) = else_branch {
                    self.walk_block(eb, locals);
                }
            }
            ExprKind::IfLet {
                value,
                guards,
                then_branch,
                else_branch,
                ..
            } => {
                self.walk_expr(value, locals);
                for (_, g) in guards {
                    self.walk_expr(g, locals);
                }
                self.walk_block(then_branch, locals);
                if let Some(eb) = else_branch {
                    self.walk_block(eb, locals);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.walk_expr(scrutinee, locals);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.walk_expr(g, locals);
                    }
                    self.walk_block(&arm.body, locals);
                }
            }
            ExprKind::Closure { parameters, body } => {
                let mut inner = locals.clone();
                for p in parameters {
                    inner.insert(p.text.as_str());
                }
                self.walk_expr(body, &inner);
            }
            ExprKind::Return(Some(v)) => self.walk_expr(v, locals),
            ExprKind::Binary { left, right, .. } => {
                self.walk_expr(left, locals);
                self.walk_expr(right, locals);
            }
            _ => {}
        }
    }
}

pub(super) fn summarize_handler(
    actor: &Actor,
    actor_source: SourceId,
    handler: &Handler,
    top_fns: &HashMap<&str, FnEntry<'_>>,
    unknown_dependencies: bool,
) -> HandlerEffectSummary {
    let states: HashSet<&str> = actor.states.iter().map(|s| s.name.text.as_str()).collect();
    let actor_fns: HashMap<&str, FnEntry<'_>> = actor
        .functions
        .iter()
        .map(|f| {
            (
                f.name.text.as_str(),
                FnEntry {
                    func: f,
                    source: actor_source,
                },
            )
        })
        .collect();
    let mut collector = Collector {
        states,
        actor_fns,
        top_fns,
        effects: Vec::new(),
        error_paths: Vec::new(),
        visiting: HashSet::new(),
        chain: Vec::new(),
        current_source: actor_source,
    };
    if handler.kind == HandlerKind::Reply {
        collector.push_error_path(ErrorPathKind::PostAdmissionReply, handler.name.span);
    }
    let locals: HashSet<&str> = handler
        .parameters
        .iter()
        .map(|p| p.name.text.as_str())
        .collect();
    collector.walk_block(&handler.body, &locals);
    HandlerEffectSummary {
        actor: actor.name.text.clone(),
        handler: handler.name.text.clone(),
        source: actor_source,
        span: handler.name.span,
        effects: collector.effects,
        error_paths: collector.error_paths,
        unknown_dependencies,
    }
}
