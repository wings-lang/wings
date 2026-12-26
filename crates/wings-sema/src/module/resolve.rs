use std::collections::HashMap;

use wings_syntax::ast::*;

use super::{Binding, ExportKind};

pub(super) fn resolve_program(program: &mut Program, bindings: &HashMap<String, Binding>) {
    if bindings
        .iter()
        .all(|(name, binding)| *name == binding.internal)
    {
        return;
    }
    let mut resolver = Resolver {
        bindings,
        locals: Vec::new(),
    };
    for decl in &mut program.consts {
        resolver.name(&mut decl.name);
        resolver.optional_type(&mut decl.ty);
        resolver.expr(&mut decl.value);
    }
    for decl in &mut program.type_aliases {
        resolver.name(&mut decl.name);
        resolver.ty(&mut decl.target);
    }
    for decl in &mut program.structs {
        resolver.name(&mut decl.name);
        resolver.parameters(&mut decl.fields);
    }
    for decl in &mut program.enums {
        resolver.name(&mut decl.name);
        resolver.variants(decl);
    }
    for decl in &mut program.services {
        resolver.name(&mut decl.name);
        for msg in &mut decl.messages {
            resolver.parameters(&mut msg.parameters);
            resolver.optional_type(&mut msg.reply_type);
        }
    }
    for function in &mut program.functions {
        resolver.name(&mut function.name);
        resolver.function(function);
    }
    for actor in &mut program.actors {
        resolver.name(&mut actor.name);
        resolver.parameters(&mut actor.parameters);
        for service in &mut actor.implements {
            resolver.name(service);
        }
        for decl in &mut actor.structs {
            resolver.parameters(&mut decl.fields);
        }
        for decl in &mut actor.enums {
            resolver.variants(decl);
        }
        for function in &mut actor.functions {
            resolver.function(function);
        }
        resolver.bind(&actor.parameters);
        for state in &mut actor.states {
            resolver.optional_type(&mut state.ty);
            resolver.expr(&mut state.default);
            resolver.locals.push(state.name.text.clone());
        }
        resolver.locals.clear();
        resolver
            .locals
            .extend(actor.states.iter().map(|state| state.name.text.clone()));
        for handler in &mut actor.handlers {
            resolver.parameters(&mut handler.parameters);
            resolver.optional_type(&mut handler.reply_type);
            resolver.bind(&handler.parameters);
            resolver.block(&mut handler.body);
            resolver.locals.truncate(actor.states.len());
        }
        resolver.locals.clear();
    }
    for supervisor in &mut program.supervisors {
        resolver.name(&mut supervisor.name);
        resolver.parameters(&mut supervisor.parameters);
        for (_, expr) in supervisor
            .max_restarts
            .iter_mut()
            .chain(&mut supervisor.within)
        {
            resolver.expr(expr);
        }
        resolver.bind(&supervisor.parameters);
        for child in &mut supervisor.children {
            resolver.name(&mut child.actor);
            resolver.arguments(&mut child.arguments);
        }
        if let Some(dyn_child) = &mut supervisor.dynamic {
            resolver.name(&mut dyn_child.actor);
            if let Some((_, expr)) = &mut dyn_child.max_children {
                resolver.expr(expr);
            }
        }
        resolver.locals.clear();
    }
}

struct Resolver<'scope> {
    bindings: &'scope HashMap<String, Binding>,
    locals: Vec<String>,
}

