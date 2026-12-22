use std::collections::{HashMap, HashSet};

use wings_source::Span;
use wings_syntax::ast::{BinaryOperator, ConstDecl, Expr, ExprKind, Program};

use crate::types::builtin_type;
use crate::{Checker, ConstValue, Reference, Symbol, SymbolKind, Type, is_pascal_case};

impl Checker {
    pub(super) fn register_type_alias_decls(&mut self, program: &Program, file_span: Span) {
        let mut seen = HashSet::new();
        for (idx, decl) in program.type_aliases.iter().enumerate() {
            self.set_type_alias_source(idx);
            if !decl.name.text.is_empty() && !is_pascal_case(&decl.name.text) {
                self.error(
                    "T020",
                    "type alias names must use PascalCase",
                    decl.name.span,
                );
            }
            if decl.name.text.is_empty() {
                continue;
            }
            if !seen.insert(decl.name.text.clone())
                || self.actor_symbols.contains_key(&decl.name.text)
                || builtin_type(&decl.name.text).is_some()
            {
                self.error(
                    "T004",
                    format!("duplicate or reserved type alias name '{}'", decl.name.text),
                    decl.name.span,
                );
                continue;
            }
            let sym = self.symbols.len();
            self.symbols.push(Symbol {
                source: self.source_id(),
                name: decl.name.text.clone(),
                kind: SymbolKind::TypeAlias,
                ty: Type::Unknown,
                span: decl.name.span,
                scope: file_span,
            });
            self.pending_type_aliases
                .insert(decl.name.text.clone(), (idx, sym, decl.clone()));
        }
    }

    pub(super) fn resolve_all_type_aliases(&mut self, program: &Program) {
        let names: Vec<String> = program
            .type_aliases
            .iter()
            .map(|decl| decl.name.text.clone())
            .collect();
        for name in names {
            if !name.is_empty() && !self.type_aliases.contains_key(&name) {
                let _ = self.resolve_type_alias_by_name(&name, 0);
            }
        }
    }

    pub(super) fn resolve_type_alias_by_name(
        &mut self,
        name: &str,
        depth: usize,
    ) -> Option<(usize, Type)> {
        if let Some((sym, ty)) = self.type_aliases.get(name) {
            return Some((*sym, ty.clone()));
        }
        let (idx, sym, decl) = self.pending_type_aliases.get(name).cloned()?;
        if !self.resolving_type_aliases.insert(name.to_owned()) {
            self.error(
                "T002",
                format!("cyclic type alias '{name}'"),
                decl.name.span,
            );
            self.type_aliases
                .insert(name.to_owned(), (sym, Type::Unknown));
            return Some((sym, Type::Unknown));
        }
        let prev_source = self.current_source;
        let prev_enforce = self.enforce_type_names;
        self.set_type_alias_source(idx);
        let local = self
            .visibility
            .as_ref()
            .is_some_and(|v| idx < v.local_type_alias_count);
        self.set_type_context(local);
        let resolved = self.resolve_type_at(&decl.target, depth + 1);
        let decl_source = self.source_id();
        let resolved = if decl.is_opaque {
            match resolved {
                Type::Int => {
                    self.opaque_types
                        .insert(name.to_owned(), (sym, decl_source, crate::OpaqueRepr::Int));
                    Type::Opaque(name.to_owned(), crate::OpaqueRepr::Int)
                }
                Type::String => {
                    self.opaque_types.insert(
                        name.to_owned(),
                        (sym, decl_source, crate::OpaqueRepr::String),
                    );
                    Type::Opaque(name.to_owned(), crate::OpaqueRepr::String)
                }
                Type::Unknown => Type::Unknown,
                other => {
                    self.error(
                        "T002",
                        format!("opaque type '{name}' only supports 'int' or 'str', found {other}"),
                        decl.target.span,
                    );
                    Type::Unknown
                }
            }
        } else {
            resolved
        };
        self.current_source = prev_source;
        self.enforce_type_names = prev_enforce;
        self.resolving_type_aliases.remove(name);
        self.symbols[sym].ty = resolved.clone();
        self.type_aliases
            .insert(name.to_owned(), (sym, resolved.clone()));
        Some((sym, resolved))
    }

