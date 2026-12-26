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
                Type::Submit(inner) => {
                    *nodes += 2;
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
                Type::ServicePid(_) => {
                    // Tagged service pid record: (pid: Pid, tag: Int) -> 1 record + 2 fields
                    *nodes += 2;
                }
                _ => {}
            }
            true
        }
        let mut nodes = 0;
        visit(&self.structs, &self.enums, ty, &mut nodes).then_some(nodes)
    }

    pub(super) fn check_cross_actor_struct(&mut self, target_actor: &str, ty: &Type, span: Span) {
        if target_actor == self.current_actor {
            return;
        }
        if let Type::Tuple(items) = ty {
            for item in items {
                self.check_cross_actor_struct(target_actor, item, span);
            }
            return;
        }
        if let Type::Optional(inner)
        | Type::Reply(inner)
        | Type::Submit(inner)
        | Type::List(inner) = ty
        {
            self.check_cross_actor_struct(target_actor, inner, span);
            return;
        }
        if let Type::Map(key, value) = ty {
            self.check_cross_actor_struct(target_actor, key, span);
            self.check_cross_actor_struct(target_actor, value, span);
            return;
        }
        if let Type::Struct(struct_name) = ty {
            let caller_fields = self.structs.get(struct_name).map(|(_, f)| f);
            let target_fields = self
                .actor_structs
                .get(target_actor)
                .and_then(|s| s.get(struct_name))
                .map(|(_, f)| f);
            match (caller_fields, target_fields) {
                (Some(cf), Some(tf)) if cf == tf => {
                    let fields_clone = cf.clone();
                    for (_, field_ty) in &fields_clone {
                        self.check_cross_actor_struct(target_actor, field_ty, span);
                    }
                }
                _ => {
                    self.error(
                        "T019",
                        format!(
                            "cross-actor message struct '{struct_name}' must be declared as a shared top-level struct"
                        ),
                        span,
                    );
                }
            }
        } else if let Type::Enum(enum_name) = ty {
            let caller_variants = self.enums.get(enum_name).map(|e| &e.variants);
            let target_variants = self
                .actor_enums
                .get(target_actor)
                .and_then(|e| e.get(enum_name))
                .map(|e| &e.variants);
            match (caller_variants, target_variants) {
                (Some(cv), Some(tv)) if cv == tv => {
                    let variants_clone = cv.clone();
                    for v in &variants_clone {
                        match &v.fields {
                            EnumVariantFieldsSchema::Unit => {}
                            EnumVariantFieldsSchema::Tuple(ts) => {
                                for t in ts {
                                    self.check_cross_actor_struct(target_actor, t, span);
                                }
                            }
                            EnumVariantFieldsSchema::Named(fs) => {
                                for (_, t) in fs {
                                    self.check_cross_actor_struct(target_actor, t, span);
                                }
                            }
                        }
                    }
                }
                _ => {
                    self.error(
                        "T019",
                        format!(
                            "cross-actor message enum '{enum_name}' must be declared as a shared top-level enum"
                        ),
                        span,
                    );
                }
            }
        }
    }
}
