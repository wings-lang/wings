use super::*;

pub(super) struct BindingChain {
    pattern: MatchPattern,
    value: Expr,
    guards: Vec<(Option<MatchPattern>, Expr)>,
}

impl BindingChain {
    pub(super) fn branch(self, then_branch: Block, else_branch: Option<Block>) -> ExprKind {
        ExprKind::IfLet {
            pattern: Box::new(self.pattern),
            value: Box::new(self.value),
            guards: self.guards,
            then_branch,
            else_branch,
        }
    }
}

impl Parser<'_, '_> {
    pub(super) fn condition_pattern(&mut self) -> MatchPattern {
        self.bump();
        let pattern = self.match_pattern();
        self.expect(
            TokenKind::Equal,
            "expected '=' after 'if let' pattern or 'while let' pattern",
        );
        pattern
    }

    pub(super) fn binding_guards(&mut self) -> Vec<(Option<MatchPattern>, Expr)> {
        let mut guards = Vec::new();
        while self.at(TokenKind::AndAnd) {
            self.bump();
            if guards.len() >= 15 {
                self.error("binding chain exceeds 16 conditions");
                break;
            }
            let next = self.at(TokenKind::Let).then(|| self.condition_pattern());
            guards.push((next, self.expression_until(0, true, false, true)));
        }
        guards
    }

    pub(super) fn binding_chain(&mut self) -> BindingChain {
        let pattern = self.condition_pattern();
        let value = self.expression_until(0, true, false, true);
        let guards = self.binding_guards();
        BindingChain {
            pattern,
            value,
            guards,
        }
    }

