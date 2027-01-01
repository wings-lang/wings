mod enum_decl;

use super::*;

impl Checker {
    pub(super) fn register_top_level_types(
        &mut self,
        program: &wings_syntax::ast::Program,
        file_span: Span,
    ) -> Vec<TypeDeclKind> {
        self.structs.clear();
        self.enums.clear();
        if program.structs.len() + program.enums.len() > 32 {
            let msg = if program.enums.is_empty() {
                "top-level struct count exceeds 32"
            } else {
                "top-level struct/enum schema count exceeds 32"
            };
            self.error("T019", msg, file_span);
        }
        let mut top_order: Vec<(usize, TypeDeclKind)> = Vec::new();
        for (idx, decl) in program.structs.iter().enumerate() {
            top_order.push((decl.span.end, TypeDeclKind::Struct(idx)));
        }
        for (idx, decl) in program.enums.iter().enumerate() {
            top_order.push((decl.span.end, TypeDeclKind::Enum(idx)));
        }
        top_order.sort_by_key(|(end, kind)| {
            let rank = self.source_map.as_ref().map(|sources| {
                let source = match kind {
                    TypeDeclKind::Struct(index) => sources.structs[*index],
                    TypeDeclKind::Enum(index) => sources.enums[*index],
                };
                sources.order[&source]
            });
            (rank, *end)
        });
        module::order_specializations(program, &mut top_order);
        for (_, kind) in &top_order {
            self.set_top_type_source(*kind);
            match *kind {
                TypeDeclKind::Struct(idx) => {
                    let local = self
                        .visibility
                        .as_ref()
                        .is_some_and(|visibility| idx < visibility.local_struct_count);
                    self.set_type_context(local);
                    self.register_struct_decl(&program.structs[idx], file_span);
                }
                TypeDeclKind::Enum(idx) => {
                    let local = self
                        .visibility
                        .as_ref()
                        .is_some_and(|visibility| idx < visibility.local_enum_count);
                    self.set_type_context(local);
                    self.register_enum_decl(&program.enums[idx], file_span);
                }
            }
        }
        top_order.into_iter().map(|(_, kind)| kind).collect()
    }

    pub(super) fn register_actor_types(
        &mut self,
        program: &wings_syntax::ast::Program,
        actor: &wings_syntax::ast::Actor,
        global_structs: &StructMap,
        global_enums: &EnumMap,
    ) -> Vec<TypeDeclKind> {
        self.structs = global_structs.clone();
        self.enums = global_enums.clone();

        let synthetic_state_schemas = usize::from(actor.states.len() >= 2);
        if actor.states.len() > MAX_RECORD_FIELDS {
            self.error(
                "T001",
                format!("an actor can declare at most {MAX_RECORD_FIELDS} state bindings; group extra fields in a struct"),
                actor.name.span,
            );
        }
        if global_structs.len()
            + global_enums.len()
            + actor.structs.len()
            + actor.enums.len()
            + synthetic_state_schemas
            > 32
        {
            self.error(
                "T019",
                "actor struct/enum schema count exceeds 32",
                actor.name.span,
            );
        }
        let mut local_order: Vec<(usize, TypeDeclKind)> = Vec::new();
        for (idx, decl) in actor.structs.iter().enumerate() {
            local_order.push((
                decl.span.start,
                TypeDeclKind::Struct(program.structs.len() + idx),
            ));
        }
        for (idx, decl) in actor.enums.iter().enumerate() {
            local_order.push((
                decl.span.start,
                TypeDeclKind::Enum(program.enums.len() + idx),
            ));
        }
        local_order.sort_by_key(|(start, _)| *start);
        for (_, kind) in &local_order {
            match *kind {
                TypeDeclKind::Struct(idx) => {
                    let local_idx = idx - program.structs.len();
                    self.register_struct_decl(&actor.structs[local_idx], actor.span);
                }
                TypeDeclKind::Enum(idx) => {
                    let local_idx = idx - program.enums.len();
                    self.register_enum_decl(&actor.enums[local_idx], actor.span);
                }
            }
        }
        if !actor.name.text.is_empty() && !self.actor_structs.contains_key(&actor.name.text) {
            self.actor_structs
                .insert(actor.name.text.clone(), self.structs.clone());
            self.actor_enums
                .insert(actor.name.text.clone(), self.enums.clone());
        }
        local_order.into_iter().map(|(_, kind)| kind).collect()
    }

