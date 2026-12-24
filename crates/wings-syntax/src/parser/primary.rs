use super::*;

impl<'source, 'tokens> Parser<'source, 'tokens> {
    fn struct_init(&mut self, start: usize, name: Name) -> Expr {
        self.bump(); // '{'
        let mut base = None;
        let mut fields = Vec::new();
        while !self.at(TokenKind::RightBrace) && !self.boundary() {
            let previous = self.cursor;
            if self.at(TokenKind::DotDot) {
                self.bump();
                if base.is_some() {
                    self.error("duplicate '..' base in struct literal");
                }
                let expr = self.expression(0, true, true);
                if base.is_none() {
                    base = Some(Box::new(expr));
                }
            } else {
                if base.is_some() {
                    self.error("'..' base must be the last item in struct literal");
                }
                let field_name = self.name();
                let value = if self.at(TokenKind::Colon) {
                    self.bump();
                    self.expression(0, true, true)
                } else {
                    Expr {
                        span: field_name.span,
                        kind: ExprKind::Name(field_name.clone()),
                    }
                };
                fields.push((field_name, value));
            }
            if self.cursor == previous || self.expression_nodes > 256 {
                break;
            }
            if !self.at(TokenKind::Comma) {
                break;
            }
            self.bump();
        }
        let end = self
            .expect(TokenKind::RightBrace, "expected '}' after struct literal")
            .end;
        self.finish_object(name, base, fields, Span::new(start, end))
    }

    fn list_literal(&mut self, start: usize) -> Expr {
        self.bump();
        if self.at(TokenKind::For) {
            return self.comprehension(start);
        }
        let mut elements = Vec::new();
        let mut tail = None;
        while !self.at(TokenKind::RightBracket) && !self.boundary() {
            let previous = self.cursor;
            if self.at(TokenKind::DotDot) {
                self.bump();
                tail = Some(Box::new(self.expression(0, true, true)));
                if self.at(TokenKind::Comma) {
                    self.bump();
                }
                break;
            }
            elements.push(self.expression(0, true, true));
            if self.cursor == previous || self.expression_nodes > 256 {
                break;
            }
            if !self.at(TokenKind::Comma) {
                break;
            }
            self.bump();
        }
        let end = self
            .expect(TokenKind::RightBracket, "expected ']' after list literal")
            .end;
        Expr {
            kind: ExprKind::List { elements, tail },
            span: Span::new(start, end),
        }
    }

    fn map_literal(&mut self, start: usize) -> Expr {
        self.bump(); // '#{'
        let mut entries = Vec::new();
        while !self.at(TokenKind::RightBrace) && !self.boundary() {
            let previous = self.cursor;
            let key = self.expression(0, true, true);
            self.expect(TokenKind::Colon, "expected ':' after map entry key");
            let value = self.expression(0, true, true);
            entries.push((key, value));
            if self.cursor == previous || self.expression_nodes > 256 {
                break;
            }
            if !self.at(TokenKind::Comma) {
                break;
            }
            self.bump();
        }
        let end = self
            .expect(TokenKind::RightBrace, "expected '}' after map literal")
            .end;
        Expr {
            kind: ExprKind::Map(entries),
            span: Span::new(start, end),
        }
    }

