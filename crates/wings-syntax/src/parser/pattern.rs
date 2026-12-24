use super::*;

impl<'source, 'tokens> Parser<'source, 'tokens> {
    pub(super) fn match_pattern(&mut self) -> MatchPattern {
        if self.expression_depth >= 64 {
            if !self.expression_limit_reported {
                self.error("pattern nesting exceeds maximum depth");
                self.expression_limit_reported = true;
            }
            return MatchPattern::Wildcard(self.bump());
        }
        self.expression_depth += 1;
        let first = self.match_pattern_atom();
        let pattern = if self.at(TokenKind::Pipe) {
            let start = first.span().start;
            let mut patterns = vec![first];
            while self.at(TokenKind::Pipe) {
                self.bump();
                patterns.push(self.match_pattern_atom());
                if patterns.len() >= 64 {
                    if !self.expression_limit_reported {
                        self.error("or-pattern exceeds 64 alternatives");
                        self.expression_limit_reported = true;
                    }
                    break;
                }
            }
            let end = patterns.last().map_or(start, |p| p.span().end);
            MatchPattern::Or {
                patterns,
                span: Span::new(start, end),
            }
        } else {
            first
        };
        self.expression_depth -= 1;
        pattern
    }

    fn match_pattern_atom(&mut self) -> MatchPattern {
        let start = self.current().span.start;
        match self.current().kind {
            TokenKind::LessLess => self.byte_pattern(),
            TokenKind::Identifier
                if &self.text[self.current().span.start..self.current().span.end] == "_" =>
            {
                MatchPattern::Wildcard(self.bump())
            }
            TokenKind::Identifier if self.next_is(TokenKind::ColonColon) => {
                let enum_name = self.applied_name();
                self.expect(TokenKind::ColonColon, "expected '::' before variant");
                let variant = self.name();
                let (args, end) = if self.at(TokenKind::LeftParen) && !self.line_break() {
                    self.bump();
                    if self.at(TokenKind::RightParen) {
                        let end = self.bump().end;
                        (EnumPatternArgs::Tuple(Vec::new()), end)
                    } else if self.at(TokenKind::Identifier) && self.next_is(TokenKind::Colon) {
                        let mut named = Vec::new();
                        while !self.at(TokenKind::RightParen) && !self.boundary() {
                            let prev = self.cursor;
                            let field = self.name();
                            let binding = if self.at(TokenKind::Colon) {
                                self.bump();
                                self.match_pattern()
                            } else {
                                MatchPattern::Binding(field.clone())
                            };
                            named.push((field, binding));
                            if self.at(TokenKind::Comma)
                                || (!self.at(TokenKind::RightParen) && self.cursor == prev)
                            {
                                self.bump();
                            } else if !self.at(TokenKind::RightParen) {
                                self.error("expected ',' or ')' after enum pattern field");
                                break;
                            }
                        }
                        let end = self
                            .expect(TokenKind::RightParen, "expected ')' after enum pattern")
                            .end;
                        (EnumPatternArgs::Named(named), end)
                    } else {
                        let mut bindings = Vec::new();
                        while !self.at(TokenKind::RightParen) && !self.boundary() {
                            let prev = self.cursor;
                            bindings.push(self.match_pattern());
                            if self.at(TokenKind::Comma)
                                || (!self.at(TokenKind::RightParen) && self.cursor == prev)
                            {
                                self.bump();
                            } else if !self.at(TokenKind::RightParen) {
                                self.error("expected ',' or ')' after enum pattern binding");
                                break;
                            }
                        }
                        let end = self
                            .expect(TokenKind::RightParen, "expected ')' after enum pattern")
                            .end;
                        (EnumPatternArgs::Tuple(bindings), end)
                    }
                } else {
                    (EnumPatternArgs::Unit, variant.span.end)
                };
                MatchPattern::EnumVariant {
                    enum_name,
                    variant,
                    args,
                    span: Span::new(start, end),
                }
            }
            TokenKind::LeftParen => {
                self.bump();
                if self.at(TokenKind::RightParen) {
                    let end = self.bump().end;
                    self.error_at(
                        "empty tuple pattern is not supported",
                        Span::new(start, end),
                    );
                    return MatchPattern::Wildcard(Span::new(start, end));
                }
                let first = self.match_pattern();
                if !self.at(TokenKind::Comma) {
                    self.expect(TokenKind::RightParen, "expected ')' after pattern");
                    return first;
                }
                let mut elements = vec![first];
                while self.at(TokenKind::Comma) {
                    self.bump();
                    if self.at(TokenKind::RightParen) {
                        break;
                    }
                    elements.push(self.match_pattern());
                }
                let end = self
                    .expect(TokenKind::RightParen, "expected ')' after tuple pattern")
                    .end;
                let span = Span::new(start, end);
                if !(2..=MAX_TUPLE_ELEMENTS).contains(&elements.len()) {
                    self.error_at("tuples require 2 to 16 elements", span);
                }
                MatchPattern::Tuple { elements, span }
            }
            TokenKind::Identifier if self.next_is(TokenKind::LeftBrace) => {
                let name = self.applied_name();
                self.bump();
                let mut fields = Vec::new();
                while !self.at(TokenKind::RightBrace) && !self.boundary() {
                    let prev = self.cursor;
                    if self.at(TokenKind::DotDot) {
                        self.bump();
                        if self.at(TokenKind::Comma) {
                            self.bump();
                        }
                        break;
                    }
                    let field = self.name();
                    let binding = if self.at(TokenKind::Colon) {
                        self.bump();
                        self.match_pattern()
                    } else {
                        MatchPattern::Binding(field.clone())
                    };
                    fields.push((field, binding));
                    if self.at(TokenKind::Comma)
                        || (!self.at(TokenKind::RightBrace) && self.cursor == prev)
                    {
                        self.bump();
                    } else if !self.at(TokenKind::RightBrace) {
                        self.error("expected ',' or '}' after struct pattern field");
                        break;
                    }
                }
                let end = self
                    .expect(TokenKind::RightBrace, "expected '}' after struct pattern")
                    .end;
                MatchPattern::Struct {
                    name,
                    fields,
                    span: Span::new(start, end),
                }
            }
            TokenKind::DotDot | TokenKind::DotDotEqual => {
                let inclusive = self.at(TokenKind::DotDotEqual);
                let op_span = self.bump();
                if let Some(end_bound) = self.int_pattern_bound() {
                    let span = Span::new(op_span.start, end_bound.span().end);
                    MatchPattern::IntRange {
                        start: None,
                        end: Some(end_bound),
                        inclusive,
                        span,
                    }
                } else {
                    self.error_at(
                        "range pattern requires at least one integer or constant bound",
                        op_span,
                    );
                    MatchPattern::Wildcard(op_span)
                }
            }
            TokenKind::Identifier => {
                let name = self.name();
                if is_upper_snake_case(&name.text) {
                    self.maybe_int_range(
                        IntPatternBound::Const(name.clone()),
                        MatchPattern::Const(name),
                    )
                } else {
                    MatchPattern::Binding(name)
                }
            }
            TokenKind::True | TokenKind::False => {
                let val = self.at(TokenKind::True);
                MatchPattern::Boolean(val, self.bump())
            }
            TokenKind::Null => MatchPattern::Null(self.bump()),
            TokenKind::Integer => {
                let span = self.bump();
                match self.integer(&self.text[span.start..span.end], span) {
                    ExprKind::Integer(v) => self.maybe_int_range(
                        IntPatternBound::Literal(v, span),
                        MatchPattern::Integer(v, span),
                    ),
                    _ => MatchPattern::Wildcard(span),
                }
            }
            TokenKind::Float => {
                let span = self.bump();
                match self.float(&self.text[span.start..span.end], span) {
                    ExprKind::Float(value) => MatchPattern::Float(value, span),
                    _ => MatchPattern::Wildcard(span),
                }
            }
            TokenKind::Minus if self.next_is(TokenKind::Integer) => {
                let minus = self.bump();
                let num = self.bump();
                let span = Span::new(minus.start, num.end);
                match self.integer(&format!("-{}", &self.text[num.start..num.end]), span) {
                    ExprKind::Integer(v) => self.maybe_int_range(
                        IntPatternBound::Literal(v, span),
                        MatchPattern::Integer(v, span),
                    ),
                    _ => MatchPattern::Wildcard(span),
                }
            }
            TokenKind::Minus if self.next_is(TokenKind::Float) => {
                let minus = self.bump();
                let num = self.bump();
                let span = Span::new(minus.start, num.end);
                match self.float(&format!("-{}", &self.text[num.start..num.end]), span) {
                    ExprKind::Float(value) => MatchPattern::Float(value, span),
                    _ => MatchPattern::Wildcard(span),
                }
            }
            TokenKind::String => {
                let span = self.bump();
                match crate::string::decode(&self.text[span.start..span.end]) {
                    Ok(s) => MatchPattern::String(s, span),
                    Err(msg) => {
                        let already_reported = self
                            .diagnostics
                            .iter()
                            .any(|d| d.code == "S005" && d.span == span);
                        if !already_reported && self.diagnostics.len() < MAX_DIAGNOSTICS {
                            self.diagnostics.push(Diagnostic::error("S005", msg, span));
                        }
                        MatchPattern::Wildcard(span)
                    }
                }
            }
            TokenKind::LeftBracket => {
                self.bump();
                if self.at(TokenKind::RightBracket) {
                    let end = self.bump().end;
                    MatchPattern::EmptyList(Span::new(start, end))
                } else {
                    let mut elements = Vec::new();
                    let mut tail: Option<MatchPattern> = None;
                    while !self.at(TokenKind::RightBracket) && !self.boundary() {
                        let prev = self.cursor;
                        if self.at(TokenKind::DotDot) {
                            self.bump();
                            tail = Some(self.match_pattern());
                            if self.at(TokenKind::Comma) {
                                self.bump();
                            }
                            break;
                        }
                        elements.push(self.match_pattern());
                        if self.at(TokenKind::Comma) {
                            self.bump();
                        } else if !self.at(TokenKind::RightBracket) {
                            if self.cursor == prev {
                                self.bump();
                            }
                            self.error("expected ',' or ']' in list pattern");
                            break;
                        }
                    }
                    let end = self
                        .expect(TokenKind::RightBracket, "expected ']' after list pattern")
                        .end;
                    if elements.is_empty() {
                        if let Some(t) = tail {
                            t
                        } else {
                            MatchPattern::EmptyList(Span::new(start, end))
                        }
                    } else {
                        let mut acc = tail.unwrap_or(MatchPattern::EmptyList(Span::new(end, end)));
                        for (idx, elem) in elements.into_iter().enumerate().rev() {
                            let cons_start = if idx == 0 { start } else { elem.span().start };
                            acc = MatchPattern::ConsList {
                                head: Box::new(elem),
                                tail: Box::new(acc),
                                span: Span::new(cons_start, end),
                            };
                        }
                        acc
                    }
                }
            }
            _ => {
                self.error("expected a match pattern ('_', literal, '[]', or '[head, ..tail]')");
                let span = self.bump();
                MatchPattern::Wildcard(span)
            }
        }
    }

