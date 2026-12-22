use wings_syntax::ast::{BytePattern, BytePatternKind, BytePatternLength};

use super::*;

impl Checker {
    pub(super) fn check_byte_pattern(
        &mut self,
        parts: &[BytePattern],
        span: Span,
        scrutinee_ty: &Type,
        body_span: Span,
        seen_bindings: &mut HashSet<String>,
        arm_scope: &mut HashMap<String, usize>,
    ) {
        self.require(&Type::Bytes, scrutinee_ty, span);
        let mut left_int_bindings: HashSet<String> = HashSet::new();
        for part in parts {
            match &part.kind {
                BytePatternKind::Int { binding, .. } => {
                    if let Some(name) = binding {
                        self.bind_pattern_name(
                            name,
                            Type::Int,
                            body_span,
                            seen_bindings,
                            arm_scope,
                        );
                        left_int_bindings.insert(name.text.clone());
                    }
                }
                BytePatternKind::IntLiteral { .. } | BytePatternKind::BytesLiteral(_) => {}
                BytePatternKind::IntConst { width, name } => {
                    if let Some(&sym) = self
                        .const_symbols
                        .get(&name.text)
                        .filter(|_| self.type_name_visible(&name.text))
                    {
                        self.references.push(Reference {
                            source: self.source_id(),
                            span: name.span,
                            symbol: sym,
                        });
                        match self.const_values.get(&name.text) {
                            Some(ConstValue::Int(val)) => {
                                if !width.contains_i64(*val) {
                                    self.error(
                                        "T023",
                                        format!(
                                            "const '{}' value {} is out of range for {}",
                                            name.text,
                                            val,
                                            width.name()
                                        ),
                                        name.span,
                                    );
                                }
                            }
                            _ => {
                                self.error(
                                    "T005",
                                    "byte pattern constant must be an int const",
                                    name.span,
                                );
                            }
                        }
                    } else {
                        self.error(
                            "T006",
                            format!("unknown const '{}' in byte pattern", name.text),
                            name.span,
                        );
                    }
                }
                BytePatternKind::Enum { enum_name, binding } => {
                    if let Some(entry) = self
                        .enums
                        .get(&enum_name.text)
                        .cloned()
                        .filter(|_| self.type_name_visible(&enum_name.text))
                    {
                        self.references.push(Reference {
                            source: self.source_id(),
                            span: enum_name.span,
                            symbol: entry.symbol,
                        });
                        if entry.repr.is_none() {
                            self.error(
                                "T005",
                                format!(
                                    "enum '{}' is not a protocol enum; add a wire representation such as ': u8'",
                                    enum_name.text
                                ),
                                enum_name.span,
                            );
                        }
                        if let Some(name) = binding {
                            self.bind_pattern_name(
                                name,
                                Type::Enum(enum_name.text.clone()),
                                body_span,
                                seen_bindings,
                                arm_scope,
                            );
                        }
                    } else {
                        self.error(
                            "T012",
                            format!("unknown protocol enum '{}'", enum_name.text),
                            enum_name.span,
                        );
                    }
                }
                BytePatternKind::SizedBytes { length, binding } => {
                    match length {
                        BytePatternLength::Const(val, len_span) => {
                            if *val < 0 {
                                self.error(
                                    "T023",
                                    "byte segment length must be non-negative",
                                    *len_span,
                                );
                            }
                        }
                        BytePatternLength::Name(len_name) => {
                            if left_int_bindings.contains(&len_name.text) {
                                if let Some(&sym) = arm_scope.get(&len_name.text) {
                                    self.references.push(Reference {
                                        source: self.source_id(),
                                        span: len_name.span,
                                        symbol: sym,
                                    });
                                }
                            } else if let Some(&sym) = self.const_symbols.get(&len_name.text) {
                                self.references.push(Reference {
                                    source: self.source_id(),
                                    span: len_name.span,
                                    symbol: sym,
                                });
                                match self.const_values.get(&len_name.text) {
                                    Some(ConstValue::Int(val)) if *val >= 0 => {}
                                    Some(ConstValue::Int(_)) => {
                                        self.error(
                                            "T023",
                                            "byte segment length constant must be non-negative",
                                            len_name.span,
                                        );
                                    }
                                    _ => {
                                        self.error(
                                            "T005",
                                            "byte segment length must be a non-negative int constant or an integer bound earlier in the same byte pattern",
                                            len_name.span,
                                        );
                                    }
                                }
                            } else {
                                self.error(
                                    "T005",
                                    "byte segment length must be a non-negative int constant or an integer bound earlier in the same byte pattern",
                                    len_name.span,
                                );
                            }
                        }
                    }
                    if let Some(name) = binding {
                        self.bind_pattern_name(
                            name,
                            Type::Bytes,
                            body_span,
                            seen_bindings,
                            arm_scope,
                        );
                    }
                }
                BytePatternKind::RestBytes { binding } => {
                    if let Some(name) = binding {
                        self.bind_pattern_name(
                            name,
                            Type::Bytes,
                            body_span,
                            seen_bindings,
                            arm_scope,
                        );
                    }
                }
            }
        }
    }
}