    fn parse_fstring(&mut self, span: Span) -> ExprKind {
        let raw = &self.text[span.start..span.end];
        let segments = match crate::string::split_fstring(raw, span.start) {
            Ok(segments) => segments,
            Err((message, err_span)) => {
                let already_reported = self
                    .diagnostics
                    .iter()
                    .any(|d| d.code == "S005" && d.span == err_span);
                if !already_reported && self.diagnostics.len() < MAX_DIAGNOSTICS {
                    self.diagnostics
                        .push(Diagnostic::error("S005", message, err_span));
                }
                return ExprKind::Error;
            }
        };

        if segments.is_empty() {
            return ExprKind::String(String::new());
        }
        if let [RawSegment::Literal(lit)] = segments.as_slice() {
            return ExprKind::String(lit.clone());
        }

        let mut parts = Vec::with_capacity(segments.len());
        for segment in segments {
            match segment {
                RawSegment::Literal(lit) => parts.push(InterpolatedPart::Literal(lit)),
                RawSegment::Expr {
                    slice,
                    offset,
                    span: hole_span,
                } => {
                    let (mut sub_tokens, mut sub_diags) = crate::lex(slice);
                    for tok in &mut sub_tokens {
                        tok.span = Span::new(tok.span.start + offset, tok.span.end + offset);
                    }
                    for diag in &mut sub_diags {
                        diag.span = Span::new(diag.span.start + offset, diag.span.end + offset);
                        if self.diagnostics.len() < MAX_DIAGNOSTICS {
                            self.diagnostics.push(diag.clone());
                        }
                    }
                    let refs: Vec<&Token> = sub_tokens
                        .iter()
                        .filter(|tok| !tok.kind.is_trivia())
                        .collect();
                    let mut sub = Parser {
                        text: self.text,
                        tokens: &refs,
                        cursor: 0,
                        expression_nodes: self.expression_nodes,
                        expression_depth: self.expression_depth,
                        expression_limit_reported: self.expression_limit_reported,
                        block_depth: self.block_depth,
                        bracket_depth: 0,
                        pending_gt: None,
                        type_angle_depth: 0,
                        generic: std::mem::take(&mut self.generic),
                        lifted: std::mem::take(&mut self.lifted),
                        result: self.result.clone(),
                        diagnostics: Vec::new(),
                    };
                    let expr = sub.expression(0, true, true);
                    self.generic = std::mem::take(&mut sub.generic);
                    self.lifted = std::mem::take(&mut sub.lifted);
                    if !sub.at(TokenKind::Eof) {
                        sub.error_at("unexpected tokens after interpolated expression", hole_span);
                    }
                    self.expression_nodes = sub.expression_nodes;
                    self.expression_limit_reported |= sub.expression_limit_reported;
                    for diag in sub.diagnostics {
                        if self.diagnostics.len() < MAX_DIAGNOSTICS {
                            self.diagnostics.push(diag);
                        }
                    }
                    parts.push(InterpolatedPart::Expr(expr));
                }
            }
        }
        ExprKind::InterpolatedString(parts)
    }

    fn if_expr(&mut self) -> Expr {
        enum IfArmCond {
            Expr(Expr),
            Let(Box<super::stmt::BindingChain>),
        }
        // `else if` chains are collected iteratively and folded bottom-up:
        // direct recursion here would bypass `expression_depth` (only the
        // 256-node budget bounds these chains) and deep chains overflowed
        // the parser stack.
        let mut arms: Vec<(usize, IfArmCond, Block)> = Vec::new();
        let mut final_else: Option<Block> = None;
        loop {
            let arm_start = self.current().span.start;
            self.bump(); // 'if'
            let cond = if self.at(TokenKind::Let) {
                IfArmCond::Let(Box::new(self.binding_chain()))
            } else {
                IfArmCond::Expr(self.expression(0, true, false))
            };
            let then_branch = self.block();
            arms.push((arm_start, cond, then_branch));
            if !self.at(TokenKind::Else) {
                break;
            }
            self.bump(); // 'else'
            if self.at(TokenKind::If) {
                self.expression_nodes += 1;
                if self.expression_nodes > 256 {
                    if !self.expression_limit_reported {
                        self.error("expression exceeds the 256-node frontend limit");
                        self.expression_limit_reported = true;
                    }
                    let err_span = self.current().span;
                    self.recover_expression_tail();
                    final_else = Some(Block {
                        statements: Vec::new(),
                        tail: Some(Box::new(Expr {
                            kind: ExprKind::Error,
                            span: err_span,
                        })),
                        span: err_span,
                    });
                    break;
                }
                continue;
            }
            final_else = Some(self.block());
            break;
        }
        // The whole chain's end is the final `else` block's end, or the last
        // `then` branch when the chain has no `else`.
        let end = final_else.as_ref().map_or_else(
            || {
                arms.last()
                    .expect("if expression has at least one arm")
                    .2
                    .span
                    .end
            },
            |block| block.span.end,
        );
        let mut else_branch = final_else;
        while let Some((arm_start, cond, then_branch)) = arms.pop() {
            let span = Span::new(arm_start, end);
            let kind = match cond {
                IfArmCond::Expr(condition) => ExprKind::If {
                    condition: Box::new(condition),
                    then_branch,
                    else_branch,
                },
                IfArmCond::Let(chain) => chain.branch(then_branch, else_branch),
            };
            else_branch = Some(Block {
                statements: Vec::new(),
                tail: Some(Box::new(Expr { kind, span })),
                span,
            });
        }
        let Some(Expr { kind, span }) = else_branch.and_then(|block| block.tail.map(|tail| *tail))
        else {
            unreachable!("if expression always produces at least one arm");
        };
        Expr { kind, span }
    }

