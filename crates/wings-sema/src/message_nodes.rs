use super::*;

impl Checker {
    pub(super) fn expandable_struct(&self, root: &str) -> bool {
        self.message_nodes(&Type::Struct(root.to_owned()))
            .is_some_and(|nodes| nodes <= 64)
    }

    pub(super) fn expandable_enum(&self, root: &str) -> bool {
        self.message_nodes(&Type::Enum(root.to_owned()))
            .is_some_and(|nodes| nodes <= 64)
    }

    pub(super) fn message_nodes(&self, ty: &Type) -> Option<usize> {
        // Saturate at 65 nodes once the budget is exceeded instead of reporting
        // the type as unresolvable: `None` is reserved for struct/enum types
        // missing from the schema map, so oversized expansions still surface at
        // the call site as T016 rather than being silently skipped.
        pub(super) fn visit(
            structs: &StructMap,
            enums: &EnumMap,
            ty: &Type,
            nodes: &mut usize,
        ) -> bool {
            if *nodes > 64 {
                return true;
            }
            *nodes += 1;
            match ty {
                Type::Tuple(items) => {
                    return items.iter().all(|item| visit(structs, enums, item, nodes));
                }
                Type::Struct(name) => {
                    let Some((_, fields)) = structs.get(name) else {
                        return false;
                    };
                    for (_, field_ty) in fields {
                        if !visit(structs, enums, field_ty, nodes) {
                            return false;
                        }
                    }
                }
                Type::Enum(name) => {
                    let Some(entry) = enums.get(name) else {
                        return false;
                    };
                    // 1 tag node + merged payload slots (same layout as lowering)
                    *nodes += 1;
                    let mut merged: Vec<(Type, usize)> = Vec::new();
                    for variant in &entry.variants {
                        let mut counts: Vec<(Type, usize)> = Vec::new();
                        let field_iter: Vec<&Type> = match &variant.fields {
                            EnumVariantFieldsSchema::Unit => Vec::new(),
                            EnumVariantFieldsSchema::Tuple(ts) => ts.iter().collect(),
                            EnumVariantFieldsSchema::Named(fs) => {
                                fs.iter().map(|(_, t)| t).collect()
                            }
                        };
                        for field_ty in field_iter {
                            if let Some((_, c)) = counts.iter_mut().find(|(t, _)| t == field_ty) {
                                *c += 1;
                            } else {
                                counts.push((field_ty.clone(), 1));
                            }
                        }
                        for (t, c) in counts {
                            if let Some((_, mc)) = merged.iter_mut().find(|(mt, _)| *mt == t) {
                                *mc = (*mc).max(c);
                            } else {
                                merged.push((t, c));
                            }
                        }
                    }
                    for (slot_ty, count) in merged {
                        for _ in 0..count {
                            if !visit(structs, enums, &slot_ty, nodes) {
                                return false;
                            }
                        }
                    }
                }
                Type::ExitReason => {
                    *nodes += 2;
                }
                Type::Reply(inner) => {
                    *nodes += 4;
                    if !visit(structs, enums, inner, nodes) {
                        return false;
                    }
                }
                Type::Optional(inner)
                    if !matches!(inner.as_ref(), Type::Pid | Type::ActorPid(_)) =>
                {
                    // 2-field tagged record: (present: bool, value: T)
                    *nodes += 1;
                    if !visit(structs, enums, inner, nodes) {
                        return false;
                    }
                }
                _ => {}
            }
            true
        }
        let mut nodes = 0;
        visit(&self.structs, &self.enums, ty, &mut nodes).then_some(nodes)
    }
}
