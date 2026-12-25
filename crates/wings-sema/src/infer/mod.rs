mod arguments;
mod expressions;
mod unify;

use std::collections::HashMap;
use wings_source::{Diagnostic, MAX_DIAGNOSTICS, Span};
use wings_syntax::ast::*;
use wings_syntax::{Generics, TemplateShape, type_key};

type Scope = HashMap<String, TypeExpr>;

pub(super) fn parse(text: &str) -> wings_syntax::Parse {
    let (mut parsed, mut generics) = wings_syntax::parse_module(text);
    let catalog = Catalog::new(&parsed.program, &generics);
    catalog.infer(&mut generics, &mut parsed);
    generics.specialize(text, &mut parsed, |generics, function, diagnostics| {
        catalog.specialized(generics, function, diagnostics)
    });
    parsed
}

#[derive(Default)]
pub(crate) struct Catalog {
    templates: HashMap<String, (Vec<String>, TemplateShape)>,
    applied: HashMap<String, HashMap<Span, Vec<TypeExpr>>>,
    pub(crate) imported_results: HashMap<String, (String, Vec<TypeExpr>)>,
    functions: HashMap<String, (Vec<Parameter>, Option<TypeExpr>)>,
    records: HashMap<String, Vec<Parameter>>,
}

fn named(text: &str, span: Span) -> TypeExpr {
    TypeExpr {
        kind: TypeKind::Named(Name {
            text: text.into(),
            span,
        }),
        span,
    }
}

fn bind(scope: &mut Scope, name: &Name, ty: Option<TypeExpr>) {
    if let Some(ty) = ty {
        scope.insert(name.text.clone(), ty);
    } else {
        scope.remove(&name.text);
    }
}

fn parameters(scope: &mut Scope, params: &[Parameter]) {
    scope.extend(
        params
            .iter()
            .map(|param| (param.name.text.clone(), param.ty.clone())),
    );
}

impl Catalog {
    pub(crate) fn new(program: &Program, generics: &Generics) -> Self {
        let mut catalog = Self::default();
        for (name, _, _) in &generics.declarations {
            catalog.template(&name.text, generics, &name.text);
        }
        for function in &program.functions {
            catalog.function(&function.name.text, function);
        }
        for record in &program.structs {
            catalog
                .records
                .insert(record.name.text.clone(), record.fields.clone());
        }
        let span = Span::default();
        let variants = [("Ok", "T"), ("Err", "E")].map(|(tag, param)| EnumVariant {
            name: Name {
                text: tag.into(),
                span,
            },
            fields: EnumVariantFields::Tuple(vec![named(param, span)]),
            value: None,
            span,
        });
        catalog.templates.insert(
            "Result".into(),
            (
                vec!["T".into(), "E".into()],
                TemplateShape::Enum(variants.into()),
            ),
        );
        catalog
    }

    pub(crate) fn template(&mut self, alias: &str, generics: &Generics, original: &str) {
        if let (Some((params, _)), Some(shape)) =
            (generics.signature(original), generics.shape(original))
        {
            if let TemplateShape::Function(parameters, result) = shape {
                for formal in parameters.iter().map(|param| &param.ty).chain(result) {
                    if let Some(args) = generics.formal_args(formal.span) {
                        self.applied
                            .entry(alias.into())
                            .or_default()
                            .insert(formal.span, args.to_vec());
                    }
                }
            }
            self.templates.insert(
                alias.to_owned(),
                (
                    params.iter().map(|(name, _)| name.text.clone()).collect(),
                    shape.clone(),
                ),
            );
        }
    }

    pub(crate) fn function(&mut self, name: &str, function: &Function) {
        self.functions.insert(
            name.to_owned(),
            (function.parameters.clone(), function.result.clone()),
        );
    }

    pub(crate) fn infer(&self, generics: &mut Generics, parsed: &mut wings_syntax::Parse) {
        if !parsed.diagnostics.is_empty() {
            return;
        }
        let mut pass = Pass::new(self, generics, &mut parsed.diagnostics);
        let mut globals = Scope::new();
        for decl in &mut parsed.program.consts {
            let ty = pass.expr(&mut decl.value, &globals, decl.ty.as_ref());
            bind(&mut globals, &decl.name, decl.ty.clone().or(ty));
        }
        for function in &mut parsed.program.functions {
            pass.callable(
                &mut function.body,
                &globals,
                &function.parameters,
                function.result.as_ref(),
            );
        }
        for actor in &mut parsed.program.actors {
            let mut scope = globals.clone();
            parameters(&mut scope, &actor.parameters);
            for state in &mut actor.states {
                let ty = pass.expr(&mut state.default, &scope, state.ty.as_ref());
                bind(&mut scope, &state.name, state.ty.clone().or(ty));
            }
            pass.local_functions = actor
                .functions
                .iter()
                .map(|item| {
                    (
                        item.name.text.clone(),
                        (item.parameters.clone(), item.result.clone()),
                    )
                })
                .collect();
            for handler in &mut actor.handlers {
                pass.callable(
                    &mut handler.body,
                    &scope,
                    &handler.parameters,
                    handler.reply_type.as_ref(),
                );
            }
            for function in &mut actor.functions {
                pass.callable(
                    &mut function.body,
                    &scope,
                    &function.parameters,
                    function.result.as_ref(),
                );
            }
            pass.local_functions.clear();
        }
    }