    pub(super) fn primary(&mut self, multiline: bool, allow_struct_init: bool) -> Expr {
        let start = self.current().span.start;
        let mut span = self.current().span;
        let kind = match self.current().kind {
            TokenKind::If => return self.if_expr(),
            TokenKind::Match => return self.match_expr(start),
            TokenKind::LeftBracket => return self.list_literal(start),
            TokenKind::HashLeftBrace => return self.map_literal(start),
            TokenKind::LessLess => return self.binary_literal(),
            TokenKind::SelfKw => {
                self.bump();
                ExprKind::SelfPid
            }
            TokenKind::Null => {
                self.bump();
                ExprKind::Null
            }
            TokenKind::Spawn => {
                self.bump();
                let actor = self.name();
                let (arguments, end) = if self.at(TokenKind::LeftParen) {
                    let (args, arg_span) = self.arguments(false);
                    (args, arg_span.end)
                } else {
                    let end = self
                        .expect(
                            TokenKind::LeftParen,
                            "expected '(' after actor name in 'spawn'",
                        )
                        .end;
                    (Vec::new(), end)
                };
                span = Span::new(start, end);
                ExprKind::Spawn { actor, arguments }
            }
            TokenKind::Integer => {
                self.bump();
                self.integer(&self.text[span.start..span.end], span)
            }
            TokenKind::Float => {
                self.bump();
                self.float(&self.text[span.start..span.end], span)
            }
            TokenKind::String => {
                self.bump();
                match crate::string::decode(&self.text[span.start..span.end]) {
                    Ok(value) => ExprKind::String(value),
                    Err(message) => {
                        let already_reported = self
                            .diagnostics
                            .iter()
                            .any(|d| d.code == "S005" && d.span == span);
                        if !already_reported && self.diagnostics.len() < MAX_DIAGNOSTICS {
                            self.diagnostics
                                .push(Diagnostic::error("S005", message, span));
                        }
                        ExprKind::Error
                    }
                }
            }
            TokenKind::FormatString => {
                self.bump();
                self.parse_fstring(span)
            }
            TokenKind::Bytes => {
                self.bump();
                match crate::string::decode_bytes(&self.text[span.start..span.end]) {
                    Ok(bytes) => ExprKind::Bytes(bytes),
                    Err(message) => {
                        let already_reported = self
                            .diagnostics
                            .iter()
                            .any(|d| d.code == "S005" && d.span == span);
                        if !already_reported && self.diagnostics.len() < MAX_DIAGNOSTICS {
                            self.diagnostics
                                .push(Diagnostic::error("S005", message, span));
                        }
                        ExprKind::Error
                    }
                }
            }
            TokenKind::Bang => {
                self.bump();
                let value = self.expression(12, multiline, allow_struct_init);
                span = Span::new(start, value.span.end);
                ExprKind::Not(Box::new(value))
            }
            TokenKind::Minus => {
                self.bump();
                if self.at(TokenKind::Integer) && !self.next_is(TokenKind::Dot) {
                    let number = self.bump();
                    span = Span::new(start, number.end);
                    self.integer(&format!("-{}", &self.text[number.start..number.end]), span)
                } else if self.at(TokenKind::Float) {
                    let number = self.bump();
                    span = Span::new(start, number.end);
                    self.float(&format!("-{}", &self.text[number.start..number.end]), span)
                } else {
                    let value = self.expression(12, multiline, allow_struct_init);
                    span = Span::new(start, value.span.end);
                    ExprKind::Negate(Box::new(value))
                }
            }
            TokenKind::True | TokenKind::False => {
                let value = self.at(TokenKind::True);
                self.bump();
                ExprKind::Boolean(value)
            }
            TokenKind::Break | TokenKind::Continue => {
                let keyword = self.current().kind;
                self.bump();
                let label = if self.at(TokenKind::Label) && !self.line_break() {
                    let label = self.label();
                    span = Span::new(start, label.span.end);
                    Some(label)
                } else {
                    None
                };
                if keyword == TokenKind::Break {
                    ExprKind::Break(label)
                } else {
                    ExprKind::Continue(label)
                }
            }
            TokenKind::Return => {
                self.bump();
                let ends_return = self.line_break()
                    || self.boundary()
                    || matches!(
                        self.current().kind,
                        TokenKind::Semicolon
                            | TokenKind::Comma
                            | TokenKind::RightParen
                            | TokenKind::RightBracket
                    );
                if ends_return {
                    ExprKind::Return(None)
                } else {
                    let value = self.expression(0, false, true);
                    span = Span::new(start, value.span.end);
                    ExprKind::Return(Some(Box::new(value)))
                }
            }
            TokenKind::Identifier => {
                let mut callee = self.applied_name();
                if self.at(TokenKind::ColonColon) && !self.line_break() {
                    self.bump();
                    // `null` is a hard keyword everywhere else but names the
                    // `json::null` constructor here, so the member position
                    // accepts it as a contextual identifier.
                    let mut method = if self.at(TokenKind::Null) {
                        let span = self.bump();
                        crate::ast::Name {
                            text: "null".to_owned(),
                            span,
                        }
                    } else {
                        self.name()
                    };
                    if callee.text == "json" && method.text == "decode" {
                        self.json_decoder(&mut callee, &mut method);
                    }
                    if self.at(TokenKind::LeftParen) && !self.line_break() {
                        let is_named = self
                            .tokens
                            .get(self.cursor + 1)
                            .is_some_and(|t| t.kind == TokenKind::Identifier)
                            && self
                                .tokens
                                .get(self.cursor + 2)
                                .is_some_and(|t| t.kind == TokenKind::Colon);
                        if is_named {
                            self.bump(); // '('
                            let mut fields = Vec::new();
                            while !self.at(TokenKind::RightParen) && !self.boundary() {
                                let prev = self.cursor;
                                let field_name = self.name();
                                let value = if self.at(TokenKind::Colon) {
                                    self.bump();
                                    self.expression(0, true, false)
                                } else {
                                    Expr {
                                        span: field_name.span,
                                        kind: ExprKind::Name(field_name.clone()),
                                    }
                                };
                                fields.push((field_name, value));
                                if self.at(TokenKind::Comma)
                                    || (!self.at(TokenKind::RightParen) && self.cursor == prev)
                                {
                                    self.bump();
                                } else if !self.at(TokenKind::RightParen) {
                                    self.error("expected ',' or ')' after named argument");
                                    break;
                                }
                            }
                            let close = self.expect(
                                TokenKind::RightParen,
                                "expected ')' after named arguments",
                            );
                            span = Span::new(start, close.end);
                            ExprKind::NamedStaticCall {
                                namespace: callee,
                                method,
                                fields,
                            }
                        } else {
                            let (arguments, close) = self.arguments(false);
                            span = Span::new(start, close.end);
                            ExprKind::StaticCall {
                                namespace: callee,
                                method,
                                arguments,
                            }
                        }
                    } else {
                        span = Span::new(start, method.span.end);
                        ExprKind::Path {
                            namespace: callee,
                            member: method,
                        }
                    }
                } else if self.at(TokenKind::LeftParen) && !self.line_break() {
                    if matches!(callee.text.as_str(), "hostcall_async" | "native_async") {
                        return self.hostcall_async_call(start, callee.text == "native_async");
                    }
                    let (arguments, close) = self.arguments(false);
                    span = Span::new(start, close.end);
                    self.local_call(callee, arguments)
                } else if allow_struct_init
                    && self.at(TokenKind::LeftBrace)
                    && !self.line_break()
                    && (callee.text == "json"
                        || callee
                            .text
                            .as_bytes()
                            .first()
                            .is_some_and(u8::is_ascii_uppercase))
                {
                    return self.struct_init(start, callee);
                } else {
                    ExprKind::Name(callee)
                }
            }
            TokenKind::LeftParen => return self.parenthesized(),
            _ => {
                self.error("expected an expression");
                if !self.boundary()
                    && !matches!(
                        self.current().kind,
                        TokenKind::RightParen
                            | TokenKind::RightBracket
                            | TokenKind::Semicolon
                            | TokenKind::Comma
                    )
                {
                    self.bump();
                }
                ExprKind::Error
            }
        };
        Expr { kind, span }
    }

