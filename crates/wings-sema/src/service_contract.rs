//! Compile-time actor service contract verification prototype (P0.4).
//!
//! Validates that a target actor satisfies a message-level service contract:
//! handler presence, `pub on` visibility, one-way vs request/reply mode,
//! parameter types, reply type, and cross-actor transferability.

use wings_source::Span;

use crate::{Checker, HandlerKind, Reference, SymbolKind, Type, is_pascal_case};
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageSignature {
    pub name: String,
    pub kind: HandlerKind,
    pub parameters: Vec<Type>,
    pub reply: Option<Type>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceContract {
    pub name: String,
    pub span: Span,
    pub messages: Vec<MessageSignature>,
}

pub fn is_cross_actor_transferable(ty: &Type) -> bool {
    match ty {
        Type::RequestId
        | Type::Timer
        | Type::Monitor
        | Type::ReplyTo(_)
        | Type::Function { .. }
        | Type::ServicePid(_) => false,
        Type::Optional(inner) | Type::List(inner) | Type::Reply(inner) | Type::Submit(inner) => {
            is_cross_actor_transferable(inner)
        }
        Type::Map(k, v) => is_cross_actor_transferable(k) && is_cross_actor_transferable(v),
        Type::Tuple(items) => items.iter().all(is_cross_actor_transferable),
        _ => true,
    }
}

impl Checker {
    pub(crate) fn type_contains_service_pid(&self, ty: &Type) -> bool {
        fn visit(checker: &Checker, ty: &Type, depth: usize) -> bool {
            if depth >= 64 {
                return false;
            }
            match ty {
                Type::ServicePid(_) => true,
                Type::Struct(name) => checker.structs.get(name).is_some_and(|(_, fields)| {
                    fields.iter().any(|(_, f)| visit(checker, f, depth + 1))
                }),
                Type::Enum(name) => checker.enums.get(name).is_some_and(|entry| {
                    entry.variants.iter().any(|variant| match &variant.fields {
                        crate::EnumVariantFieldsSchema::Unit => false,
                        crate::EnumVariantFieldsSchema::Tuple(ts) => {
                            ts.iter().any(|t| visit(checker, t, depth + 1))
                        }
                        crate::EnumVariantFieldsSchema::Named(fs) => {
                            fs.iter().any(|(_, t)| visit(checker, t, depth + 1))
                        }
                    })
                }),
                Type::Tuple(items) => items.iter().any(|t| visit(checker, t, depth + 1)),
                Type::Optional(inner)
                | Type::List(inner)
                | Type::Reply(inner)
                | Type::ReplyTo(inner)
                | Type::Submit(inner) => visit(checker, inner, depth + 1),
                Type::Map(k, v) => visit(checker, k, depth + 1) || visit(checker, v, depth + 1),
                Type::Function { parameters, result } => {
                    parameters.iter().any(|(_, t)| visit(checker, t, depth + 1))
                        || visit(checker, result, depth + 1)
                }
                _ => false,
            }
        }
        visit(self, ty, 0)
    }

    pub(crate) fn check_service_injection(
        &mut self,
        actual: &Type,
        expected: &Type,
        span: Span,
    ) -> bool {
        let (concrete, service, optional_source) = match (actual, expected) {
            (Type::ActorPid(concrete), Type::ServicePid(service)) => (concrete, service, false),
            (Type::ActorPid(concrete), Type::Optional(inner)) => match inner.as_ref() {
                Type::ServicePid(service) => (concrete, service, false),
                _ => return false,
            },
            (Type::Optional(act_inner), Type::Optional(exp_inner)) => {
                match (act_inner.as_ref(), exp_inner.as_ref()) {
                    (Type::ActorPid(concrete), Type::ServicePid(service)) => {
                        (concrete, service, true)
                    }
                    _ => return false,
                }
            }
            _ => return false,
        };
        if self.actor_implements_service(concrete, service) {
            self.service_injections.insert(
                (self.source_id(), span),
                (service.clone(), concrete.clone()),
            );
            if optional_source {
                self.optional_service_injections
                    .insert((self.source_id(), span));
            }
        } else {
            self.error(
                "T005",
                format!("actor '{concrete}' does not implement service '{service}'"),
                span,
            );
        }
        true
    }

    pub(crate) fn register_actor_and_service_symbols(
        &mut self,
        program: &wings_syntax::ast::Program,
        file_span: Span,
    ) {
        let mut actor_names = HashMap::new();
        for (actor_index, actor) in program.actors.iter().enumerate() {
            self.set_actor_source(actor_index);
            if !actor.name.text.is_empty() && !is_pascal_case(&actor.name.text) {
                self.error("T020", "actor names must use PascalCase", actor.name.span);
            }
            let before = self.symbols.len();
            self.bind(
                &actor.name,
                SymbolKind::Actor,
                Type::ActorPid(actor.name.text.clone()),
                file_span,
                &mut actor_names,
            );
            if self.symbols.len() != before {
                self.actor_symbols.insert(actor.name.text.clone(), before);
            }
        }
        for (sup_index, sup) in program.supervisors.iter().enumerate() {
            self.set_supervisor_source(sup_index);
            if !sup.name.text.is_empty() && !is_pascal_case(&sup.name.text) {
                self.error(
                    "T020",
                    "supervisor names must use PascalCase",
                    sup.name.span,
                );
            }
            let before = self.symbols.len();
            self.bind(
                &sup.name,
                SymbolKind::Actor,
                Type::ActorPid(sup.name.text.clone()),
                file_span,
                &mut actor_names,
            );
            if self.symbols.len() != before {
                self.actor_symbols.insert(sup.name.text.clone(), before);
            }
        }
        for (service_index, service) in program.services.iter().enumerate() {
            self.set_service_source(service_index);
            if !service.name.text.is_empty() && !is_pascal_case(&service.name.text) {
                self.error(
                    "T020",
                    "service names must use PascalCase",
                    service.name.span,
                );
            }
            let before = self.symbols.len();
            self.bind(
                &service.name,
                SymbolKind::Service,
                Type::ServicePid(service.name.text.clone()),
                file_span,
                &mut actor_names,
            );
            if self.symbols.len() != before {
                self.service_symbols
                    .insert(service.name.text.clone(), before);
            }
        }
    }

    pub(crate) fn resolve_pid_type(&mut self, actor_name: &wings_syntax::ast::Name) -> Type {
        if actor_name.text.is_empty() {
            Type::Unknown
        } else if let Some(&sym) = self
            .actor_symbols
            .get(&actor_name.text)
            .filter(|_| self.type_name_visible(&actor_name.text))
        {
            self.references.push(Reference {
                source: self.source_id(),
                span: actor_name.span,
                symbol: sym,
            });
            Type::ActorPid(actor_name.text.clone())
        } else if let Some(&sym) = self
            .service_symbols
            .get(&actor_name.text)
            .filter(|_| self.type_name_visible(&actor_name.text))
        {
            self.references.push(Reference {
                source: self.source_id(),
                span: actor_name.span,
                symbol: sym,
            });
            Type::ServicePid(actor_name.text.clone())
        } else {
            let msg = if self.structs.contains_key(&actor_name.text)
                || self.enums.contains_key(&actor_name.text)
                || self.pending_type_aliases.contains_key(&actor_name.text)
            {
                format!(
                    "pid<{}> requires an actor or service, not type '{}'",
                    actor_name.text, actor_name.text
                )
            } else {
                format!(
                    "unknown actor '{}' (or service) in pid<{}>",
                    actor_name.text, actor_name.text
                )
            };
            self.error("T002", msg, actor_name.span);
            Type::Unknown
        }
    }
}