    fn int_pattern_bound(&mut self) -> Option<IntPatternBound> {
        match self.current().kind {
            TokenKind::Integer => {
                let span = self.bump();
                match self.integer(&self.text[span.start..span.end], span) {
                    ExprKind::Integer(v) => Some(IntPatternBound::Literal(v, span)),
                    _ => None,
                }
            }
            TokenKind::Minus if self.next_is(TokenKind::Integer) => {
                let minus = self.bump();
                let num = self.bump();
                let span = Span::new(minus.start, num.end);
                match self.integer(&format!("-{}", &self.text[num.start..num.end]), span) {
                    ExprKind::Integer(v) => Some(IntPatternBound::Literal(v, span)),
                    _ => None,
                }
            }
            TokenKind::Identifier if is_upper_snake_case(self.current_text()) => {
                Some(IntPatternBound::Const(self.name()))
            }
            _ => None,
        }
    }

    fn maybe_int_range(
        &mut self,
        start_bound: IntPatternBound,
        fallback: MatchPattern,
    ) -> MatchPattern {
        if !self.at(TokenKind::DotDot) && !self.at(TokenKind::DotDotEqual) {
            return fallback;
        }
        let inclusive = self.at(TokenKind::DotDotEqual);
        let op_span = self.bump();
        if let Some(end_bound) = self.int_pattern_bound() {
            let span = Span::new(start_bound.span().start, end_bound.span().end);
            MatchPattern::IntRange {
                start: Some(start_bound),
                end: Some(end_bound),
                inclusive,
                span,
            }
        } else if inclusive {
            self.error_at(
                "inclusive range pattern '..=' requires an upper bound",
                op_span,
            );
            MatchPattern::Wildcard(Span::new(start_bound.span().start, op_span.end))
        } else {
            let span = Span::new(start_bound.span().start, op_span.end);
            MatchPattern::IntRange {
                start: Some(start_bound),
                end: None,
                inclusive: false,
                span,
            }
        }
    }

