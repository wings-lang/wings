use super::*;

fn read(name: &Name) -> Expr {
    Expr {
        span: name.span,
        kind: ExprKind::Name(name.clone()),
    }
}

fn empty(name: &Name, elem: &TypeExpr) -> Statement {
    let span = name.span;
    Statement::Let {
        mutable: true,
        name: name.clone(),
        ty: Some(TypeExpr {
            kind: TypeKind::List(Box::new(elem.clone())),
            span,
        }),
        value: Expr {
            kind: ExprKind::List {
                elements: vec![],
                tail: None,
            },
            span,
        },
    }
}

fn prepend(name: &Name, value: Expr, span: Span) -> Block {
    let value = Expr {
        kind: ExprKind::List {
            elements: vec![value],
            tail: Some(Box::new(read(name))),
        },
        span,
    };
    Block {
        statements: vec![Statement::Assign {
            target: AssignTarget {
                base: name.clone(),
                fields: vec![],
                span,
            },
            operator: None,
            value,
        }],
        tail: None,
        span,
    }
}

impl Parser<'_, '_> {
    pub(super) fn comprehension(&mut self, start: usize) -> Expr {
        let opening = self.bump();
        let binding = self.name();
        self.expect(TokenKind::In, "expected 'in' in list comprehension");
        let list = self.expression(0, true, true);
        let guard = if self.at(TokenKind::If) {
            self.bump();
            Some(self.expression(0, true, true))
        } else {
            None
        };
        let arrow = self.expect(TokenKind::FatArrow, "expected '=>' before element");
        let value = self.expression(0, true, true);
        self.expect(TokenKind::Colon, "expected ':' before element type");
        let elem = self.parse_type();
        let close = self.expect(TokenKind::RightBracket, "expected ']' after comprehension");
        let span = Span::new(start, close.end);
        build_list(
            list,
            binding,
            guard,
            value,
            elem,
            span,
            [opening, arrow, close],
        )
    }

    pub(super) fn collection_call(&mut self, list: Expr, method: Name) -> Expr {
        let (mut args, close) = self.arguments();
        let span = Span::new(list.span.start, close.end);
        let invalid = Expr {
            kind: ExprKind::Error,
            span,
        };
        let fold = method.text == "fold";
        let Some(Expr {
            kind: ExprKind::Name(callback),
            ..
        }) = args.pop()
        else {
            self.error_at(
                "expected a local closure as the final argument",
                method.span,
            );
            return invalid;
        };
        let Some((_, lifted, captures)) = self
            .lifted
            .locals
            .iter()
            .rev()
            .find(|(local, ..)| *local == callback.text)
        else {
            self.error_at("collection callbacks must be local closures", callback.span);
            return invalid;
        };
        let Some(function) = self
            .lifted
            .functions
            .iter()
            .find(|func| func.name.text == *lifted)
        else {
            return invalid;
        };
        let arity = function.parameters.len() - captures.len();
        if args.len() != usize::from(fold)
            || !(if fold {
                (2..=3).contains(&arity)
            } else {
                arity == 1
            })
        {
            self.error_at(
                "invalid collection arguments or callback arity",
                method.span,
            );
            return invalid;
        }
        let fresh = |role: &str| Name {
            text: format!("${role}{}", method.span.start),
            span: method.span,
        };
        let binding = fresh("element");
        let invoke = |arguments| Expr {
            kind: self.local_call(callback.clone(), arguments),
            span: callback.span,
        };
        if !fold {
            let call = invoke(vec![read(&binding)]);
            let (guard, value, elem) = if method.text == "filter" {
                (
                    Some(call),
                    read(&binding),
                    function.parameters[0].ty.clone(),
                )
            } else {
                (None, call, function.result.clone().unwrap())
            };
            return build_list(
                list,
                binding,
                guard,
                value,
                elem,
                span,
                [method.span, callback.span, close],
            );
        }
        let input = fresh("source");
        let acc = fresh("acc");
        let key = fresh("key");
        let mut params = vec![read(&acc)];
        if arity == 3 {
            params.push(read(&key));
        }
        params.push(read(&binding));
        let body = Block {
            statements: vec![Statement::Assign {
                target: AssignTarget {
                    base: acc.clone(),
                    fields: vec![],
                    span: method.span,
                },
                operator: None,
                value: invoke(params),
            }],
            tail: None,
            span,
        };
        let iteration = if arity == 3 {
            Statement::ForMap {
                key,
                value: binding,
                map: read(&input),
                body,
                span,
            }
        } else {
            Statement::ForList {
                binding,
                list: read(&input),
                body,
                span,
            }
        };
        let body = Block {
            statements: vec![
                Statement::Let {
                    mutable: true,
                    name: acc.clone(),
                    ty: Some(function.parameters[0].ty.clone()),
                    value: args.pop().unwrap(),
                },
                iteration,
            ],
            tail: Some(Box::new(read(&acc))),
            span,
        };
        bind_input(list, input, body, span)
    }
}

fn build_list(
    list: Expr,
    binding: Name,
    guard: Option<Expr>,
    value: Expr,
    elem: TypeExpr,
    span: Span,
    [opening, arrow, close]: [Span; 3],
) -> Expr {
    let start = opening.start;
    let input = Name {
        text: format!("$input{start}"),
        span: Span::new(start, start + 1),
    };
    let reversed = Name {
        text: format!("$rev{start}"),
        span: opening,
    };
    let result = Name {
        text: format!("$out{start}"),
        span: close,
    };
    let item = Name {
        text: format!("$item{start}"),
        span: arrow,
    };
    let mut body = prepend(&reversed, value, arrow);
    if let Some(condition) = guard {
        let kind = ExprKind::If {
            condition: Box::new(condition),
            then_branch: body,
            else_branch: None,
        };
        body = Block {
            statements: vec![Statement::Expr(Expr {
                kind,
                span: opening,
            })],
            tail: None,
            span,
        };
    }
    let statements = vec![
        empty(&reversed, &elem),
        Statement::ForList {
            binding,
            list: read(&input),
            body,
            span,
        },
        empty(&result, &elem),
        Statement::ForList {
            binding: item.clone(),
            list: read(&reversed),
            body: prepend(&result, read(&item), close),
            span,
        },
    ];
    let body = Block {
        statements,
        tail: Some(Box::new(read(&result))),
        span,
    };
    bind_input(list, input, body, span)
}

fn bind_input(list: Expr, input: Name, mut body: Block, span: Span) -> Expr {
    body.statements.insert(
        0,
        Statement::Let {
            mutable: false,
            name: input.clone(),
            ty: None,
            value: list,
        },
    );
    Expr {
        span,
        kind: ExprKind::Match {
            scrutinee: Box::new(Expr {
                kind: ExprKind::Boolean(true),
                span: input.span,
            }),
            arms: vec![MatchArm {
                pattern: MatchPattern::Binding(Name {
                    text: "_".into(),
                    span: input.span,
                }),
                guard: None,
                body,
                span,
            }],
        },
    }
}