    pub(super) fn register_consts(&mut self, program: &Program, file_span: Span) {
        let mut decl_map: HashMap<String, (usize, usize, ConstDecl)> = HashMap::new();
        for (idx, decl) in program.consts.iter().enumerate() {
            self.set_const_source(idx);
            if decl.name.text.is_empty() || decl.name.text == "_" {
                self.error("T004", "invalid const name", decl.name.span);
                continue;
            }
            if decl_map.contains_key(&decl.name.text)
                || self.structs.contains_key(&decl.name.text)
                || self.enums.contains_key(&decl.name.text)
                || self.type_aliases.contains_key(&decl.name.text)
                || self.actor_symbols.contains_key(&decl.name.text)
                || builtin_type(&decl.name.text).is_some()
            {
                self.error(
                    "T004",
                    format!("duplicate or reserved const name '{}'", decl.name.text),
                    decl.name.span,
                );
                continue;
            }
            let sym = self.symbols.len();
            self.symbols.push(Symbol {
                source: self.source_id(),
                name: decl.name.text.clone(),
                kind: SymbolKind::Const,
                ty: Type::Unknown,
                span: decl.name.span,
                scope: file_span,
            });
            self.const_symbols.insert(decl.name.text.clone(), sym);
            decl_map.insert(decl.name.text.clone(), (idx, sym, decl.clone()));
        }

        let mut visiting = HashSet::new();
        for decl in &program.consts {
            if !decl.name.text.is_empty() && !self.const_values.contains_key(&decl.name.text) {
                let _ = self.eval_const_by_name(&decl.name.text, &decl_map, &mut visiting);
            }
        }
    }

    fn eval_const_by_name(
        &mut self,
        name: &str,
        decls: &HashMap<String, (usize, usize, ConstDecl)>,
        visiting: &mut HashSet<String>,
    ) -> Option<ConstValue> {
        if let Some(&val) = self.const_values.get(name) {
            return Some(val);
        }
        let (idx, sym, decl) = decls.get(name)?.clone();
        if !visiting.insert(name.to_owned()) {
            self.error(
                "T023",
                format!("cyclic const declaration '{name}'"),
                decl.name.span,
            );
            return None;
        }
        let prev_source = self.current_source;
        let prev_enforce = self.enforce_type_names;
        self.set_const_source(idx);
        let local = self
            .visibility
            .as_ref()
            .is_some_and(|v| idx < v.local_const_count);
        self.set_type_context(local);

        let declared_ty = decl.ty.as_ref().map(|t| {
            let resolved = self.resolve_type(t);
            if !matches!(
                resolved,
                Type::Int | Type::Float | Type::Bool | Type::Unknown
            ) {
                self.error(
                    "T023",
                    format!("const type must be int, float or bool, found {resolved}"),
                    t.span,
                );
            }
            resolved
        });
        let value = self.eval_const_expr(&decl.value, decls, visiting, 0);
        if let Some(val) = value {
            let val_ty = val.ty();
            if let Some(ref expected) = declared_ty {
                self.require(&val_ty, expected, decl.value.span);
            }
            self.symbols[sym].ty = val_ty;
            self.const_values.insert(name.to_owned(), val);
        } else if let Some(expected) = declared_ty {
            self.symbols[sym].ty = expected;
        }

        self.current_source = prev_source;
        self.enforce_type_names = prev_enforce;
        visiting.remove(name);
        value
    }

