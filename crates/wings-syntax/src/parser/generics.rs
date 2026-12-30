use super::*;
use std::collections::{HashMap, HashSet};

type TypeParameter = (Name, Option<Name>);

#[derive(Clone, Default)]
pub struct Generics {
    pub declarations: Vec<(Name, bool, TokenKind)>,
    templates: HashMap<String, Template>,
    pub protocols: HashMap<String, StructDecl>,
    parameters: Vec<TypeParameter>,
    substitutions: HashMap<String, TypeExpr>,
    collecting: bool,
    formal_args: HashMap<Span, Vec<TypeExpr>>,
    pub instances: Vec<(Name, Vec<TypeExpr>, String)>,
    names: HashMap<(String, Vec<String>), String>,
}

#[derive(Clone)]
struct Template {
    tokens: Vec<Token>,
    parameters: Vec<TypeParameter>,
    shape: TemplateShape,
}

#[derive(Clone)]
pub enum TemplateShape {
    Function(Vec<Parameter>, Option<TypeExpr>),
    Enum(Vec<EnumVariant>),
}

fn within_depth(ty: &TypeExpr, depth: usize) -> bool {
    if depth >= 64 {
        return false;
    }
    match &ty.kind {
        TypeKind::List(inner) => depth < 16 && within_depth(inner, depth + 1),
        TypeKind::Optional(inner)
        | TypeKind::Reply(inner)
        | TypeKind::ReplyTo(inner)
        | TypeKind::Submit(inner) => within_depth(inner, depth + 1),
        TypeKind::Map(key, value) => within_depth(key, depth + 1) && within_depth(value, depth + 1),
        TypeKind::Tuple(items) => items.iter().all(|item| within_depth(item, depth + 1)),
        TypeKind::Function { parameters, result } => {
            parameters.iter().all(|item| within_depth(item, depth + 1))
                && within_depth(result, depth + 1)
        }
        _ => true,
    }
}

pub fn type_key(ty: &TypeExpr) -> String {
    match &ty.kind {
        TypeKind::Named(name) => name.text.clone(),
        TypeKind::ActorPid(name) => format!("pid<{}>", name.text),
        TypeKind::List(inner) => format!("[{}]", type_key(inner)),
        TypeKind::Optional(inner) => format!("{}?", type_key(inner)),
        TypeKind::Reply(inner) => format!("Reply<{}>", type_key(inner)),
        TypeKind::ReplyTo(inner) => format!("ReplyTo<{}>", type_key(inner)),
        TypeKind::Submit(inner) => format!("Submit<{}>", type_key(inner)),
        TypeKind::Map(key, value) => format!("map<{},{}>", type_key(key), type_key(value)),
        TypeKind::Tuple(items) => format!(
            "({})",
            items.iter().map(type_key).collect::<Vec<_>>().join(",")
        ),
        TypeKind::Function { parameters, result } => format!(
            "fn({})->{}",
            parameters
                .iter()
                .map(type_key)
                .collect::<Vec<_>>()
                .join(","),
            type_key(result)
        ),
        TypeKind::Unit => "()".into(),
        TypeKind::Error => "!".into(),
    }
}

impl Parser<'_, '_> {
    pub(super) fn in_template(&self) -> bool {
        self.generic.collecting || !self.generic.substitutions.is_empty()
    }

    pub(super) fn is_template(&self) -> bool {
        matches!(self.current().kind, TokenKind::Fn | TokenKind::Enum)
            && self.next_is(TokenKind::Identifier)
            && self
                .tokens
                .get(self.cursor + 2)
                .is_some_and(|token| token.kind == TokenKind::Less)
    }

    pub(super) fn protocol(&mut self, public: bool) {
        let decl = self.struct_decl();
        self.generic
            .declarations
            .push((decl.name.clone(), public, TokenKind::Struct));
        let mut seen = HashSet::new();
        if decl.fields.is_empty()
            || decl
                .fields
                .iter()
                .any(|field| !seen.insert(&field.name.text))
        {
            self.error_at("protocol requires distinct fields", decl.span);
        }
        let span = decl.name.span;
        if self
            .generic
            .protocols
            .insert(decl.name.text.clone(), decl)
            .is_some()
        {
            self.error_at("duplicate protocol", span);
        }
    }

