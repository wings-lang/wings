use super::*;

impl<'source, 'tokens> Parser<'source, 'tokens> {
    pub(super) fn compound_assign_op(kind: TokenKind) -> Option<BinaryOperator> {
        match kind {
            TokenKind::PlusEqual => Some(BinaryOperator::Add),
            TokenKind::MinusEqual => Some(BinaryOperator::Subtract),
            TokenKind::StarEqual => Some(BinaryOperator::Multiply),
            TokenKind::SlashEqual => Some(BinaryOperator::Divide),
            TokenKind::PercentEqual => Some(BinaryOperator::Remainder),
            _ => None,
        }
    }

    fn extract_assign_target(&mut self, expr: Expr) -> Option<AssignTarget> {
        let span = expr.span;
        let mut fields = Vec::new();
        let mut cursor = expr;
        loop {
            match cursor.kind {
                ExprKind::Name(base) => {
                    fields.reverse();
                    return Some(AssignTarget { base, fields, span });
                }
                ExprKind::Field { value, name } => {
                    fields.push(name);
                    cursor = *value;
                }
                _ => {
                    self.error_at("invalid assignment target", span);
                    return None;
                }
            }
        }
    }

    pub(super) fn finish_assign(&mut self, lhs: Expr) -> Statement {
        let operator = Self::compound_assign_op(self.current().kind);
        self.bump();
        let value = self.expression(0, false, true);
        if let ExprKind::MethodCall {
            receiver,
            method,
            mut arguments,
        } = lhs.kind
        {
            if method.text == "$index" && operator.is_none() {
                if let ExprKind::Name(base) = &receiver.kind {
                    let span = Span::new(lhs.span.start, value.span.end);
                    arguments.push(value);
                    return Statement::Assign {
                        target: AssignTarget {
                            base: base.clone(),
                            fields: Vec::new(),
                            span: lhs.span,
                        },
                        operator: None,
                        value: Expr {
                            span,
                            kind: ExprKind::MethodCall {
                                receiver,
                                method: Name {
                                    text: "$index_set".into(),
                                    span: method.span,
                                },
                                arguments,
                            },
                        },
                    };
                }
            }
            self.error_at(
                "invalid assignment target; use map[key] = value on a variable or state",
                lhs.span,
            );
            return Statement::Expr(value);
        }
        if let Some(target) = self.extract_assign_target(lhs) {
            Statement::Assign {
                target,
                operator,
                value,
            }
        } else {
            Statement::Expr(value)
        }
    }

