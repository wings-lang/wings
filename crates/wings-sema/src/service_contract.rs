//! Compile-time actor service contract verification prototype (P0.4).
//!
//! Validates that a target actor satisfies a message-level service contract:
//! handler presence, `pub on` visibility, one-way vs request/reply mode,
//! parameter types, reply type, and cross-actor transferability.

use wings_source::Span;

use crate::{Analysis, HandlerKind, Type};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageSignature {
    pub name: String,
    pub kind: HandlerKind,
    pub parameters: Vec<Type>,
    pub reply: Option<Type>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceContract {
    pub name: String,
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

fn is_cross_actor_transferable(ty: &Type) -> bool {
    match ty {
        Type::RequestId | Type::ReplyTo(_) | Type::Function { .. } => false,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn user_store_contract() -> ServiceContract {
        ServiceContract {
            name: "UserStore".into(),
            messages: vec![
                MessageSignature {
                    name: "put".into(),
                    kind: HandlerKind::Request,
                    parameters: vec![Type::String, Type::String],
                    reply: Some(Type::Bool),
                },
                MessageSignature {
                    name: "get".into(),
                    kind: HandlerKind::Request,
                    parameters: vec![Type::String],
                    reply: Some(Type::Optional(Box::new(Type::String))),
                },
                MessageSignature {
                    name: "notify".into(),
                    kind: HandlerKind::Message,
                    parameters: vec![Type::String],
                    reply: None,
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
            messages: vec![MessageSignature {
                name: "leak".into(),
                kind: HandlerKind::Message,
                parameters: vec![Type::RequestId],
                reply: None,
            }],
        };
        let violations = check_actor_contract(&analysis, "BadHandleService", &contract);
        assert!(violations.iter().any(|v| matches!(
            v,
            ContractViolation::NonTransferableType { message, .. } if message == "leak"
        )));
    }
}
