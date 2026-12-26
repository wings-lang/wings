//! Compile-time actor service contract verification prototype (P0.4).
//!
//! Validates that a target actor satisfies a message-level service contract:
//! handler presence, `pub on` visibility, one-way vs request/reply mode,
//! parameter types, reply type, and cross-actor transferability.

use wings_source::Span;

use crate::{Analysis, Checker, HandlerKind, Reference, SymbolKind, Type, is_pascal_case};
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContractViolation {
    UnknownActor(String),
    MissingMessage {
        actor: String,
        message: String,
    },
    PrivateMessage {
        actor: String,
        message: String,
        span: Span,
    },
    ModeMismatch {
        actor: String,
        message: String,
        expected: HandlerKind,
        actual: HandlerKind,
        span: Span,
    },
    SignatureMismatch {
        actor: String,
        message: String,
        detail: String,
        span: Span,
    },
    NonTransferableType {
        actor: String,
        message: String,
        ty: String,
        span: Span,
    },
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

/// Verifies that `actor_name` in `analysis` implements every message required by `contract`.
pub fn check_actor_contract(
    analysis: &Analysis,
    actor_name: &str,
    contract: &ServiceContract,
) -> Vec<ContractViolation> {
    let Some((actor_idx, actor)) = analysis
        .parsed
        .program
        .actors
        .iter()
        .enumerate()
        .find(|(_, a)| a.name.text == actor_name)
    else {
        return vec![ContractViolation::UnknownActor(actor_name.to_owned())];
    };
    let Some(table) = analysis.actor_tables.get(actor_idx) else {
        return vec![ContractViolation::UnknownActor(actor_name.to_owned())];
    };

    let mut violations = Vec::new();
    for req in &contract.messages {
        let found = actor
            .handlers
            .iter()
            .zip(&table.handlers)
            .find(|(h, _)| h.name.text == req.name);
        let Some((handler_ast, sig)) = found else {
            violations.push(ContractViolation::MissingMessage {
                actor: actor_name.to_owned(),
                message: req.name.clone(),
            });
            continue;
        };
        let span = handler_ast.name.span;
        if !sig.is_pub {
            violations.push(ContractViolation::PrivateMessage {
                actor: actor_name.to_owned(),
                message: req.name.clone(),
                span,
            });
        }
        if sig.kind != req.kind {
            violations.push(ContractViolation::ModeMismatch {
                actor: actor_name.to_owned(),
                message: req.name.clone(),
                expected: req.kind,
                actual: sig.kind,
                span,
            });
        }
        let actual_params: Vec<&Type> = sig.parameters.iter().map(|(_, ty)| ty).collect();
        let expected_params: Vec<&Type> = req.parameters.iter().collect();
        if actual_params != expected_params {
            violations.push(ContractViolation::SignatureMismatch {
                actor: actor_name.to_owned(),
                message: req.name.clone(),
                detail: format!(
                    "parameters mismatch: expected {:?}, got {:?}",
                    req.parameters, actual_params
                ),
                span,
            });
        }
        if sig.reply != req.reply {
            violations.push(ContractViolation::SignatureMismatch {
                actor: actor_name.to_owned(),
                message: req.name.clone(),
                detail: format!(
                    "reply mismatch: expected {:?}, got {:?}",
                    req.reply, sig.reply
                ),
                span,
            });
        }
        for (_, ty) in &sig.parameters {
            if !is_cross_actor_transferable(ty) {
                violations.push(ContractViolation::NonTransferableType {
                    actor: actor_name.to_owned(),
                    message: req.name.clone(),
                    ty: ty.to_string(),
                    span,
                });
            }
        }
        if let Some(reply_ty) = &sig.reply
            && !is_cross_actor_transferable(reply_ty)
        {
            violations.push(ContractViolation::NonTransferableType {
                actor: actor_name.to_owned(),
                message: req.name.clone(),
                ty: reply_ty.to_string(),
                span,
            });
        }
    }
    violations
}

impl Checker {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn user_store_contract() -> ServiceContract {
        ServiceContract {
            name: "UserStore".into(),
            span: Span::default(),
            messages: vec![
                MessageSignature {
                    name: "put".into(),
                    kind: HandlerKind::Request,
                    parameters: vec![Type::String, Type::String],
                    reply: Some(Type::Bool),
                    span: Span::default(),
                },
                MessageSignature {
                    name: "get".into(),
                    kind: HandlerKind::Request,
                    parameters: vec![Type::String],
                    reply: Some(Type::Optional(Box::new(Type::String))),
                    span: Span::default(),
                },
                MessageSignature {
                    name: "notify".into(),
                    kind: HandlerKind::Message,
                    parameters: vec![Type::String],
                    reply: None,
                    span: Span::default(),
                },
            ],
        }
    }

    #[test]
    fn accepts_conforming_stateful_double() {
        let src = r#"
actor MemoryStore {
  state data: map<str, str> = #{}
  pub on put(k: str, v: str) -> bool { data[k] = v; true }
  pub on get(k: str) -> str? { data.get(k) }
  pub on notify(msg: str) {}
}
"#;
        let analysis = crate::analyze(src);
        let violations = check_actor_contract(&analysis, "MemoryStore", &user_store_contract());
        assert!(violations.is_empty(), "{violations:?}");
    }

    #[test]
    fn rejects_missing_private_mode_and_signature_mismatches() {
        let src = r#"
actor BrokenStore {
  on put(k: str, v: str) -> bool { true }
  pub on get(k: int) -> str? { null }
  pub on notify(msg: str) -> bool { true }
}
"#;
        let analysis = crate::analyze(src);
        let contract = user_store_contract();
        let violations = check_actor_contract(&analysis, "BrokenStore", &contract);
        assert!(violations.iter().any(|v| matches!(
            v,
            ContractViolation::PrivateMessage { message, .. } if message == "put"
        )));
        assert!(violations.iter().any(|v| matches!(
            v,
            ContractViolation::SignatureMismatch { message, .. } if message == "get"
        )));
        assert!(violations.iter().any(|v| matches!(
            v,
            ContractViolation::ModeMismatch { message, .. } if message == "notify"
        )));

        let missing_src = r#"
actor IncompleteStore {
  pub on put(k: str, v: str) -> bool { true }
}
"#;
        let missing_analysis = crate::analyze(missing_src);
        let missing = check_actor_contract(&missing_analysis, "IncompleteStore", &contract);
        assert!(missing.iter().any(|v| matches!(
            v,
            ContractViolation::MissingMessage { message, .. } if message == "get"
        )));
    }

    #[test]
    fn rejects_non_transferable_handle_types_in_contract() {
        let src = r#"
actor BadHandleService {
  pub on leak(r: req) {}
}
"#;
        let analysis = crate::analyze(src);
        let contract = ServiceContract {
            name: "Bad".into(),
            span: Span::default(),
            messages: vec![MessageSignature {
                name: "leak".into(),
                kind: HandlerKind::Message,
                parameters: vec![Type::RequestId],
                reply: None,
                span: Span::default(),
            }],
        };
        let violations = check_actor_contract(&analysis, "BadHandleService", &contract);
        assert!(violations.iter().any(|v| matches!(
            v,
            ContractViolation::NonTransferableType { message, .. } if message == "leak"
        )));
    }
}