    pub(super) fn check_function_group(
        &mut self,
        functions: &[wings_syntax::ast::Function],
        local_count: usize,
        scope_span: Span,
        base_fn_idx: usize,
        base_edges: &[Vec<usize>],
        source_actor: Option<usize>,
    ) -> (Vec<FunctionSignature>, Vec<Vec<usize>>) {
        let mut fn_entries = Vec::new();
        for (idx, function) in functions.iter().enumerate() {
            self.set_function_source(source_actor, idx);
            self.set_type_context(idx < local_count);
            let diag_checkpoint = self.diagnostics.len();
            if !function.name.text.is_empty() && !is_snake_case(&function.name.text) {
                self.error(
                    "T020",
                    "function names must use snake_case",
                    function.name.span,
                );
            }
            let parameters: Vec<_> = function
                .parameters
                .iter()
                .map(|parameter| {
                    if !parameter.name.text.is_empty() && !is_snake_case(&parameter.name.text) {
                        self.error(
                            "T020",
                            "parameter names must use snake_case",
                            parameter.name.span,
                        );
                    }
                    let ty = self.resolve_type(&parameter.ty);
                    if self.type_contains_service_pid(&ty) {
                        self.error(
                            "T011",
                            format!("{ty} is not supported in function parameters"),
                            parameter.ty.span,
                        );
                    }
                    (parameter.name.text.clone(), ty)
                })
                .collect();
            let result = function
                .result
                .as_ref()
                .map_or(Type::Unit, |ty| self.resolve_type(ty));
            if result.contains_function() {
                self.error(
                    "T002",
                    "functions cannot return function values",
                    function
                        .result
                        .as_ref()
                        .map_or(function.name.span, |ty| ty.span),
                );
            }
            if self.type_contains_service_pid(&result) {
                self.error(
                    "T011",
                    format!("{result} is not supported as a function return type"),
                    function
                        .result
                        .as_ref()
                        .map_or(function.name.span, |ty| ty.span),
                );
            }
            if crate::types::is_builtin_callable(&function.name.text)
                || self.functions.contains_key(&function.name.text)
                || self.structs.contains_key(&function.name.text)
                || self.enums.contains_key(&function.name.text)
                || self.const_symbols.contains_key(&function.name.text)
                || self.pending_type_aliases.contains_key(&function.name.text)
                || self.actor_symbols.contains_key(&function.name.text)
            {
                if idx < local_count {
                    self.error(
                        "T004",
                        format!(
                            "duplicate or reserved function name '{}'",
                            function.name.text
                        ),
                        function.name.span,
                    );
                } else {
                    self.diagnostics.truncate(diag_checkpoint);
                }
                continue;
            }
            let fn_idx = base_fn_idx + fn_entries.len();
            let symbol = self.symbols.len();
            self.symbols.push(Symbol {
                source: self.source_id(),
                name: function.name.text.clone(),
                kind: SymbolKind::Function,
                ty: Type::Function {
                    parameters: parameters.clone(),
                    result: Box::new(result.clone()),
                },
                span: function.name.span,
                scope: scope_span,
            });
            self.functions
                .insert(function.name.text.clone(), (symbol, fn_idx));
            let mut scope = HashMap::new();
            for (parameter, (_, ty)) in function.parameters.iter().zip(&parameters) {
                self.bind(
                    &parameter.name,
                    SymbolKind::Parameter,
                    ty.clone(),
                    function.body.span,
                    &mut scope,
                );
                if let Some(value) = &parameter.default {
                    let actual = self.expression(value, &scope);
                    self.require(&actual, ty, value.span);
                }
            }
            if let Some((name, ty)) = parameters.first()
                && name == "this"
                && crate::builtins::receiver_kind(ty)
                    .and_then(|kind| stdlib::method(kind, &function.name.text))
                    .is_some()
            {
                self.error(
                    "T004",
                    "extension conflicts with a built-in method",
                    function.name.span,
                );
            }
            self.function_scopes.insert(symbol, scope);
            if idx >= local_count {
                self.diagnostics.truncate(diag_checkpoint);
            }
            fn_entries.push((idx < local_count, idx, function, parameters, result));
        }

        let signatures = fn_entries
            .iter()
            .map(|(_, _, _, parameters, result)| FunctionSignature {
                parameters: parameters.clone(),
                result: result.clone(),
            })
            .collect();

        let mut call_edges = Vec::with_capacity(base_edges.len() + fn_entries.len());
        call_edges.extend_from_slice(base_edges);
        call_edges.resize(base_edges.len() + fn_entries.len(), Vec::new());

        for (offset, (is_local, function_index, function, _, result)) in
            fn_entries.iter().enumerate()
        {
            if !*is_local {
                continue;
            }
            self.set_function_source(source_actor, *function_index);
            let symbol = self.functions[&function.name.text].0;
            let mut scope = self.function_scopes[&symbol].clone();
            self.current_call_targets.clear();
            self.current_return_type = Some(result.clone());
            self.loop_labels.clear();
            let mut instance = function
                .name
                .text
                .contains("$g")
                .then(model::InstanceTypes::default);
            if let Some(types) = &mut instance {
                self.swap_types(types);
            }
            let actual = self.block(&function.body, &mut scope);
            self.current_return_type = None;
            self.require(
                &actual,
                result,
                function
                    .body
                    .tail
                    .as_ref()
                    .map_or(function.body.span, |tail| tail.span),
            );
            if let Some(mut types) = instance {
                self.swap_types(&mut types);
                self.instance_types
                    .insert(function.name.text.clone(), types);
            }
            let mut targets = std::mem::take(&mut self.current_call_targets);
            targets.sort_unstable();
            targets.dedup();
            call_edges[base_fn_idx + offset] = targets;
        }

        let function_depths = crate::types::check_static_function_depths(&call_edges);
        for (offset, (is_local, function_index, function, _, _)) in fn_entries.iter().enumerate() {
            if !*is_local {
                continue;
            }
            self.set_function_source(source_actor, *function_index);
            if function_depths[base_fn_idx + offset] > 32 {
                self.error("T017", "function call chain exceeds 32", function.name.span);
            }
        }

        (signatures, call_edges)
    }