impl Resolver<'_> {
    fn name(&self, name: &mut Name) {
        if let Some(binding) = self.bindings.get(&name.text) {
            name.text.clone_from(&binding.internal);
        }
    }

    fn bind(&mut self, params: &[Parameter]) {
        self.locals
            .extend(params.iter().map(|param| param.name.text.clone()));
    }

    fn parameters(&self, params: &mut [Parameter]) {
        for param in params {
            self.ty(&mut param.ty);
        }
    }

    fn function(&mut self, function: &mut Function) {
        self.parameters(&mut function.parameters);
        self.optional_type(&mut function.result);
        self.bind(&function.parameters);
        self.block(&mut function.body);
        self.locals.clear();
    }

    fn variants(&self, decl: &mut EnumDecl) {
        for variant in &mut decl.variants {
            match &mut variant.fields {
                EnumVariantFields::Unit => {}
                EnumVariantFields::Tuple(types) => {
                    for ty in types {
                        self.ty(ty);
                    }
                }
                EnumVariantFields::Named(fields) => self.parameters(fields),
            }
        }
    }

    fn optional_type(&self, ty: &mut Option<TypeExpr>) {
        if let Some(ty) = ty {
            self.ty(ty);
        }
    }

    fn ty(&self, ty: &mut TypeExpr) {
        match &mut ty.kind {
            TypeKind::Named(name) | TypeKind::ActorPid(name) => self.name(name),
            TypeKind::Tuple(items) => items.iter_mut().for_each(|item| self.ty(item)),
            TypeKind::List(inner)
            | TypeKind::Reply(inner)
            | TypeKind::ReplyTo(inner)
            | TypeKind::Submit(inner)
            | TypeKind::Optional(inner) => self.ty(inner),
            TypeKind::Map(key, value) => {
                self.ty(key);
                self.ty(value);
            }
            TypeKind::Function { parameters, result } => {
                parameters
                    .iter_mut()
                    .for_each(|parameter| self.ty(parameter));
                self.ty(result);
            }
            TypeKind::Unit | TypeKind::Error => {}
        }
    }

    fn pattern(&mut self, pattern: &mut MatchPattern) {
        match pattern {
            MatchPattern::Binding(name) => self.locals.push(name.text.clone()),
            MatchPattern::Const(name) => self.name(name),
            MatchPattern::Bytes(parts, _) => {
                let mut bound_in_pattern = Vec::new();
                for part in parts {
                    match &mut part.kind {
                        wings_syntax::ast::BytePatternKind::IntConst { name, .. } => {
                            self.name(name);
                        }
                        wings_syntax::ast::BytePatternKind::Enum { enum_name, .. } => {
                            self.name(enum_name);
                        }
                        wings_syntax::ast::BytePatternKind::SizedBytes {
                            length: wings_syntax::ast::BytePatternLength::Name(len_name),
                            ..
                        } if !bound_in_pattern.iter().any(|b| b == &len_name.text) => {
                            self.name(len_name);
                        }
                        _ => {}
                    }
                    if let Some(name) = part.binding() {
                        bound_in_pattern.push(name.text.clone());
                        self.locals.push(name.text.clone());
                    }
                }
            }
            MatchPattern::ConsList { head, tail, .. } => {
                self.pattern(head);
                self.pattern(tail);
            }
            MatchPattern::Tuple { elements, .. } => {
                for item in elements {
                    self.pattern(item);
                }
            }
            MatchPattern::Struct { name, fields, .. } => {
                self.name(name);
                for (_, item) in fields {
                    self.pattern(item);
                }
            }
            MatchPattern::IntRange { start, end, .. } => {
                if let Some(wings_syntax::ast::IntPatternBound::Const(name)) = start {
                    self.name(name);
                }
                if let Some(wings_syntax::ast::IntPatternBound::Const(name)) = end {
                    self.name(name);
                }
            }
            MatchPattern::Or { patterns, .. } => {
                for item in patterns {
                    self.pattern(item);
                }
            }
            MatchPattern::EnumVariant {
                enum_name, args, ..
            } => {
                self.name(enum_name);
                match args {
                    EnumPatternArgs::Unit => {}
                    EnumPatternArgs::Tuple(items) => {
                        for item in items {
                            self.pattern(item);
                        }
                    }
                    EnumPatternArgs::Named(fields) => {
                        for (_, item) in fields {
                            self.pattern(item);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn block(&mut self, block: &mut Block) {
        let outer = self.locals.len();
        for statement in &mut block.statements {
            match statement {
                Statement::Let {
                    name, ty, value, ..
                } => {
                    self.optional_type(ty);
                    self.expr(value);
                    self.locals.push(name.text.clone());
                }
                Statement::LetElse {
                    pattern,
                    value,
                    guards,
                    else_branch,
                    ..
                } => {
                    self.expr(value);
                    self.block(else_branch);
                    self.pattern(pattern);
                    for (guard_pat, guard_expr) in guards {
                        self.expr(guard_expr);
                        if let Some(guard_pat) = guard_pat {
                            self.pattern(guard_pat);
                        }
                    }
                }
                Statement::Assign { value, .. } | Statement::Expr(value) => self.expr(value),
                Statement::MapAssign { key, value, .. } => {
                    self.expr(key);
                    self.expr(value);
                }
                Statement::While {
                    condition, body, ..
                } => {
                    self.expr(condition);
                    self.block(body);
                }
                Statement::ForRange {
                    binding,
                    start,
                    end,
                    body,
                    ..
                } => {
                    self.expr(start);
                    self.expr(end);
                    self.loop_body(body, &[binding]);
                }
                Statement::ForList {
                    binding,
                    list,
                    body,
                    ..
                } => {
                    self.expr(list);
                    self.loop_body(body, &[binding]);
                }
                Statement::ForMap {
                    key,
                    value,
                    map,
                    body,
                    ..
                } => {
                    self.expr(map);
                    self.loop_body(body, &[key, value]);
                }
            }
        }
        if let Some(tail) = &mut block.tail {
            self.expr(tail);
        }
        self.locals.truncate(outer);
    }

    fn loop_body(&mut self, block: &mut Block, names: &[&Name]) {
        let outer = self.locals.len();
        self.locals
            .extend(names.iter().map(|name| name.text.clone()));
        self.block(block);
        self.locals.truncate(outer);
    }

    fn arguments(&mut self, arguments: &mut [Expr]) {
        for argument in arguments {
            self.expr(argument);
        }
    }

    fn expr(&mut self, expr: &mut Expr) {
        match &mut expr.kind {
            ExprKind::Closure { parameters, body } => {
                let outer = self.locals.len();
                self.locals
                    .extend(parameters.iter().map(|param| param.text.clone()));
                self.expr(body);
                self.locals.truncate(outer);
            }
            ExprKind::FunctionValue { .. } => {}
            ExprKind::Name(name) => {
                if let Some(binding) = self.bindings.get(&name.text)
                    && matches!(binding.id.kind, ExportKind::Const(_))
                    && !self.locals.contains(&name.text)
                {
                    name.text.clone_from(&binding.internal);
                }
            }
            ExprKind::InterpolatedString(parts) => {
                for part in parts {
                    if let InterpolatedPart::Expr(inner) = part {
                        self.expr(inner);
                    }
                }
            }
            ExprKind::Spawn {
                actor: name,
                arguments,
            }
            | ExprKind::Call {
                callee: name,
                arguments,
            }
            | ExprKind::StaticCall {
                namespace: name,
                arguments,
                ..
            } => {
                self.name(name);
                self.arguments(arguments);
            }
            ExprKind::List { elements, tail } => {
                self.arguments(elements);
                if let Some(tail) = tail {
                    self.expr(tail);
                }
            }
            ExprKind::ListComprehension {
                binding,
                list,
                conditions,
                body,
            } => {
                self.expr(list);
                let outer = self.locals.len();
                self.locals.push(binding.text.clone());
                for (pattern, guard) in conditions {
                    self.expr(guard);
                    if let Some(pattern) = pattern {
                        self.pattern(pattern);
                    }
                }
                self.expr(body);
                self.locals.truncate(outer);
            }
            ExprKind::Map(entries) => {
                for (key, value) in entries {
                    self.expr(key);
                    self.expr(value);
                }
            }
            ExprKind::StructInit { name, fields, base } => {
                self.name(name);
                if let Some(base) = base {
                    self.expr(base);
                }
                for (_, value) in fields {
                    self.expr(value);
                }
            }
            ExprKind::NamedStaticCall {
                namespace,
                method,
                fields,
            } => {
                self.name(namespace);
                let is_pack = method.text == "$pack";
                for (field_name, value) in fields {
                    if is_pack
                        && field_name.text != "bytes"
                        && wings_syntax::ast::ByteIntWidth::from_name(&field_name.text).is_none()
                    {
                        self.name(field_name);
                    }
                    self.expr(value);
                }
            }
            ExprKind::Path { namespace, .. } => self.name(namespace),
            ExprKind::Slice {
                receiver,
                start,
                end,
            } => {
                self.expr(receiver);
                if let Some(start) = start {
                    self.expr(start);
                }
                if let Some(end) = end {
                    self.expr(end);
                }
            }
            ExprKind::MethodCall {
                receiver: target,
                arguments,
                ..
            }
            | ExprKind::Send {
                target, arguments, ..
            } => {
                self.expr(target);
                self.arguments(arguments);
            }
            ExprKind::SendAfter {
                target,
                arguments,
                delay,
                ..
            } => {
                self.expr(target);
                self.expr(delay);
                self.arguments(arguments);
            }
            ExprKind::Ask {
                target,
                arguments,
                timeout,
                then_args,
                ..
            } => {
                self.expr(target);
                self.arguments(arguments);
                self.expr(timeout);
                self.arguments(then_args);
            }
            ExprKind::HostcallAsync {
                native,
                capability,
                payload,
                timeout,
                then_args,
                ..
            } => {
                self.expr(capability);
                match &mut payload.kind {
                    ExprKind::StaticCall { arguments, .. } if *native => self.arguments(arguments),
                    _ => self.expr(payload),
                }
                self.expr(timeout);
                self.arguments(then_args);
            }
            ExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.expr(condition);
                self.block(then_branch);
                if let Some(block) = else_branch {
                    self.block(block);
                }
            }
            ExprKind::IfLet {
                pattern,
                value,
                guards,
                then_branch,
                else_branch,
            } => {
                self.expr(value);
                let outer = self.locals.len();
                self.pattern(pattern);
                for (pattern, guard) in guards {
                    self.expr(guard);
                    if let Some(pattern) = pattern {
                        self.pattern(pattern);
                    }
                }
                self.block(then_branch);
                self.locals.truncate(outer);
                if let Some(block) = else_branch {
                    self.block(block);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.expr(scrutinee);
                for arm in arms {
                    let outer = self.locals.len();
                    self.pattern(&mut arm.pattern);
                    if let Some(guard) = &mut arm.guard {
                        self.expr(guard);
                    }
                    self.block(&mut arm.body);
                    self.locals.truncate(outer);
                }
            }
            ExprKind::Binary { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            ExprKind::Field { value, .. }
            | ExprKind::Monitor { target: value, .. }
            | ExprKind::Not(value)
            | ExprKind::Argument { value, .. }
            | ExprKind::Negate(value)
            | ExprKind::Propagate(value)
            | ExprKind::Return(Some(value)) => self.expr(value),
            ExprKind::Integer(_)
            | ExprKind::Duration(_)
            | ExprKind::Size(_)
            | ExprKind::Float(_)
            | ExprKind::String(_)
            | ExprKind::Bytes(_)
            | ExprKind::Boolean(_)
            | ExprKind::Unit
            | ExprKind::Null
            | ExprKind::SelfPid
            | ExprKind::Return(None)
            | ExprKind::Break(_)
            | ExprKind::Continue(_)
            | ExprKind::Error => {}
        }
    }
}
