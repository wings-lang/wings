use std::collections::{HashMap, HashSet};

use wings_source::Span;
use wings_syntax::ast::{Expr, Name};

use crate::service_contract::{MessageSignature, ServiceContract, is_cross_actor_transferable};
use crate::{Checker, HandlerKind, Reference, Symbol, SymbolKind, Type, is_snake_case};

pub(crate) enum EffectTarget {
    Actor(String),
    Service(String),
}

impl Checker {
    pub(crate) fn resolve_effect_target(
        &mut self,
        target: &Expr,
        scope: &HashMap<String, usize>,
        bare_msg: &str,
    ) -> Option<EffectTarget> {
        match self.expression(target, scope) {
            Type::Pid => {
                self.error("T018", bare_msg, target.span);
                None
            }
            Type::ActorPid(name) => Some(EffectTarget::Actor(name)),
            Type::ServicePid(name) => Some(EffectTarget::Service(name)),
            Type::Unknown => None,
            other => {
                self.error("T005", format!("expected pid, found {other}"), target.span);
                None
            }
        }
    }

    pub(crate) fn lookup_target_handler(
        &mut self,
        target: &EffectTarget,
        name: &str,
        span: Span,
    ) -> Option<usize> {
        match target {
            EffectTarget::Actor(target_actor) => {
                self.actor_targets.insert(target_actor.clone());
                self.target_actors
                    .insert((self.source_id(), span), target_actor.clone());
                if target_actor == &self.current_actor {
                    self.handlers.get(name).copied()
                } else {
                    self.actor_handlers
                        .get(target_actor)
                        .and_then(|m| m.get(name))
                        .copied()
                }
            }
            EffectTarget::Service(service_name) => {
                self.target_services
                    .insert((self.source_id(), span), service_name.clone());
                self.service_messages
                    .get(service_name)
                    .and_then(|m| m.get(name))
                    .copied()
            }
        }
    }

    pub(crate) fn check_message_args(
        &mut self,
        target: &EffectTarget,
        message: &Name,
        parameters: &[(String, Type)],
        arguments: &[Expr],
        arg_types: &[Type],
        expr_span: Span,
    ) {
        if arguments.len() != parameters.len() {
            self.error(
                "T013",
                format!(
                    "message '{}' expects {} argument(s), found {}",
                    message.text,
                    parameters.len(),
                    arguments.len()
                ),
                expr_span,
            );
        }
        for ((actual, (_, expected)), arg) in arg_types.iter().zip(parameters).zip(arguments) {
            self.require(actual, expected, arg.span);
            if let EffectTarget::Actor(target_actor) = target {
                self.check_cross_actor_struct(target_actor, expected, arg.span);
            }
        }
    }

    pub(crate) fn actor_implements_service(&self, actor: &str, service: &str) -> bool {
        self.actor_implements
            .get(actor)
            .is_some_and(|services| services.iter().any(|name| name == service))
    }