    pub(super) fn match_expr(&mut self, start: usize) -> Expr {
        self.bump(); // 'match'
        let scrutinee = self.expression(0, true, false);
        self.match_body(start, scrutinee)
    }

    pub(super) fn match_body(&mut self, start: usize, scrutinee: Expr) -> Expr {
        self.expect(TokenKind::LeftBrace, "expected '{' after match scrutinee");
        let mut arms = Vec::new();
        while !self.at(TokenKind::RightBrace) && !self.boundary() {
            if self.at(TokenKind::Comma) || self.at(TokenKind::Semicolon) {
                self.bump();
                continue;
            }
            let arm_start = self.current().span.start;
            let previous = self.cursor;
            let pattern = self.match_pattern();
            let guard = if self.at(TokenKind::If) {
                self.bump();
                Some(self.expression(0, true, true))
            } else {
                None
            };
            let arrow = if self.at(TokenKind::Arrow) {
                self.error("expected '=>' after match pattern");
                self.bump()
            } else {
                self.expect(TokenKind::FatArrow, "expected '=>' after match pattern")
            };
            let body = if self.at(TokenKind::LeftBrace) {
                self.block()
            } else {
                let value = self.expression(0, false, true);
                if !self.line_break() && Self::is_assign_op(self.current().kind) {
                    let stmt = self.finish_assign(value);
                    let end = match &stmt {
                        Statement::Assign { value, .. } | Statement::MapAssign { value, .. } => {
                            value.span.end.max(arrow.end)
                        }
                        _ => arrow.end,
                    };
                    Block {
                        statements: vec![stmt],
                        tail: None,
                        span: Span::new(arrow.start, end),
                    }
                } else {
                    let end = value.span.end.max(arrow.end);
                    Block {
                        statements: Vec::new(),
                        tail: Some(Box::new(value)),
                        span: Span::new(arrow.start, end),
                    }
                }
            };
            let arm_span = Span::new(arm_start, body.span.end);
            arms.push(MatchArm {
                pattern,
                guard,
                body,
                span: arm_span,
            });
            if self.cursor == previous || self.expression_nodes > 256 {
                break;
            }
            if self.at(TokenKind::Comma) || self.at(TokenKind::Semicolon) {
                self.bump();
            } else if !self.line_break() && !self.at(TokenKind::RightBrace) {
                self.error("expected ',' or newline between match arms");
                break;
            }
        }
        let end = self
            .expect(TokenKind::RightBrace, "expected '}' after match arms")
            .end;
        Expr {
            kind: ExprKind::Match {
                scrutinee: Box::new(scrutinee),
                arms,
            },
            span: Span::new(start, end),
        }
    }
}
