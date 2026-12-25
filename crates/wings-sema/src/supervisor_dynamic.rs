use std::collections::HashMap;

use wings_source::Span;
use wings_syntax::ast::{DynamicChild, Expr, ExprKind};

use crate::{Checker, ChildRestart, DynamicChildSchema, HandlerKind, Reference, SymbolKind, Type};

const MAX_DYNAMIC_CHILDREN: i64 = 1024;
const DEFAULT_DYNAMIC_CHILDREN: u32 = 64;

impl Checker {
    pub(super) fn check_dynamic_child(
        &mut self,
        dyn_child: &DynamicChild,
        sup_span: Span,
        child_names: &mut HashMap<String, usize>,
        handler_map: &mut HashMap<String, usize>,
    ) -> DynamicChildSchema {
        let restart = match &dyn_child.restart {
            None => ChildRestart::Temporary,
            Some(name) if name.text == "permanent" => ChildRestart::Permanent,
            Some(name) if name.text == "transient" => ChildRestart::Transient,
            Some(name) if name.text == "temporary" => ChildRestart::Temporary,
            Some(name) => {
                self.error(
                    "T022",
                    format!(
                        "unknown child restart policy '{}'; expected 'permanent', 'transient' or 'temporary'",
                        name.text
                    ),
                    name.span,
                );
                ChildRestart::Temporary
            }
        };
        let eval_int = |checker: &mut Checker, expr: &Expr| -> Option<i64> {
            match &expr.kind {
                ExprKind::Integer(value) => Some(*value),
                ExprKind::Name(name) => {
                    if let Some(&sym) = checker
                        .const_symbols
                        .get(&name.text)
                        .filter(|_| checker.type_name_visible(&name.text))
                    {
                        checker.references.push(Reference {
                            source: checker.source_id(),
                            span: name.span,
                            symbol: sym,
                        });
                        if let Some(crate::ConstValue::Int(v)) =
                            checker.const_values.get(&name.text)
                        {
                            return Some(*v);
                        }
                    }
                    None
                }
                _ => None,
            }
        };
        let max_children = match &dyn_child.max_children {
            None => DEFAULT_DYNAMIC_CHILDREN,
            Some((_, expr)) => match eval_int(self, expr) {
                Some(value) if (1..=MAX_DYNAMIC_CHILDREN).contains(&value) => value as u32,
                _ => {
                    self.error(
                        "T022",
                        format!(
                            "supervisor 'max_children' must be an integer literal in 1..={MAX_DYNAMIC_CHILDREN}"
                        ),
                        expr.span,
                    );
                    DEFAULT_DYNAMIC_CHILDREN
                }
            },
        };
        let target_ok = if dyn_child.actor.text.is_empty() {
            false
        } else if let Some(&sym) = self
            .actor_symbols
            .get(&dyn_child.actor.text)
            .filter(|_| self.type_name_visible(&dyn_child.actor.text))
        {
            self.references.push(Reference {
                source: self.source_id(),
                span: dyn_child.actor.span,
                symbol: sym,
            });
            true
        } else {
            self.error(
                "T002",
                format!("unknown actor '{}'", dyn_child.actor.text),
                dyn_child.actor.span,
            );
            false
        };
        let child_params = if target_ok {
            self.actor_init_params
                .get(&dyn_child.actor.text)
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let child_pid_ty = if target_ok {
            Type::ActorPid(dyn_child.actor.text.clone())
        } else {
            Type::Unknown
        };
        let start_reply_ty = if target_ok {
            Type::Optional(Box::new(child_pid_ty.clone()))
        } else {
            Type::Unknown
        };
        for (h_name, params, reply) in [
            ("start_child", child_params, start_reply_ty),
            (
                "stop_child",
                vec![("child".to_owned(), child_pid_ty)],
                Type::Bool,
            ),
            ("child_count", Vec::new(), Type::Int),
        ] {
            let name = wings_syntax::ast::Name {
                text: h_name.to_owned(),
                span: dyn_child.span,
            };
            let before = self.symbols.len();
            self.bind(
                &name,
                SymbolKind::Handler,
                Type::Message {
                    parameters: params,
                    reply: Some(Box::new(reply)),
                    kind: HandlerKind::Request,
                    is_pub: true,
                },
                sup_span,
                child_names,
            );
            if self.symbols.len() != before {
                handler_map.insert(h_name.to_owned(), before);
            }
        }
        DynamicChildSchema {
            actor: dyn_child.actor.text.clone(),
            restart,
            max_children,
        }
    }
}
