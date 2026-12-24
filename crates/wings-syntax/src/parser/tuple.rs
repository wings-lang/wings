use super::*;

impl Parser<'_, '_> {
    pub(super) fn tuple_type(&mut self, depth: usize) -> TypeExpr {
        let start = self.bump().start;
        let mut types = Vec::new();
        while !self.at(TokenKind::RightParen) && !self.type_boundary() {
            types.push(self.parse_type_at(depth + 1));
            if !self.at(TokenKind::Comma) {
                break;
            }
            self.bump();
        }
        let end = self
            .expect(TokenKind::RightParen, "expected ')' after type")
            .end;
        let span = Span::new(start, end);
        let kind = if types.is_empty() {
            TypeKind::Unit
        } else {
            if !(2..=MAX_TUPLE_ELEMENTS).contains(&types.len()) {
                self.error_at("tuples require 2 to 16 elements", span);
            }
            TypeKind::Tuple(types)
        };
        TypeExpr { kind, span }
    }

    pub(super) fn parenthesized(&mut self) -> Expr {
        let opening = self.bump();
        if self.at(TokenKind::RightParen) {
            return Expr {
                kind: ExprKind::Unit,
                span: Span::new(opening.start, self.bump().end),
            };
        }
        let first = self.expression(0, true, true);
        if !self.at(TokenKind::Comma) {
            let end = self
                .expect(TokenKind::RightParen, "expected ')' after expression")
                .end;
            return Expr {
                span: Span::new(opening.start, end),
                ..first
            };
        }
        let mut arguments = vec![first];
        while self.at(TokenKind::Comma) {
            self.bump();
            if self.at(TokenKind::RightParen) {
                break;
            }
            arguments.push(self.expression(0, true, true));
        }
        let end = self
            .expect(TokenKind::RightParen, "expected ')' after tuple")
            .end;
        let span = Span::new(opening.start, end);
        if !(2..=MAX_TUPLE_ELEMENTS).contains(&arguments.len()) {
            self.error_at("tuples require 2 to 16 elements", span);
        }
        let tuple = Name {
            text: "$tuple".into(),
            span: opening,
        };
        Expr {
            kind: ExprKind::StaticCall {
                namespace: tuple.clone(),
                method: tuple,
                arguments,
            },
            span,
        }
    }

    pub(super) fn destructure(&mut self, start: usize, statements: &mut Vec<Statement>) {
        let ty = if self.at(TokenKind::Identifier) {
            let name = self.name();
            Some(TypeExpr {
                span: name.span,
                kind: TypeKind::Named(name),
            })
        } else {
            None
        };
        let tuple = ty.is_none();
        let close = if tuple {
            TokenKind::RightParen
        } else {
            TokenKind::RightBrace
        };
        let opening = self.bump();
        let mut fields = Vec::new();
        while self.at(TokenKind::Identifier) {
            let field = self.name();
            let name = if !tuple && self.at(TokenKind::Colon) {
                self.bump();
                self.name()
            } else {
                field.clone()
            };
            fields.push((field, name));
            if !self.at(TokenKind::Comma) {
                break;
            }
            self.bump();
        }
        self.expect(close, "expected end of destructuring pattern");
        let arity = fields.len();
        if arity > MAX_TUPLE_ELEMENTS || arity < if tuple { 2 } else { 1 } {
            self.error_at("invalid number of bindings", opening);
        }
        self.expect(TokenKind::Equal, "expected '=' after destructuring pattern");
        let value = self.expression(0, false, true);
        let temp = Name {
            text: format!("$unpack{start}"),
            span: opening,
        };
        statements.push(Statement::Let {
            mutable: false,
            name: temp.clone(),
            ty,
            value,
        });
        for (index, (mut field, name)) in fields.into_iter().enumerate() {
            if tuple {
                field.text = format!("${arity}_{index}");
            }
            let source = Expr {
                kind: ExprKind::Name(temp.clone()),
                span: opening,
            };
            let value = Expr {
                span: field.span,
                kind: ExprKind::Field {
                    value: Box::new(source),
                    name: field,
                },
            };
            statements.push(Statement::Let {
                mutable: false,
                name,
                ty: None,
                value,
            });
        }
        self.separator();
    }
}