    pub(super) fn template(&mut self, public: bool) {
        let cursor = self.cursor;
        self.generic.collecting = true;
        let (name, shape) = if self.at(TokenKind::Fn) {
            let function = self.function();
            (
                function.name,
                TemplateShape::Function(function.parameters, function.result),
            )
        } else {
            let decl = self.enum_decl();
            (decl.name, TemplateShape::Enum(decl.variants))
        };
        self.generic.collecting = false;
        self.generic
            .declarations
            .push((name.clone(), public, self.tokens[cursor].kind));
        let template = Template {
            shape,
            tokens: self.tokens[cursor..self.cursor]
                .iter()
                .chain(self.tokens.last())
                .map(|token| (**token).clone())
                .collect(),
            parameters: std::mem::take(&mut self.generic.parameters),
        };
        if name.text == "Result" || self.generic.templates.insert(name.text, template).is_some() {
            self.error_at("duplicate generic declaration", name.span);
        }
    }

    pub(super) fn template_parameters(&mut self) {
        if !self.at(TokenKind::Less) {
            return;
        }
        if !self.generic.collecting && self.generic.substitutions.is_empty() {
            self.error("generic declarations must be at file scope");
        }
        self.bump();
        let mut seen = HashSet::new();
        loop {
            let name = self.name();
            if !seen.insert(name.text.clone()) || seen.len() > MAX_TYPE_PARAMETERS {
                self.error_at("expected at most 16 distinct type parameters", name.span);
            }
            let bound = if self.at(TokenKind::Colon) {
                self.bump();
                Some(self.name())
            } else {
                None
            };
            if self.generic.collecting {
                self.generic.parameters.push((name, bound));
            }
            if !self.at(TokenKind::Comma) {
                break;
            }
            self.bump();
        }
        self.expect_type_close("expected '>' after type parameters");
    }

    pub(super) fn applied_name(&mut self) -> Name {
        let mut name = self.name();
        if self.at(TokenKind::ColonColon) && self.next_is(TokenKind::Less) {
            self.bump();
            self.apply(&mut name, 0);
        } else if name.text == "Result"
            && self.at(TokenKind::ColonColon)
            && let Some(result) = &self.result
        {
            name.text.clone_from(&result.text);
        }
        name
    }

    pub(super) fn json_decoder(&mut self, namespace: &mut Name, method: &mut Name) {
        self.expect(TokenKind::ColonColon, "expected json::decode::<T>(text)");
        self.expect(TokenKind::Less, "expected '<' before JSON type");
        self.type_angle_depth += 1;
        let target = self.parse_type_at(0);
        self.expect_type_close("expected '>' after JSON type");
        self.type_angle_depth -= 1;
        let span = method.span;
        let error = TypeExpr {
            kind: TypeKind::Named(Name {
                text: "str".into(),
                span,
            }),
            span,
        };
        namespace.text = "Result".into();
        method.text = "$decode".into();
        if !self.generic.collecting
            && self.diagnostics.is_empty()
            && let Err(error) = self.generic.register(namespace, vec![target, error])
        {
            self.diagnostics.push(error);
        }
    }

    pub(super) fn applied_type(&mut self, mut name: Name, depth: usize) -> TypeExpr {
        if self.at(TokenKind::Less) {
            self.apply(&mut name, depth);
        } else if let Some(ty) = self.generic.substitutions.get(&name.text) {
            if !within_depth(ty, depth) {
                self.error_at("generic type nesting limit exceeded", name.span);
                return TypeExpr {
                    kind: TypeKind::Error,
                    span: name.span,
                };
            }
            return TypeExpr {
                kind: ty.kind.clone(),
                span: name.span,
            };
        }
        TypeExpr {
            span: name.span,
            kind: TypeKind::Named(name),
        }
    }

    fn apply(&mut self, name: &mut Name, depth: usize) {
        self.bump();
        self.type_angle_depth += 1;
        let mut args = Vec::new();
        loop {
            args.push(self.parse_type_at(depth + 1));
            if self.pending_gt.is_some() || !self.at(TokenKind::Comma) {
                break;
            }
            self.bump();
        }
        name.span.end = self
            .expect_type_close("expected '>' after type arguments")
            .end;
        self.type_angle_depth -= 1;
        if self.generic.collecting {
            self.generic.formal_args.insert(name.span, args);
            return;
        }
        if !self.diagnostics.is_empty() {
            return;
        }
        if let Err(diagnostic) = self.generic.register(name, args) {
            self.diagnostics.push(diagnostic);
        }
    }
}

impl Generics {
    pub fn formal_args(&self, span: Span) -> Option<&[TypeExpr]> {
        self.formal_args.get(&span).map(Vec::as_slice)
    }

    pub fn shape(&self, name: &str) -> Option<&TemplateShape> {
        self.templates.get(name).map(|template| &template.shape)
    }