    pub(super) fn float(&mut self, text: &str, span: Span) -> ExprKind {
        let cleaned: String = text.chars().filter(|&ch| ch != '_').collect();
        match cleaned.parse::<f64>() {
            Ok(value) if value.is_finite() => ExprKind::Float(value),
            _ => {
                if self.diagnostics.len() < MAX_DIAGNOSTICS {
                    self.diagnostics.push(Diagnostic::error(
                        "S004",
                        "float literal is outside the finite 64-bit range",
                        span,
                    ));
                }
                ExprKind::Error
            }
        }
    }

    pub(super) fn integer(&mut self, text: &str, span: Span) -> ExprKind {
        let (digits, multiplier, kind): (&str, i64, u8) =
            if let Some(prefix) = text.strip_suffix("KiB") {
                (prefix, 1_024, 2)
            } else if let Some(prefix) = text.strip_suffix("MiB") {
                (prefix, 1_048_576, 2)
            } else if let Some(prefix) = text.strip_suffix("ms") {
                (prefix, 1, 1)
            } else if let Some(prefix) = text.strip_suffix('s') {
                (prefix, 1_000, 1)
            } else if let Some(prefix) = text.strip_suffix('m') {
                (prefix, 60_000, 1)
            } else if let Some(prefix) = text.strip_suffix('h') {
                (prefix, 3_600_000, 1)
            } else {
                (text, 1, 0)
            };
        let parsed = if digits.contains('_') {
            let cleaned: String = digits.chars().filter(|&ch| ch != '_').collect();
            cleaned.parse::<i64>()
        } else {
            digits.parse::<i64>()
        };
        match parsed.ok().and_then(|v| v.checked_mul(multiplier)) {
            Some(value) if kind == 1 => ExprKind::Duration(value),
            Some(value) if kind == 2 => ExprKind::Size(value),
            Some(value) => ExprKind::Integer(value),
            None => {
                if self.diagnostics.len() < MAX_DIAGNOSTICS {
                    let message = match kind {
                        1 => "duration literal is outside the signed 64-bit millisecond range",
                        2 => "size literal is outside the signed 64-bit byte range",
                        _ => "integer literal is outside the signed 64-bit range",
                    };
                    self.diagnostics
                        .push(Diagnostic::error("S004", message, span));
                }
                ExprKind::Error
            }
        }
    }
}