    pub(super) fn check_handler_signature(
        &mut self,
        handler: &wings_syntax::ast::Handler,
        parameters: &[(String, Type, Span)],
        reply: Option<&(Type, Span)>,
    ) {
        match handler.kind {
            HandlerKind::Reply if handler.name.text.starts_with("$then") => {}
            HandlerKind::Reply => {
                self.validate_reply_handler(handler.name.span, parameters, reply);
            }
            HandlerKind::Down => {
                self.validate_down_handler(handler.name.span, parameters, reply);
            }
            HandlerKind::Message | HandlerKind::Request => {
                for (_, ty, span) in parameters {
                    if ty.contains_request_id() {
                        self.error(
                            "T011",
                            format!("{ty} is not supported in message parameters"),
                            *span,
                        );
                    }
                    if ty.contains_function() || self.type_contains_service_pid(ty) {
                        self.error(
                            "T011",
                            format!("{ty} is not supported in message parameters"),
                            *span,
                        );
                    }
                }
                let mut total_nodes = 0usize;
                for (_, ty, span) in parameters {
                    if let Some(nodes) = self.message_nodes(ty) {
                        total_nodes += nodes;
                        if total_nodes > 64 {
                            self.error(
                                "T016",
                                "message struct expansion exceeds 64 total nodes",
                                *span,
                            );
                            break;
                        }
                    }
                }
            }
        }

        if let Some((ty, span)) = reply {
            let span = *span;
            if ty.contains_request_id()
                || ty.contains_function()
                || self.type_contains_service_pid(ty)
            {
                self.error(
                    "T011",
                    format!("{ty} is not supported as a message reply"),
                    span,
                );
            } else if let Type::Struct(name) = ty {
                if !self.expandable_struct(name) {
                    self.error(
                        "T011",
                        "struct reply expansion exceeds 64 total nodes",
                        span,
                    );
                }
            } else if let Type::Enum(name) = ty
                && !self.expandable_enum(name)
            {
                self.error("T011", "enum reply expansion exceeds 64 total nodes", span);
            }
        }
    }

    pub(super) fn check_actor_handlers(
        &mut self,
        actor: &wings_syntax::ast::Actor,
        handler_types: Vec<HandlerTriple>,
        state_scope: &HashMap<String, usize>,
        signatures: &mut [HandlerSignature],
    ) {
        self.effects_allowed = true;
        for ((handler, (mut parameters, reply)), signature) in
            actor.handlers.iter().zip(handler_types).zip(signatures)
        {
            if handler.name.text.starts_with("$then") {
                let Some(&symbol) = self.handlers.get(&handler.name.text) else {
                    continue;
                };
                let Type::Message {
                    parameters: inferred,
                    ..
                } = &self.symbols[symbol].ty
                else {
                    continue;
                };
                parameters[1].1 = inferred[1].1.clone();
                signature.parameters[1].1 = inferred[1].1.clone();
                self.validate_reply_handler(handler.name.span, &parameters, None);
            }
            let mut scope = state_scope.clone();
            for (parameter, (_, ty, _)) in handler.parameters.iter().zip(parameters) {
                self.bind(
                    &parameter.name,
                    SymbolKind::Parameter,
                    ty,
                    handler.body.span,
                    &mut scope,
                );
            }
            self.in_one_way_handler = reply.is_none();
            let expected_reply = reply.unwrap_or(Type::Unit);
            self.current_return_type = Some(expected_reply.clone());
            self.loop_labels.clear();
            let actual = self.block(&handler.body, &mut scope);
            self.in_one_way_handler = false;
            self.current_return_type = None;
            let span = handler
                .body
                .tail
                .as_ref()
                .map_or(handler.body.span, |tail| tail.span);
            if !(expected_reply == Type::Unit && matches!(actual, Type::Timer | Type::Monitor))
                && !matches!(actual, Type::ReplyTo(_))
            {
                self.require(&actual, &expected_reply, span);
            }
            self.check_handler_effect_faults(&handler.body);
            self.check_handler_resource_handles(&handler.body);
        }
    }
}