    pub fn register(&mut self, name: &mut Name, args: Vec<TypeExpr>) -> Result<(), Diagnostic> {
        let key = (
            name.text.clone(),
            args.iter().map(type_key).collect::<Vec<_>>(),
        );
        if let Some(instance) = self.names.get(&key) {
            name.text.clone_from(instance);
            return Ok(());
        }
        let index = self.instances.len();
        if index >= 96
            || key.1.iter().map(String::len).sum::<usize>() > 512
            || args.iter().any(|ty| !within_depth(ty, 0))
        {
            return Err(Diagnostic::error(
                "S001",
                "generic specialization limit exceeded",
                name.span,
            ));
        }
        let instance = format!("{}$g{index}", name.text);
        self.names.insert(key, instance.clone());
        self.instances.push((name.clone(), args, instance.clone()));
        name.text = instance;
        Ok(())
    }

    fn satisfies(&self, program: &Program, arg: &TypeExpr, bound: &Name) -> bool {
        let TypeKind::Named(name) = &arg.kind else {
            return false;
        };
        let Some(record) = program
            .structs
            .iter()
            .find(|decl| decl.name.text == name.text)
        else {
            return false;
        };
        self.protocols.get(&bound.text).is_some_and(|protocol| {
            protocol.fields.iter().all(|required| {
                record.fields.iter().any(|field| {
                    field.name.text == required.name.text
                        && type_key(&field.ty) == type_key(&required.ty)
                })
            })
        })
    }

    pub fn specialize(
        &mut self,
        text: &str,
        parsed: &mut crate::Parse,
        mut infer: impl FnMut(&mut Generics, &mut Function, &mut Vec<Diagnostic>),
    ) {
        let program = &mut parsed.program;
        let diagnostics = &mut parsed.diagnostics;
        let mut index = 0;
        let mut budget = 65536usize;
        while let Some((name, args, instance)) = self.instances.get(index).cloned() {
            if !diagnostics.is_empty() {
                break;
            }
            let error = |message: &str| Diagnostic::error("S001", message, name.span);
            index += 1;
            if name.text == "Result" {
                if args.len() == 2 {
                    program
                        .enums
                        .push(super::result::declaration(instance, name.span, args));
                } else {
                    diagnostics.push(error("Result requires two type arguments"));
                }
                continue;
            }
            let Some(template) = self.templates.get(&name.text) else {
                diagnostics.push(error("unknown file-local generic declaration"));
                continue;
            };
            if template.parameters.len() != args.len() {
                diagnostics.push(error("wrong number of generic arguments"));
                continue;
            }
            let Some(remaining) = budget.checked_sub(template.tokens.len() - 1) else {
                diagnostics.push(error("generic expansion budget exceeded"));
                break;
            };
            budget = remaining;
            for ((_, bound), arg) in template.parameters.iter().zip(&args) {
                if let Some(bound) = bound
                    && !self.satisfies(program, arg, bound)
                {
                    diagnostics.push(Diagnostic::error(
                        "S001",
                        format!("type does not satisfy protocol '{}'", bound.text),
                        arg.span,
                    ));
                }
            }
            let start = program.functions.len();
            diagnostics.extend(self.instantiate(text, program, &name, args, instance));
            for function in &mut program.functions[start..] {
                infer(self, function, diagnostics);
            }
        }
        diagnostics.truncate(MAX_DIAGNOSTICS);
    }
}

impl Generics {
    pub fn signature(&self, name: &str) -> Option<(&[TypeParameter], usize)> {
        self.templates
            .get(name)
            .map(|template| (template.parameters.as_slice(), template.tokens.len() - 1))
    }

    pub fn instantiate(
        &mut self,
        text: &str,
        program: &mut Program,
        name: &Name,
        args: Vec<TypeExpr>,
        instance: String,
    ) -> Vec<Diagnostic> {
        if name.text == "Result" {
            program
                .enums
                .push(super::result::declaration(instance, name.span, args));
            return Vec::new();
        }
        let template = self.templates[&name.text].clone();
        let tokens: Vec<_> = template.tokens.iter().collect();
        let mut parser = new_parser(text, &tokens, Vec::new());
        parser.generic = std::mem::take(self);
        for ((parameter, _), arg) in template.parameters.iter().zip(args) {
            parser
                .generic
                .substitutions
                .insert(parameter.text.clone(), arg);
        }
        if parser.at(TokenKind::Fn) {
            let mut function = parser.function();
            function.name.text = instance;
            program.functions.push(function);
            program.functions.append(&mut parser.lifted.functions);
        } else {
            let mut decl = parser.enum_decl();
            decl.name.text = instance;
            program.enums.push(decl);
        }
        parser.generic.substitutions.clear();
        *self = parser.generic;
        parser.diagnostics
    }
}