    pub(crate) fn register_service_decls(
        &mut self,
        program: &wings_syntax::ast::Program,
        _file_span: Span,
    ) {
        for (service_index, decl) in program.services.iter().enumerate() {
            self.set_service_source(service_index);
            let local = self
                .visibility
                .as_ref()
                .is_none_or(|visibility| service_index < visibility.local_service_count);
            self.set_type_context(local);
            let diag_checkpoint = self.diagnostics.len();

            if self.structs.contains_key(&decl.name.text)
                || self.enums.contains_key(&decl.name.text)
                || self.pending_type_aliases.contains_key(&decl.name.text)
                || self.actor_symbols.contains_key(&decl.name.text)
                || crate::types::builtin_type(&decl.name.text).is_some()
            {
                if local {
                    self.error(
                        "T004",
                        format!("duplicate or reserved service name '{}'", decl.name.text),
                        decl.name.span,
                    );
                } else {
                    self.diagnostics.truncate(diag_checkpoint);
                }
                continue;
            }

            let mut msg_names = HashSet::new();
            let mut msg_symbols = HashMap::new();
            let mut messages = Vec::with_capacity(decl.messages.len());

            for msg in &decl.messages {
                if !msg.name.text.is_empty() && !is_snake_case(&msg.name.text) {
                    self.error(
                        "T020",
                        "service message names must use snake_case",
                        msg.name.span,
                    );
                }
                if !msg.name.text.is_empty() && !msg_names.insert(msg.name.text.clone()) {
                    self.error(
                        "T004",
                        format!(
                            "duplicate message '{}' in service '{}'",
                            msg.name.text, decl.name.text
                        ),
                        msg.name.span,
                    );
                    continue;
                }
                if msg.parameters.len() > 64 {
                    self.error(
                        "T016",
                        "too many parameters: service message exceeds 64 parameters",
                        msg.name.span,
                    );
                }
                let mut param_names = HashSet::new();
                let mut param_types = Vec::with_capacity(msg.parameters.len());
                let mut named_params = Vec::with_capacity(msg.parameters.len());
                let mut total_nodes = 0usize;
                for param in &msg.parameters {
                    if !param.name.text.is_empty() && !is_snake_case(&param.name.text) {
                        self.error(
                            "T020",
                            "parameter names must use snake_case",
                            param.name.span,
                        );
                    }
                    if !param.name.text.is_empty()
                        && param.name.text != "_"
                        && !param_names.insert(param.name.text.clone())
                    {
                        self.error(
                            "T004",
                            format!("duplicate parameter '{}'", param.name.text),
                            param.name.span,
                        );
                    }
                    let ty = self.resolve_type(&param.ty);
                    if !self.is_type_transferable(&ty) {
                        self.error(
                            "T011",
                            format!("{ty} is not transferable in service message parameters"),
                            param.ty.span,
                        );
                    }
                    if let Some(nodes) = self.message_nodes(&ty) {
                        total_nodes += nodes;
                        if total_nodes > 64 {
                            self.error(
                                "T016",
                                "service message parameter expansion exceeds 64 total nodes",
                                param.ty.span,
                            );
                        }
                    }
                    named_params.push((param.name.text.clone(), ty.clone()));
                    param_types.push(ty);
                }

                let reply = msg.reply_type.as_ref().map(|ty_expr| {
                    let ty = self.resolve_type(ty_expr);
                    if !self.is_type_transferable(&ty) {
                        self.error(
                            "T011",
                            format!("{ty} is not transferable as a service message reply"),
                            ty_expr.span,
                        );
                    } else if let Type::Struct(ref name) = ty {
                        if !self.expandable_struct(name) {
                            self.error(
                                "T011",
                                "struct reply expansion exceeds 64 total nodes",
                                ty_expr.span,
                            );
                        }
                    } else if let Type::Enum(ref name) = ty
                        && !self.expandable_enum(name)
                    {
                        self.error(
                            "T011",
                            "enum reply expansion exceeds 64 total nodes",
                            ty_expr.span,
                        );
                    }
                    ty
                });

                let sym = self.symbols.len();
                self.symbols.push(Symbol {
                    source: self.source_id(),
                    name: msg.name.text.clone(),
                    kind: SymbolKind::Handler,
                    ty: Type::Message {
                        parameters: named_params,
                        reply: reply.clone().map(Box::new),
                        kind: msg.kind,
                        is_pub: true,
                    },
                    span: msg.name.span,
                    scope: decl.span,
                });
                msg_symbols.insert(msg.name.text.clone(), sym);
                messages.push(MessageSignature {
                    name: msg.name.text.clone(),
                    kind: msg.kind,
                    parameters: param_types,
                    reply,
                    span: msg.name.span,
                });
            }

            if !local {
                self.diagnostics.truncate(diag_checkpoint);
            }
            if !decl.name.text.is_empty() {
                self.service_messages
                    .insert(decl.name.text.clone(), msg_symbols);
                self.service_contracts.insert(
                    decl.name.text.clone(),
                    ServiceContract {
                        name: decl.name.text.clone(),
                        span: decl.name.span,
                        messages,
                    },
                );
            }
        }
    }

    fn is_type_transferable(&self, ty: &Type) -> bool {
        if !is_cross_actor_transferable(ty) {
            return false;
        }
        match ty {
            Type::Struct(name) => self
                .structs
                .get(name)
                .is_none_or(|(_, fields)| fields.iter().all(|(_, f)| self.is_type_transferable(f))),
            Type::Enum(name) => self.enums.get(name).is_none_or(|entry| {
                entry.variants.iter().all(|variant| match &variant.fields {
                    crate::EnumVariantFieldsSchema::Unit => true,
                    crate::EnumVariantFieldsSchema::Tuple(ts) => {
                        ts.iter().all(|t| self.is_type_transferable(t))
                    }
                    crate::EnumVariantFieldsSchema::Named(fs) => {
                        fs.iter().all(|(_, t)| self.is_type_transferable(t))
                    }
                })
            }),
            Type::Tuple(items) => items.iter().all(|t| self.is_type_transferable(t)),
            Type::Optional(inner)
            | Type::List(inner)
            | Type::Reply(inner)
            | Type::Submit(inner) => self.is_type_transferable(inner),
            Type::Map(k, v) => self.is_type_transferable(k) && self.is_type_transferable(v),
            _ => true,
        }
    }

