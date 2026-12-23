use super::*;
use crate::ast::HandlerKind;

#[derive(Default)]
pub(super) struct Lifted {
    pub(super) actor: bool,
    pub(super) functions: Vec<Function>,
    pub(super) handlers: Vec<Handler>,
    pub(super) locals: Vec<(String, String, Vec<Name>)>,
}

fn read(name: Name) -> Expr {
    Expr {
        span: name.span,
        kind: ExprKind::Name(name),
    }
}

impl Parser<'_, '_> {
    pub(super) fn inline_closure(&mut self) -> Expr {
        let opening = self.bump();
        let mut parameters = Vec::new();
        while self.at(TokenKind::Identifier) {
            parameters.push(self.name());
            if !self.at(TokenKind::Comma) {
                break;
            }
            self.bump();
        }
        self.expect(TokenKind::Pipe, "expected '|' after closure parameters");
        let body = self.expression(0, true, true);
        Expr {
            span: Span::new(opening.start, body.span.end),
            kind: ExprKind::Closure {
                parameters,
                body: Box::new(body),
            },
        }
    }

    pub(super) fn closure_argument(&self, value: Expr) -> Expr {
        let ExprKind::Name(callback) = &value.kind else {
            return value;
        };
        let Some((_, lifted, captures)) = self
            .lifted
            .locals
            .iter()
            .rev()
            .find(|(name, ..)| *name == callback.text)
        else {
            return value;
        };
        let Some(function) = self
            .lifted
            .functions
            .iter()
            .find(|function| function.name.text == *lifted)
        else {
            return value;
        };
        let parameters: Vec<_> = (0..function.parameters.len().saturating_sub(captures.len()))
            .map(|index| Name {
                text: format!("$arg{index}_{}", callback.span.start),
                span: callback.span,
            })
            .collect();
        let arguments = parameters.iter().cloned().map(read).collect();
        let body = Expr {
            span: callback.span,
            kind: self.local_call(callback.clone(), arguments),
        };
        Expr {
            span: value.span,
            kind: ExprKind::Closure {
                parameters,
                body: Box::new(body),
            },
        }
    }

    fn pipe_parameters(&mut self) -> Vec<Parameter> {
        self.bump();
        let mut parameters = Vec::new();
        while self.at(TokenKind::Identifier) {
            let name = self.name();
            self.expect(TokenKind::Colon, "expected ':' before parameter type");
            parameters.push(Parameter {
                default: None,
                name,
                ty: self.parse_type(),
            });
            if !self.at(TokenKind::Comma) {
                break;
            }
            self.bump();
        }
        self.expect(TokenKind::Pipe, "expected '|' after parameters");
        parameters
    }

    pub(super) fn typed_body(&mut self, result: Option<&TypeExpr>) -> Block {
        let outer = std::mem::take(&mut self.lifted.locals);
        let previous = self.result.take();
        if let Some(TypeExpr {
            kind: TypeKind::Named(name),
            ..
        }) = result
            && (name.text.starts_with("Result$g") || (self.in_template() && name.text == "Result"))
        {
            self.result = Some(name.clone());
        }
        let body = self.callable_body();
        self.result = previous;
        self.lifted.locals = outer;
        body
    }