    fn eval_const_expr(
        &mut self,
        expr: &Expr,
        decls: &HashMap<String, (usize, usize, ConstDecl)>,
        visiting: &mut HashSet<String>,
        depth: usize,
    ) -> Option<ConstValue> {
        if depth >= 64 {
            self.error(
                "T021",
                "const expression nesting exceeds the 64-level limit",
                expr.span,
            );
            return None;
        }
        match &expr.kind {
            ExprKind::Integer(v) => Some(ConstValue::Int(*v)),
            ExprKind::Float(v) => Some(ConstValue::Float(*v)),
            ExprKind::Boolean(b) => Some(ConstValue::Bool(*b)),
            ExprKind::Name(name) => {
                if !self.type_name_visible(&name.text) {
                    self.error("T006", format!("unknown name '{}'", name.text), name.span);
                    return None;
                }
                if let Some(&sym) = self.const_symbols.get(&name.text) {
                    self.references.push(Reference {
                        source: self.source_id(),
                        span: name.span,
                        symbol: sym,
                    });
                    if visiting.contains(&name.text) {
                        self.error(
                            "T023",
                            format!("cyclic const declaration '{}'", name.text),
                            name.span,
                        );
                        return None;
                    }
                    self.eval_const_by_name(&name.text, decls, visiting)
                } else {
                    self.error(
                        "T023",
                        format!("unknown const '{}' in constant expression", name.text),
                        name.span,
                    );
                    None
                }
            }
            ExprKind::Negate(inner) => {
                match self.eval_const_expr(inner, decls, visiting, depth + 1)? {
                    ConstValue::Int(v) => match v.checked_neg() {
                        Some(neg) => Some(ConstValue::Int(neg)),
                        None => {
                            self.error("T023", "integer overflow in const expression", expr.span);
                            None
                        }
                    },
                    ConstValue::Float(v) => Some(ConstValue::Float(-v)),
                    other => {
                        self.error(
                            "T005",
                            format!("expected int, found {}", other.ty()),
                            inner.span,
                        );
                        None
                    }
                }
            }
            ExprKind::Not(inner) => {
                match self.eval_const_expr(inner, decls, visiting, depth + 1)? {
                    ConstValue::Bool(b) => Some(ConstValue::Bool(!b)),
                    other => {
                        self.error(
                            "T005",
                            format!("expected bool, found {}", other.ty()),
                            inner.span,
                        );
                        None
                    }
                }
            }
            ExprKind::Binary {
                operator,
                left,
                right,
            } => self.eval_const_binary(
                *operator,
                left,
                right,
                expr.span,
                decls,
                visiting,
                depth + 1,
            ),
            ExprKind::Error => None,
            _ => {
                self.error(
                    "T023",
                    "const initializer must be a constant int or bool expression",
                    expr.span,
                );
                None
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_const_binary(
        &mut self,
        operator: BinaryOperator,
        left: &Expr,
        right: &Expr,
        span: Span,
        decls: &HashMap<String, (usize, usize, ConstDecl)>,
        visiting: &mut HashSet<String>,
        depth: usize,
    ) -> Option<ConstValue> {
        let lv = self.eval_const_expr(left, decls, visiting, depth)?;
        if matches!(operator, BinaryOperator::And | BinaryOperator::Or) {
            let ConstValue::Bool(lb) = lv else {
                self.error(
                    "T005",
                    format!("expected bool, found {}", lv.ty()),
                    left.span,
                );
                return None;
            };
            if operator == BinaryOperator::And && !lb {
                return Some(ConstValue::Bool(false));
            }
            if operator == BinaryOperator::Or && lb {
                return Some(ConstValue::Bool(true));
            }
            let rv = self.eval_const_expr(right, decls, visiting, depth)?;
            let ConstValue::Bool(rb) = rv else {
                self.error(
                    "T005",
                    format!("expected bool, found {}", rv.ty()),
                    right.span,
                );
                return None;
            };
            return Some(ConstValue::Bool(rb));
        }
        let rv = self.eval_const_expr(right, decls, visiting, depth)?;
        match operator {
            BinaryOperator::Equal | BinaryOperator::NotEqual => match (lv, rv) {
                (ConstValue::Int(a), ConstValue::Int(b)) => Some(ConstValue::Bool(
                    (a == b) == (operator == BinaryOperator::Equal),
                )),
                (ConstValue::Float(a), ConstValue::Float(b)) => Some(ConstValue::Bool(
                    (a == b) == (operator == BinaryOperator::Equal),
                )),
                (ConstValue::Bool(a), ConstValue::Bool(b)) => Some(ConstValue::Bool(
                    (a == b) == (operator == BinaryOperator::Equal),
                )),
                _ => {
                    self.error(
                        "T005",
                        format!("cannot compare {} with {}", lv.ty(), rv.ty()),
                        span,
                    );
                    None
                }
            },
            BinaryOperator::Add
            | BinaryOperator::Subtract
            | BinaryOperator::Multiply
            | BinaryOperator::Divide
            | BinaryOperator::Remainder
            | BinaryOperator::BitAnd
            | BinaryOperator::BitOr
            | BinaryOperator::BitXor
            | BinaryOperator::Shl
            | BinaryOperator::Shr
            | BinaryOperator::Less
            | BinaryOperator::LessEqual
            | BinaryOperator::Greater
            | BinaryOperator::GreaterEqual => {
                if matches!(lv, ConstValue::Float(_)) || matches!(rv, ConstValue::Float(_)) {
                    return self
                        .eval_const_float_binary(operator, lv, rv, left.span, right.span, span);
                }
                let ConstValue::Int(a) = lv else {
                    self.error(
                        "T005",
                        format!("expected int, found {}", lv.ty()),
                        left.span,
                    );
                    return None;
                };
                let ConstValue::Int(b) = rv else {
                    self.error(
                        "T005",
                        format!("expected int, found {}", rv.ty()),
                        right.span,
                    );
                    return None;
                };
                match operator {
                    BinaryOperator::Add => a.checked_add(b).map(ConstValue::Int).or_else(|| {
                        self.error("T023", "integer overflow in const expression", span);
                        None
                    }),
                    BinaryOperator::Subtract => {
                        a.checked_sub(b).map(ConstValue::Int).or_else(|| {
                            self.error("T023", "integer overflow in const expression", span);
                            None
                        })
                    }
                    BinaryOperator::Multiply => {
                        a.checked_mul(b).map(ConstValue::Int).or_else(|| {
                            self.error("T023", "integer overflow in const expression", span);
                            None
                        })
                    }
                    BinaryOperator::Divide => {
                        if b == 0 {
                            self.error("T023", "division by zero in const expression", span);
                            None
                        } else {
                            a.checked_div(b).map(ConstValue::Int).or_else(|| {
                                self.error("T023", "integer overflow in const expression", span);
                                None
                            })
                        }
                    }
                    BinaryOperator::Remainder => {
                        if b == 0 {
                            self.error("T023", "remainder by zero in const expression", span);
                            None
                        } else {
                            a.checked_rem(b).map(ConstValue::Int).or_else(|| {
                                self.error("T023", "integer overflow in const expression", span);
                                None
                            })
                        }
                    }
                    BinaryOperator::BitAnd => Some(ConstValue::Int(a & b)),
                    BinaryOperator::BitOr => Some(ConstValue::Int(a | b)),
                    BinaryOperator::BitXor => Some(ConstValue::Int(a ^ b)),
                    BinaryOperator::Shl => {
                        if !(0..64).contains(&b) {
                            self.error(
                                "T023",
                                "shift amount in const expression must be in 0..64",
                                span,
                            );
                            None
                        } else {
                            Some(ConstValue::Int(a.wrapping_shl(b as u32)))
                        }
                    }
                    BinaryOperator::Shr => {
                        if !(0..64).contains(&b) {
                            self.error(
                                "T023",
                                "shift amount in const expression must be in 0..64",
                                span,
                            );
                            None
                        } else {
                            Some(ConstValue::Int(a.wrapping_shr(b as u32)))
                        }
                    }
                    BinaryOperator::Less => Some(ConstValue::Bool(a < b)),
                    BinaryOperator::LessEqual => Some(ConstValue::Bool(a <= b)),
                    BinaryOperator::Greater => Some(ConstValue::Bool(a > b)),
                    BinaryOperator::GreaterEqual => Some(ConstValue::Bool(a >= b)),
                    _ => unreachable!(),
                }
            }
            BinaryOperator::Coalesce | BinaryOperator::And | BinaryOperator::Or => {
                self.error("T023", "unsupported operator in const expression", span);
                None
            }
        }
    }

    fn eval_const_float_binary(
        &mut self,
        operator: BinaryOperator,
        lv: ConstValue,
        rv: ConstValue,
        left_span: Span,
        right_span: Span,
        span: Span,
    ) -> Option<ConstValue> {
        let ConstValue::Float(a) = lv else {
            self.error(
                "T005",
                format!("expected float, found {}", lv.ty()),
                left_span,
            );
            return None;
        };
        let ConstValue::Float(b) = rv else {
            self.error(
                "T005",
                format!("expected float, found {}", rv.ty()),
                right_span,
            );
            return None;
        };
        match operator {
            BinaryOperator::Add => Some(ConstValue::Float(a + b)),
            BinaryOperator::Subtract => Some(ConstValue::Float(a - b)),
            BinaryOperator::Multiply => Some(ConstValue::Float(a * b)),
            BinaryOperator::Divide => Some(ConstValue::Float(a / b)),
            BinaryOperator::Less => Some(ConstValue::Bool(a < b)),
            BinaryOperator::LessEqual => Some(ConstValue::Bool(a <= b)),
            BinaryOperator::Greater => Some(ConstValue::Bool(a > b)),
            BinaryOperator::GreaterEqual => Some(ConstValue::Bool(a >= b)),
            BinaryOperator::Equal | BinaryOperator::NotEqual => unreachable!(),
            _ => {
                self.error(
                    "T005",
                    "remainder and bitwise operators require int operands",
                    span,
                );
                None
            }
        }
    }
}