    pub(crate) fn register_actor_implements(&mut self, actor: &wings_syntax::ast::Actor) {
        if actor.implements.is_empty() {
            return;
        }
        let mut seen = HashSet::new();
        let mut impls = Vec::with_capacity(actor.implements.len());
        for service_name in &actor.implements {
            if service_name.text.is_empty() {
                continue;
            }
            let Some(&sym) = self
                .service_symbols
                .get(&service_name.text)
                .filter(|_| self.type_name_visible(&service_name.text))
            else {
                let msg = if self.actor_symbols.contains_key(&service_name.text) {
                    format!(
                        "'{}' is an actor, not a service; only services can be implemented with 'impl'",
                        service_name.text
                    )
                } else {
                    format!("unknown service '{}' in 'impl' clause", service_name.text)
                };
                self.error("T002", msg, service_name.span);
                continue;
            };
            self.references.push(Reference {
                source: self.source_id(),
                span: service_name.span,
                symbol: sym,
            });
            if !seen.insert(service_name.text.clone()) {
                self.error(
                    "T004",
                    format!(
                        "actor '{}' implements service '{}' more than once",
                        actor.name.text, service_name.text
                    ),
                    service_name.span,
                );
                continue;
            }
            impls.push(service_name.text.clone());
        }
        if !actor.name.text.is_empty() {
            self.actor_implements.insert(actor.name.text.clone(), impls);
        }
    }

    pub(crate) fn check_actor_service_impls(
        &mut self,
        actor: &wings_syntax::ast::Actor,
        table: &crate::ActorTables,
    ) {
        let Some(impls) = self.actor_implements.get(&actor.name.text).cloned() else {
            return;
        };
        for service_name in impls {
            let Some(contract) = self.service_contracts.get(&service_name).cloned() else {
                continue;
            };
            let impl_span = actor
                .implements
                .iter()
                .find(|name| name.text == service_name)
                .map_or(actor.name.span, |name| name.span);
            for req in &contract.messages {
                let found = actor
                    .handlers
                    .iter()
                    .zip(&table.handlers)
                    .find(|(h, _)| h.name.text == req.name);
                let Some((handler_ast, sig)) = found else {
                    self.error(
                        "T023",
                        format!(
                            "actor '{}' does not implement message '{}' required by service '{}'",
                            actor.name.text, req.name, service_name
                        ),
                        impl_span,
                    );
                    continue;
                };
                let span = handler_ast.name.span;
                if !sig.is_pub {
                    self.error(
                        "T023",
                        format!(
                            "handler '{}' in actor '{}' must be 'pub on' to implement service '{}'",
                            req.name, actor.name.text, service_name
                        ),
                        span,
                    );
                }
                if sig.kind != req.kind {
                    let expected = match req.kind {
                        HandlerKind::Request => "request ('-> ...')",
                        HandlerKind::Message => "one-way",
                        _ => "other",
                    };
                    let actual = match sig.kind {
                        HandlerKind::Request => "request ('-> ...')",
                        HandlerKind::Message => "one-way",
                        HandlerKind::Reply => "on reply",
                        HandlerKind::Down => "on down",
                    };
                    self.error(
                        "T023",
                        format!(
                            "handler '{}' in actor '{}' has mismatched mode for service '{}': expected {expected}, found {actual}",
                            req.name, actor.name.text, service_name
                        ),
                        span,
                    );
                }
                let actual_params: Vec<&Type> = sig.parameters.iter().map(|(_, ty)| ty).collect();
                let expected_params: Vec<&Type> = req.parameters.iter().collect();
                if actual_params != expected_params {
                    let expected_str = req
                        .parameters
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    let actual_str = actual_params
                        .iter()
                        .map(|t| t.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    self.error(
                        "T023",
                        format!(
                            "handler '{}' in actor '{}' has mismatched parameters for service '{}': expected ({expected_str}), found ({actual_str})",
                            req.name, actor.name.text, service_name
                        ),
                        span,
                    );
                }
                if sig.reply != req.reply {
                    let expected_str = req
                        .reply
                        .as_ref()
                        .map_or_else(|| "()".to_string(), ToString::to_string);
                    let actual_str = sig
                        .reply
                        .as_ref()
                        .map_or_else(|| "()".to_string(), ToString::to_string);
                    self.error(
                        "T023",
                        format!(
                            "handler '{}' in actor '{}' has mismatched reply type for service '{}': expected {expected_str}, found {actual_str}",
                            req.name, actor.name.text, service_name
                        ),
                        span,
                    );
                }
                for (_, ty) in &sig.parameters {
                    if !self.is_type_transferable(ty) {
                        self.error(
                            "T023",
                            format!(
                                "handler '{}' in actor '{}' uses non-transferable parameter type '{ty}' for service '{}'",
                                req.name, actor.name.text, service_name
                            ),
                            span,
                        );
                    }
                }
                if let Some(reply_ty) = &sig.reply
                    && !self.is_type_transferable(reply_ty)
                {
                    self.error(
                        "T023",
                        format!(
                            "handler '{}' in actor '{}' uses non-transferable reply type '{reply_ty}' for service '{}'",
                            req.name, actor.name.text, service_name
                        ),
                        span,
                    );
                }
            }
        }
    }
}