    pub(super) fn block(&mut self) -> Block {
        if self.block_depth == 64 {
            self.error("block nesting exceeds the 64-level frontend limit");
            let start = self.current().span.start;
            if self.at(TokenKind::LeftBrace) {
                self.bump();
                let mut depth = 1;
                while depth != 0 && !self.at(TokenKind::Eof) {
                    match self.current().kind {
                        TokenKind::LeftBrace => depth += 1,
                        TokenKind::RightBrace => depth -= 1,
                        _ => {}
                    }
                    self.bump();
                }
            }
            return Block {
                statements: Vec::new(),
                tail: None,
                span: Span::new(start, self.current().span.start),
            };
        }
        self.block_depth += 1;
        let outer_closures = self.lifted.locals.len();
        // Statements budget their own expression nodes from zero, but the
        // enclosing expression's budget must survive the block: without a
        // restore, each nested block silently refunded the outer counter and
        // unbounded `else if` chains bypassed the 256-node limit entirely.
        let outer_expression_nodes = self.expression_nodes;
        let outer_limit_reported = self.expression_limit_reported;
        let start = self
            .expect(TokenKind::LeftBrace, "expected '{' before block")
            .start;
        let mut statements = Vec::new();
        let mut tail = None;
        while !self.boundary() {
            if self.at(TokenKind::Semicolon) {
                self.bump();
                continue;
            }
            let previous = self.cursor;
            self.expression_nodes = 0;
            self.expression_limit_reported = false;
            if self.at(TokenKind::While) {
                self.bump();
                let condition = self.expression(0, true, false);
                let body = self.block();
                statements.push(Statement::While { condition, body });
                if self.at(TokenKind::Semicolon) {
                    self.bump();
                }
                continue;
            } else if self.at(TokenKind::For) {
                let for_start = self.bump().start;
                if self.at(TokenKind::LeftParen) {
                    self.bump();
                    let key = self.name();
                    self.expect(TokenKind::Comma, "expected ',' between map loop bindings");
                    let value = self.name();
                    if self.at(TokenKind::Comma) {
                        self.bump();
                    }
                    self.expect(
                        TokenKind::RightParen,
                        "expected ')' after map loop bindings",
                    );
                    self.expect(TokenKind::In, "expected 'in' in for loop");
                    let map = self.expression(0, true, false);
                    let body = self.block();
                    let span = Span::new(for_start, body.span.end);
                    statements.push(Statement::ForMap {
                        key,
                        value,
                        map,
                        body,
                        span,
                    });
                } else {
                    let binding = self.name();
                    self.expect(TokenKind::In, "expected 'in' in for loop");
                    let first = self.expression(0, true, false);
                    if self.at(TokenKind::DotDot) || self.at(TokenKind::DotDotEqual) {
                        let inclusive = self.at(TokenKind::DotDotEqual);
                        self.bump();
                        let end = self.expression(0, true, false);
                        let body = self.block();
                        let span = Span::new(for_start, body.span.end);
                        statements.push(Statement::ForRange {
                            binding,
                            start: first,
                            end,
                            inclusive,
                            body,
                            span,
                        });
                    } else {
                        let body = self.block();
                        let span = Span::new(for_start, body.span.end);
                        statements.push(Statement::ForList {
                            binding,
                            list: first,
                            body,
                            span,
                        });
                    }
                }
                if self.at(TokenKind::Semicolon) {
                    self.bump();
                }
                continue;
            } else if self.at(TokenKind::Let) || self.at(TokenKind::Var) {
                let mutable = self.at(TokenKind::Var);
                let let_start = self.bump().start;
                if !mutable
                    && (self.at(TokenKind::LeftParen)
                        || (self.at(TokenKind::Identifier) && self.next_is(TokenKind::LeftBrace)))
                {
                    self.destructure(let_start, &mut statements);
                    continue;
                }
                if !mutable
                    && (!self.at(TokenKind::Identifier)
                        || (!self.next_is(TokenKind::Colon) && !self.next_is(TokenKind::Equal)))
                {
                    let pattern = self.match_pattern();
                    self.expect(TokenKind::Equal, "expected '=' in let-else binding");
                    let value = self.expression(0, false, true);
                    self.expect(TokenKind::Else, "expected 'else' in let-else binding");
                    let else_branch = self.block();
                    let span = Span::new(let_start, else_branch.span.end);
                    statements.push(Statement::LetElse {
                        pattern: Box::new(pattern),
                        value,
                        else_branch,
                        span,
                    });
                    if self.at(TokenKind::Semicolon) {
                        self.bump();
                    }
                    continue;
                }
                let name = self.name();
                let ty = if self.at(TokenKind::Colon) {
                    self.bump();
                    Some(self.parse_type())
                } else {
                    None
                };
                self.expect(
                    TokenKind::Equal,
                    if mutable {
                        "expected '=' in var binding"
                    } else {
                        "expected '=' in let binding"
                    },
                );
                if !mutable && ty.is_none() && self.at(TokenKind::Pipe) {
                    self.closure(name, &mut statements, outer_closures);
                    self.separator();
                    continue;
                }
                let value = self.expression(0, false, true);
                if !mutable && ty.is_none() && !self.line_break() && self.at(TokenKind::Else) {
                    self.bump();
                    let else_branch = self.block();
                    let span = Span::new(let_start, else_branch.span.end);
                    statements.push(Statement::LetElse {
                        pattern: Box::new(MatchPattern::Binding(name)),
                        value,
                        else_branch,
                        span,
                    });
                    if self.at(TokenKind::Semicolon) {
                        self.bump();
                    }
                    continue;
                }
                statements.push(Statement::Let {
                    mutable,
                    name,
                    ty,
                    value,
                });
            } else {
                let value = self.expression(0, false, true);
                if !self.line_break()
                    && (self.at(TokenKind::Equal)
                        || Self::compound_assign_op(self.current().kind).is_some())
                {
                    let stmt = self.finish_assign(value);
                    statements.push(stmt);
                } else if self.boundary() {
                    tail = Some(Box::new(value));
                    break;
                } else {
                    let is_block_like =
                        matches!(value.kind, ExprKind::If { .. } | ExprKind::Match { .. });
                    statements.push(Statement::Expr(value));
                    if is_block_like {
                        if self.at(TokenKind::Semicolon) {
                            self.bump();
                        }
                        continue;
                    }
                }
            }
            if self.cursor == previous {
                self.bump();
            }
            self.separator();
        }
        let end = self
            .expect(TokenKind::RightBrace, "expected '}' after block")
            .end;
        self.block_depth -= 1;
        self.lifted.locals.truncate(outer_closures);
        self.expression_nodes = outer_expression_nodes;
        self.expression_limit_reported = outer_limit_reported;
        Block {
            statements,
            tail,
            span: Span::new(start, end),
        }
    }
}