    pub(crate) fn specialized(
        &self,
        generics: &mut Generics,
        function: &mut Function,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        Pass::new(self, generics, diagnostics).callable(
            &mut function.body,
            &Scope::new(),
            &function.parameters,
            function.result.as_ref(),
        );
    }
}

struct Pass<'catalog, 'input> {
    catalog: &'catalog Catalog,
    generics: &'input mut Generics,
    diagnostics: &'input mut Vec<Diagnostic>,
    local_functions: HashMap<String, (Vec<Parameter>, Option<TypeExpr>)>,
    result: Option<TypeExpr>,
    depth: usize,
}

impl<'catalog, 'input> Pass<'catalog, 'input> {
    fn new(
        catalog: &'catalog Catalog,
        generics: &'input mut Generics,
        diagnostics: &'input mut Vec<Diagnostic>,
    ) -> Self {
        Self {
            catalog,
            generics,
            diagnostics,
            local_functions: HashMap::new(),
            result: None,
            depth: 0,
        }
    }

    fn callable(
        &mut self,
        body: &mut Block,
        parent: &Scope,
        params: &[Parameter],
        result: Option<&TypeExpr>,
    ) {
        self.result = result.cloned();
        let mut scope = parent.clone();
        parameters(&mut scope, params);
        self.block(body, scope, result);
    }

    fn block(
        &mut self,
        block: &mut Block,
        mut scope: Scope,
        expected: Option<&TypeExpr>,
    ) -> Option<TypeExpr> {
        for statement in &mut block.statements {
            match statement {
                Statement::Let {
                    name, ty, value, ..
                } => {
                    let actual = self.expr(value, &scope, ty.as_ref());
                    bind(&mut scope, name, ty.clone().or(actual));
                }
                Statement::Assign { target, value, .. } => {
                    self.expr(value, &scope, scope.get(&target.base.text));
                }
                Statement::MapAssign { key, value, .. } => {
                    self.expr(key, &scope, None);
                    self.expr(value, &scope, None);
                }
                Statement::LetElse {
                    pattern,
                    value,
                    guards,
                    else_branch,
                    ..
                } => {
                    let actual = self.expr(value, &scope, None);
                    self.block(else_branch, scope.clone(), None);
                    self.pattern(pattern, actual.as_ref(), &mut scope);
                    for (guard_pat, guard_expr) in guards {
                        let guard_ty = self.expr(guard_expr, &scope, None);
                        if let Some(guard_pat) = guard_pat {
                            self.pattern(guard_pat, guard_ty.as_ref(), &mut scope);
                        }
                    }
                }
                Statement::While {
                    condition, body, ..
                } => {
                    self.expr(condition, &scope, None);
                    self.block(body, scope.clone(), None);
                }
                Statement::ForList {
                    binding,
                    list,
                    body,
                    ..
                } => {
                    let item = self.expr(list, &scope, None).and_then(|ty| match ty.kind {
                        TypeKind::List(inner) => Some(*inner),
                        TypeKind::Named(name) if name.text == "bytes" => {
                            Some(named("int", name.span))
                        }
                        _ => None,
                    });
                    let mut inner = scope.clone();
                    bind(&mut inner, binding, item);
                    self.block(body, inner, None);
                }
                Statement::ForRange {
                    binding,
                    start,
                    end,
                    body,
                    ..
                } => {
                    self.expr(start, &scope, None);
                    self.expr(end, &scope, None);
                    let mut inner = scope.clone();
                    bind(&mut inner, binding, Some(named("int", binding.span)));
                    self.block(body, inner, None);
                }
                Statement::ForMap {
                    key,
                    value,
                    map,
                    body,
                    ..
                } => {
                    let mut inner = scope.clone();
                    if let Some(TypeExpr {
                        kind: TypeKind::Map(left, right),
                        ..
                    }) = self.expr(map, &scope, None)
                    {
                        bind(&mut inner, key, Some(*left));
                        bind(&mut inner, value, Some(*right));
                    }
                    self.block(body, inner, None);
                }
                Statement::Expr(expr) => {
                    self.expr(expr, &scope, None);
                }
            }
        }
        self.expr(block.tail.as_deref_mut()?, &scope, expected)
    }
}