    pub(super) fn closure(&mut self, local: Name, statements: &mut Vec<Statement>, start: usize) {
        if self.lifted.locals[start..]
            .iter()
            .any(|(name, ..)| name == &local.text)
        {
            self.error_at("duplicate local closure", local.span);
        }
        if self.in_template() {
            self.error_at(
                "local closures require a concrete enclosing function",
                local.span,
            );
        }
        let mut parameters = self.pipe_parameters();
        let mut captures = Vec::new();
        if self.at(TokenKind::Identifier) && self.current_text() == "capture" {
            self.bump();
            if !self.at(TokenKind::LeftParen) {
                self.error("expected capture parameters");
            }
            for param in self.parameter_list() {
                let name = Name {
                    text: format!("$capture{}", param.name.span.start),
                    span: param.name.span,
                };
                statements.push(Statement::Let {
                    mutable: false,
                    name: name.clone(),
                    ty: Some(param.ty.clone()),
                    value: read(param.name.clone()),
                });
                captures.push(name);
                parameters.push(param);
            }
        }
        if parameters.len() > 64 {
            self.error_at("closure parameter count exceeds 64", local.span);
        }
        self.expect(TokenKind::Arrow, "expected '->' before closure result");
        let result = self.parse_type();
        let body = self.typed_body(Some(&result));
        let span = Span::new(local.span.start, body.span.end);
        let text = format!("$closure{}", local.span.start);
        let non_capturing = captures.is_empty();
        let binding = local.clone();
        self.lifted
            .locals
            .push((local.text, text.clone(), captures));
        self.lifted.functions.push(Function {
            is_pub: false,
            name: Name {
                text: text.clone(),
                span: local.span,
            },
            parameters,
            result: Some(result),
            body,
            span,
        });
        if non_capturing {
            let name_span = binding.span;
            statements.push(Statement::Let {
                mutable: false,
                name: binding,
                ty: None,
                value: Expr {
                    span: name_span,
                    kind: ExprKind::FunctionValue {
                        function: Name {
                            text,
                            span: name_span,
                        },
                    },
                },
            });
        }
    }

    pub(super) fn local_call(&self, mut callee: Name, mut arguments: Vec<Expr>) -> ExprKind {
        if let Some((_, name, captures)) = self
            .lifted
            .locals
            .iter()
            .rev()
            .find(|(local, ..)| local == &callee.text)
        {
            callee.text.clone_from(name);
            arguments.extend(captures.iter().cloned().map(read));
        }
        ExprKind::Call { callee, arguments }
    }

    pub(super) fn reply_match(&mut self, opening: Span) -> (Name, usize) {
        if !self.lifted.actor {
            self.error_at("reply matches require an actor", opening);
        }
        let name = Name {
            text: format!("$then{}", opening.start),
            span: opening,
        };
        let parameter = |text: &str, kind| Parameter {
            default: None,
            name: Name {
                text: text.into(),
                span: opening,
            },
            ty: TypeExpr {
                kind,
                span: opening,
            },
        };
        let request = parameter(
            "$request",
            TypeKind::Named(Name {
                text: "req".into(),
                span: opening,
            }),
        );
        let result = parameter("$response", TypeKind::Error);
        let saved_result = self.result.take();
        let locals = std::mem::take(&mut self.lifted.locals);
        let matched = self.match_body(opening.start, read(result.name.clone()));
        self.lifted.locals = locals;
        self.result = saved_result;
        let span = matched.span;
        self.lifted.handlers.push(Handler {
            is_pub: false,
            kind: HandlerKind::Reply,
            name: name.clone(),
            parameters: vec![request, result],
            reply_type: None,
            body: Block {
                statements: Vec::new(),
                tail: Some(Box::new(matched)),
                span,
            },
            span,
        });
        (name, span.end)
    }

    pub(super) fn callback(&mut self) -> (Name, Vec<Expr>) {
        if !self.at(TokenKind::Pipe) {
            let name = self.name();
            let args = if self.at(TokenKind::LeftParen) && !self.line_break() {
                self.arguments(false).0
            } else {
                Vec::new()
            };
            return (name, args);
        }
        let opening = self.current().span;
        if !self.lifted.actor {
            self.error("inline callbacks require an actor");
        }
        let parameters = self.pipe_parameters();
        let args = parameters
            .iter()
            .skip(1)
            .take(parameters.len().saturating_sub(2))
            .map(|param| read(param.name.clone()))
            .collect();
        let name = Name {
            text: format!("$reply{}", opening.start),
            span: opening,
        };
        if !self.at(TokenKind::LeftBrace) {
            self.error("expected an inline callback block");
        }
        let body = self.typed_body(None);
        let span = Span::new(opening.start, body.span.end);
        self.lifted.handlers.push(Handler {
            is_pub: false,
            kind: HandlerKind::Reply,
            name: name.clone(),
            parameters,
            reply_type: None,
            body,
            span,
        });
        (name, args)
    }
}
