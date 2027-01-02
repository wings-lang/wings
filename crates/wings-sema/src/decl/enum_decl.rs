use crate::types::builtin_type;
use crate::*;

impl Checker {
    pub(crate) fn register_enum_decl(
        &mut self,
        decl: &wings_syntax::ast::EnumDecl,
        scope_span: Span,
    ) {
        if !decl.name.text.is_empty() && !is_pascal_case(&decl.name.text) {
            self.error("T020", "enum names must use PascalCase", decl.name.span);
        }
        if self.structs.contains_key(&decl.name.text)
            || self.enums.contains_key(&decl.name.text)
            || self.pending_type_aliases.contains_key(&decl.name.text)
            || self.actor_symbols.contains_key(&decl.name.text)
            || builtin_type(&decl.name.text).is_some()
        {
            self.error(
                "T004",
                format!("duplicate or reserved enum name '{}'", decl.name.text),
                decl.name.span,
            );
            return;
        }
        if decl.variants.is_empty() {
            self.error("T019", "enum must declare at least one variant", decl.span);
        } else if decl.variants.len() > 16 {
            self.error("T019", "enum variant count exceeds 16", decl.span);
        }

        let enum_ty = Type::Enum(decl.name.text.clone());
        let sym = self.symbols.len();
        self.symbols.push(Symbol {
            source: self.source_id(),
            name: decl.name.text.clone(),
            kind: SymbolKind::Enum,
            ty: enum_ty.clone(),
            span: decl.name.span,
            scope: scope_span,
        });

        let repr = if let Some(repr_name) = &decl.repr {
            match wings_syntax::ast::ByteIntWidth::from_name(&repr_name.text) {
                Some(width) => Some(width),
                None => {
                    self.error(
                        "T019",
                        "protocol enum representation must be u8, u16be, u16le, u32be, u32le or i64be",
                        repr_name.span,
                    );
                    None
                }
            }
        } else {
            None
        };

        let mut variant_names = HashSet::new();
        let mut variant_values = HashSet::new();
        let mut variants = Vec::with_capacity(decl.variants.len());
        let mut variant_syms = HashMap::new();
        // Track maximum count per distinct payload field type across variants
        // so the merged tagged record layout stays within the record field limit
        // (1 tag field + up to MAX_RECORD_FIELDS - 1 merged payload slots).
        let mut merged_type_counts: Vec<(Type, usize)> = Vec::new();

        for variant in &decl.variants {
            if !variant.name.text.is_empty() && !is_pascal_case(&variant.name.text) {
                self.error(
                    "T020",
                    "enum variant names must use PascalCase",
                    variant.name.span,
                );
            }
            if !variant_names.insert(variant.name.text.clone()) {
                self.error("T004", "duplicate enum variant", variant.name.span);
            }
            let mut variant_type_counts: Vec<(Type, usize)> = Vec::new();
            let fields_schema = match &variant.fields {
                wings_syntax::ast::EnumVariantFields::Unit => EnumVariantFieldsSchema::Unit,
                wings_syntax::ast::EnumVariantFields::Tuple(types) => {
                    if types.len() >= MAX_RECORD_FIELDS {
                        self.error(
                            "T019",
                            format!("enum variant field count exceeds {}", MAX_RECORD_FIELDS - 1),
                            variant.span,
                        );
                    }
                    let mut resolved = Vec::with_capacity(types.len());
                    for ty_expr in types {
                        let ty = self.resolve_type(ty_expr);
                        if ty.contains_request_id() {
                            self.error(
                                "T019",
                                "request capabilities (req) cannot be stored in enum variants",
                                ty_expr.span,
                            );
                        }
                        if ty.contains_function() {
                            self.error(
                                "T019",
                                "function values cannot be stored in enum variants",
                                ty_expr.span,
                            );
                        }
                        if self.type_contains_service_pid(&ty) {
                            self.error(
                                "T019",
                                "service pids cannot be stored in enum variants",
                                ty_expr.span,
                            );
                        }
                        if let Some((_, c)) = variant_type_counts.iter_mut().find(|(t, _)| *t == ty)
                        {
                            *c += 1;
                        } else {
                            variant_type_counts.push((ty.clone(), 1));
                        }
                        resolved.push(ty);
                    }
                    EnumVariantFieldsSchema::Tuple(resolved)
                }
                wings_syntax::ast::EnumVariantFields::Named(params) => {
                    if params.len() >= MAX_RECORD_FIELDS {
                        self.error(
                            "T019",
                            format!("enum variant field count exceeds {}", MAX_RECORD_FIELDS - 1),
                            variant.span,
                        );
                    }
                    let mut field_names = HashSet::new();
                    let mut resolved = Vec::with_capacity(params.len());
                    for field in params {
                        if !field.name.text.is_empty() && !is_snake_case(&field.name.text) {
                            self.error(
                                "T020",
                                "enum variant field names must use snake_case",
                                field.name.span,
                            );
                        }
                        if !field_names.insert(field.name.text.clone()) {
                            self.error("T004", "duplicate enum variant field", field.name.span);
                        }
                        let ty = self.resolve_type(&field.ty);
                        if ty.contains_request_id() {
                            self.error(
                                "T019",
                                "request capabilities (req) cannot be stored in enum variants",
                                field.ty.span,
                            );
                        }
                        if ty.contains_function() {
                            self.error(
                                "T019",
                                "function values cannot be stored in enum variants",
                                field.ty.span,
                            );
                        }
                        if self.type_contains_service_pid(&ty) {
                            self.error(
                                "T019",
                                "service pids cannot be stored in enum variants",
                                field.ty.span,
                            );
                        }
                        if let Some((_, c)) = variant_type_counts.iter_mut().find(|(t, _)| *t == ty)
                        {
                            *c += 1;
                        } else {
                            variant_type_counts.push((ty.clone(), 1));
                        }
                        resolved.push((field.name.text.clone(), ty));
                    }
                    EnumVariantFieldsSchema::Named(resolved)
                }
            };

            for (ty, count) in variant_type_counts {
                if let Some((_, max_c)) = merged_type_counts.iter_mut().find(|(t, _)| *t == ty) {
                    *max_c = (*max_c).max(count);
                } else {
                    merged_type_counts.push((ty, count));
                }
            }

            let variant_value = if let Some(width) = repr {
                if !matches!(variant.fields, wings_syntax::ast::EnumVariantFields::Unit) {
                    self.error(
                        "T019",
                        "protocol enum variants cannot carry payload fields",
                        variant.span,
                    );
                }
                match variant.value {
                    Some((val, val_span)) => {
                        if !width.contains_i64(val) {
                            self.error(
                                "T023",
                                format!(
                                    "protocol enum variant value {val} is out of range for {}",
                                    width.name()
                                ),
                                val_span,
                            );
                        } else if !variant_values.insert(val) {
                            self.error(
                                "T004",
                                format!("duplicate protocol enum variant value {val}"),
                                val_span,
                            );
                        }
                        Some(val)
                    }
                    None => {
                        self.error(
                            "T019",
                            "protocol enum variants must specify an explicit integer value",
                            variant.span,
                        );
                        None
                    }
                }
            } else {
                if let Some((_, val_span)) = variant.value {
                    self.error(
                        "T019",
                        "explicit enum variant values require a representation such as 'enum Name: u8'",
                        val_span,
                    );
                }
                None
            };

            let vsym = self.symbols.len();
            self.symbols.push(Symbol {
                source: self.source_id(),
                name: format!("{}::{}", decl.name.text, variant.name.text),
                kind: SymbolKind::EnumVariant,
                ty: enum_ty.clone(),
                span: variant.name.span,
                scope: scope_span,
            });
            variant_syms.insert(variant.name.text.clone(), vsym);
            variants.push(EnumVariantSchema {
                name: variant.name.text.clone(),
                fields: fields_schema,
                value: variant_value,
            });
        }

        let total_payload_slots: usize = merged_type_counts.iter().map(|(_, c)| *c).sum();
        if total_payload_slots >= MAX_RECORD_FIELDS {
            self.error(
                "T019",
                format!(
                    "enum merged payload slots exceed {} ({} fields total including discriminant tag)",
                    MAX_RECORD_FIELDS - 1,
                    MAX_RECORD_FIELDS
                ),
                decl.span,
            );
        }

        self.enums.insert(
            decl.name.text.clone(),
            EnumEntry {
                symbol: sym,
                repr,
                variant_symbols: variant_syms,
                variants,
            },
        );
    }
}
