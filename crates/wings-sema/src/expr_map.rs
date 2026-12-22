use std::collections::HashMap;

use wings_source::Span;
use wings_syntax::ast::Expr;

use crate::{Checker, EnumVariantFieldsSchema, Type};

impl Checker {
    pub(super) fn type_contains_map(&self, ty: &Type) -> bool {
        self.type_contains_map_depth(ty, 0)
    }

    fn type_contains_map_depth(&self, ty: &Type, depth: usize) -> bool {
        if depth > 64 {
            return true;
        }
        match ty {
            Type::Map(_, _) | Type::EmptyMap => true,
            Type::Tuple(items) => items
                .iter()
                .any(|item| self.type_contains_map_depth(item, depth + 1)),
            Type::List(inner) | Type::Optional(inner) | Type::Reply(inner) => {
                self.type_contains_map_depth(inner, depth + 1)
            }
            Type::Struct(name) => self.structs.get(name).is_some_and(|(_, fields)| {
                fields
                    .iter()
                    .any(|(_, f)| self.type_contains_map_depth(f, depth + 1))
            }),
            Type::Enum(name) => self.enums.get(name).is_some_and(|entry| {
                entry.variants.iter().any(|v| match &v.fields {
                    EnumVariantFieldsSchema::Unit => false,
                    EnumVariantFieldsSchema::Tuple(ts) => ts
                        .iter()
                        .any(|t| self.type_contains_map_depth(t, depth + 1)),
                    EnumVariantFieldsSchema::Named(fs) => fs
                        .iter()
                        .any(|(_, t)| self.type_contains_map_depth(t, depth + 1)),
                })
            }),
            _ => false,
        }
    }

    pub(super) fn validate_map_key_value(&mut self, key: &Type, value: &Type, span: Span) -> bool {
        let mut ok = true;
        if !matches!(
            key,
            Type::Int
                | Type::String
                | Type::Opaque(_, _)
                | Type::Pid
                | Type::ActorPid(_)
                | Type::Unknown
        ) {
            self.error(
                "T002",
                format!("map key type must be int, str or pid, found {key}"),
                span,
            );
            ok = false;
        }
        if matches!(
            value,
            Type::Optional(_) | Type::Null | Type::Unit | Type::Never
        ) || value.contains_request_id()
        {
            self.error(
                "T002",
                format!("type '{value}' cannot be stored as a map value"),
                span,
            );
            ok = false;
        }
        ok
    }

    pub(super) fn check_map_literal(
        &mut self,
        entries: &[(Expr, Expr)],
        span: Span,
        scope: &HashMap<String, usize>,
    ) -> Type {
        if entries.is_empty() {
            return Type::EmptyMap;
        }
        let mut key_ty: Option<Type> = None;
        let mut val_ty: Option<Type> = None;
        for (k_expr, v_expr) in entries {
            let kt = self.expression(k_expr, scope);
            let vt = self.expression(v_expr, scope);
            key_ty = Some(match key_ty {
                None => kt,
                Some(prev) => self.join_branch_types(&prev, &kt, k_expr.span),
            });
            val_ty = Some(match val_ty {
                None => vt,
                Some(prev) => self.join_branch_types(&prev, &vt, v_expr.span),
            });
        }
        let key_ty = key_ty.unwrap_or(Type::Unknown);
        let val_ty = val_ty.unwrap_or(Type::Unknown);
        if !self.validate_map_key_value(&key_ty, &val_ty, span) {
            return Type::Unknown;
        }
        self.map_types
            .insert((self.source_id(), span), (key_ty.clone(), val_ty.clone()));
        Type::Map(Box::new(key_ty), Box::new(val_ty))
    }
}
