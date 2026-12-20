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