    fn looks_like_let_else(&self) -> bool {
        let mut i = self.cursor;
        let mut depth: usize = 0;
        let mut if_depth: usize = 0;
        let mut saw_eq = false;
        while let Some(tok) = self.tokens.get(i) {
            match tok.kind {
                TokenKind::Eof => return false,
                TokenKind::Colon if depth == 0 && !saw_eq => return false,
                TokenKind::LeftParen | TokenKind::LeftBracket | TokenKind::LeftBrace => {
                    depth += 1;
                }
                TokenKind::RightParen | TokenKind::RightBracket | TokenKind::RightBrace => {
                    if depth == 0 {
                        return false;
                    }
                    depth -= 1;
                }
                TokenKind::Equal if depth == 0 && !saw_eq => {
                    saw_eq = true;
                }
                TokenKind::If if depth == 0 && saw_eq => {
                    if_depth += 1;
                }
                TokenKind::Else if depth == 0 && saw_eq => {
                    if if_depth > 0 {
                        if_depth -= 1;
                    } else {
                        return true;
                    }
                }
                TokenKind::Semicolon if depth == 0 => return false,
                _ if depth == 0 && saw_eq && i > self.cursor => {
                    let prev = self.tokens[i - 1];
                    if self.text[prev.span.end..tok.span.start].contains('\n')
                        && !matches!(tok.kind, TokenKind::AndAnd | TokenKind::Else)
                    {
                        return false;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    fn while_statement(&mut self, label: Option<Name>) -> Statement {
        let marker = self.bump();
        if !self.at(TokenKind::Let) {
            let condition = self.expression(0, true, false);
            return Statement::While {
                label,
                condition,
                body: self.block(),
            };
        }
        let chain = self.binding_chain();
        let body = self.block();
        let span = Span::new(marker.start, body.span.end);
        let stop = Block {
            statements: Vec::new(),
            tail: Some(Box::new(Expr {
                kind: ExprKind::Break(None),
                span: marker,
            })),
            span: marker,
        };
        let branch = Expr {
            kind: chain.branch(body, Some(stop)),
            span,
        };
        Statement::While {
            label,
            condition: Expr {
                kind: ExprKind::Boolean(true),
                span: marker,
            },
            body: Block {
                statements: Vec::new(),
                tail: Some(Box::new(branch)),
                span,
            },
        }
    }

    fn for_statement(&mut self, label: Option<Name>) -> Statement {
        let marker = self.bump();
        let start = label.as_ref().map_or(marker.start, |name| name.span.start);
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
            let span = Span::new(start, body.span.end);
            Statement::ForMap {
                label,
                key,
                value,
                map,
                body,
                span,
            }
        } else {
            let binding = self.name();
            self.expect(TokenKind::In, "expected 'in' in for loop");
            let first = self.expression(0, true, false);
            if self.at(TokenKind::DotDot) || self.at(TokenKind::DotDotEqual) {
                let inclusive = self.at(TokenKind::DotDotEqual);
                self.bump();
                let end = self.expression(0, true, false);
                let body = self.block();
                let span = Span::new(start, body.span.end);
                Statement::ForRange {
                    label,
                    binding,
                    start: first,
                    end,
                    inclusive,
                    body,
                    span,
                }
            } else {
                let body = self.block();
                let span = Span::new(start, body.span.end);
                Statement::ForList {
                    label,
                    binding,
                    list: first,
                    body,
                    span,
                }
            }
        }
    }
}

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

    pub(super) fn is_assign_op(kind: TokenKind) -> bool {
        matches!(kind, TokenKind::Equal | TokenKind::QuestionQuestionEqual)
            || Self::compound_assign_op(kind).is_some()
    }

    pub(super) fn finish_assign(&mut self, lhs: Expr) -> Statement {
        let if_missing = self.at(TokenKind::QuestionQuestionEqual);
        let operator = Self::compound_assign_op(self.current().kind);
        let op_span = self.bump();
        let value = self.expression(0, false, true);
        if let ExprKind::MethodCall {
            receiver,
            method,
            mut arguments,
        } = lhs.kind
        {
            if method.text == "$index" && operator.is_none() && arguments.len() == 1 {
                let span = Span::new(lhs.span.start, value.span.end);
                if let Some(target) = self.extract_assign_target(*receiver) {
                    let key = arguments.pop().expect("checked length");
                    return Statement::MapAssign {
                        target,
                        key,
                        value,
                        if_missing,
                        span,
                    };
                }
                return Statement::Expr(value);
            }
            self.error_at(
                "invalid assignment target; use map[key] = value or map[key] ??= value on a variable, state, or struct field path",
                lhs.span,
            );
            return Statement::Expr(value);
        }
        if if_missing {
            self.error_at(
                "'??=' is only supported on map subscripts like map[key] ??= value",
                op_span,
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
            if self.at(TokenKind::Label) {
                let label = self.label();
                self.expect(TokenKind::Colon, "expected ':' after loop label");
                if self.at(TokenKind::While) {
                    statements.push(self.while_statement(Some(label)));
                } else if self.at(TokenKind::For) {
                    statements.push(self.for_statement(Some(label)));
                } else {
                    self.error("loop labels must precede a while or for loop");
                }
                if self.at(TokenKind::Semicolon) {
                    self.bump();
                }
                continue;
            } else if self.at(TokenKind::While) {
                statements.push(self.while_statement(None));
                if self.at(TokenKind::Semicolon) {
                    self.bump();
                }
                continue;
            } else if self.at(TokenKind::For) {
                statements.push(self.for_statement(None));
                if self.at(TokenKind::Semicolon) {
                    self.bump();
                }
                continue;
            } else if self.at(TokenKind::Let) || self.at(TokenKind::Var) {
                let mutable = self.at(TokenKind::Var);
                let let_start = self.bump().start;
                if !mutable && self.looks_like_let_else() {
                    let pattern = self.match_pattern();
                    self.expect(TokenKind::Equal, "expected '=' in let-else binding");
                    let value = self.expression_until(0, false, true, true);
                    let guards = self.binding_guards();
                    self.expect(TokenKind::Else, "expected 'else' in let-else binding");
                    let else_branch = self.block();
                    let span = Span::new(let_start, else_branch.span.end);
                    statements.push(Statement::LetElse {
                        pattern: Box::new(pattern),
                        value,
                        guards,
                        else_branch,
                        span,
                    });
                    if self.at(TokenKind::Semicolon) {
                        self.bump();
                    }
                    continue;
                }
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
                    let value = self.expression_until(0, false, true, true);
                    let guards = self.binding_guards();
                    self.expect(TokenKind::Else, "expected 'else' in let-else binding");
                    let else_branch = self.block();
                    let span = Span::new(let_start, else_branch.span.end);
                    statements.push(Statement::LetElse {
                        pattern: Box::new(pattern),
                        value,
                        guards,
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
                        guards: Vec::new(),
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
                if !self.line_break() && Self::is_assign_op(self.current().kind) {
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
