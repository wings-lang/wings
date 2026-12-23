use super::*;

impl<'source, 'tokens> Parser<'source, 'tokens> {
    pub(super) fn arguments(&mut self, closures: bool) -> (Vec<Expr>, Span) {
        self.bump();
        let mut arguments = Vec::new();
        while !self.at(TokenKind::RightParen) && !self.boundary() {
            let previous = self.cursor;
            let argument = if self.at(TokenKind::Identifier) && self.next_is(TokenKind::Colon) {
                let label = self.name();
                self.bump();
                let value = self.expression(0, true, true);
                Expr {
                    span: Span::new(label.span.start, value.span.end),
                    kind: ExprKind::Argument {
                        label: Some(label),
                        slot: usize::MAX,
                        value: Box::new(value),
                    },
                }
            } else if self.at(TokenKind::Pipe) {
                self.inline_closure()
            } else {
                let value = self.expression(0, true, true);
                if closures {
                    self.closure_argument(value)
                } else {
                    value
                }
            };
            arguments.push(argument);
            if self.cursor == previous || self.expression_nodes > 256 {
                break;
            }
            if !self.at(TokenKind::Comma) {
                break;
            }
            self.bump();
        }
        let end = self.expect(TokenKind::RightParen, "expected ')' after arguments");
        (arguments, end)
    }

    pub(super) fn send_after_call(&mut self, receiver: Expr, start: usize) -> Expr {
        self.bump(); // '('
        let delay = self.expression(0, true, true);
        self.expect(TokenKind::Comma, "expected ',' after delay in send_after");
        let message = self.name();
        let arguments = if self.at(TokenKind::LeftParen) && !self.line_break() {
            self.arguments(false).0
        } else {
            Vec::new()
        };
        if self.at(TokenKind::Comma) {
            self.bump();
        }
        let close = self.expect(
            TokenKind::RightParen,
            "expected ')' after send_after arguments",
        );
        Expr {
            kind: ExprKind::SendAfter {
                target: Box::new(receiver),
                delay: Box::new(delay),
                message,
                arguments,
            },
            span: Span::new(start, close.end),
        }
    }

    fn tell_call(&mut self, receiver: Expr, start: usize) -> Expr {
        self.bump(); // '('
        let message = self.name();
        let arguments = if self.at(TokenKind::LeftParen) && !self.line_break() {
            self.arguments(false).0
        } else {
            Vec::new()
        };
        if self.at(TokenKind::Comma) {
            self.bump();
        }
        let close = self.expect(TokenKind::RightParen, "expected ')' after tell arguments");
        Expr {
            kind: ExprKind::Send {
                target: Box::new(receiver),
                message,
                arguments,
            },
            span: Span::new(start, close.end),
        }
    }

    pub(super) fn hostcall_async_call(&mut self, start: usize, native: bool) -> Expr {
        self.bump(); // '('
        let first = self.expression(0, true, true);
        let (capability, payload) = if native {
            let ExprKind::StaticCall { namespace, .. } = &first.kind else {
                self.error_at(
                    "native_async expects library::function(arguments)",
                    first.span,
                );
                return first;
            };
            let capability = Expr {
                kind: ExprKind::String(format!("native.{}", namespace.text)),
                span: namespace.span,
            };
            (capability, first)
        } else {
            self.expect(
                TokenKind::Comma,
                "expected ',' after capability in hostcall_async",
            );
            (first, self.expression(0, true, true))
        };
        self.expect(
            TokenKind::Comma,
            "expected ',' after payload in hostcall_async",
        );
        let timeout = self.expression(0, true, true);
        let mut then: Option<(Name, Vec<Expr>)> = None;
        while self.at(TokenKind::Comma) && !self.boundary() {
            self.bump();
            if self.at(TokenKind::RightParen) {
                break;
            }
            if self.at(TokenKind::Identifier) && self.next_is(TokenKind::Colon) {
                let label = self.name();
                self.bump(); // ':'
                match label.text.as_str() {
                    "then" => {
                        if then.is_some() {
                            self.error_at(
                                "duplicate 'then' argument in hostcall_async",
                                label.span,
                            );
                        }
                        then = Some(self.callback());
                    }
                    _ => {
                        self.error_at("unknown hostcall_async option; expected 'then'", label.span);
                        self.expression(0, true, true);
                    }
                }
            } else {
                self.error("hostcall_async options must be named ('then:')");
                self.expression(0, true, true);
            }
        }
        let close = self.expect(
            TokenKind::RightParen,
            "expected ')' after hostcall_async arguments",
        );
        let span = Span::new(start, close.end);
        let (then, then_args) = then.unwrap_or_else(|| {
            self.error_at("hostcall_async requires 'then: <reply_handler>'", span);
            (
                Name {
                    text: String::new(),
                    span,
                },
                Vec::new(),
            )
        });
        Expr {
            kind: ExprKind::HostcallAsync {
                native,
                capability: Box::new(capability),
                payload: Box::new(payload),
                timeout: Box::new(timeout),
                then,
                then_args,
            },
            span,
        }
    }

    fn monitor_call(&mut self, receiver: Expr, start: usize) -> Expr {
        self.bump(); // '('
        let handler = self.name();
        if self.at(TokenKind::Comma) {
            self.bump();
        }
        let close = self.expect(TokenKind::RightParen, "expected ')' after monitor handler");
        Expr {
            kind: ExprKind::Monitor {
                target: Box::new(receiver),
                handler,
            },
            span: Span::new(start, close.end),
        }
    }

    fn ask_call(&mut self, receiver: Expr) -> Expr {
        let start = receiver.span.start;
        self.bump(); // '('
        let message = self.name();
        let arguments = if self.at(TokenKind::LeftParen) && !self.line_break() {
            self.arguments(false).0
        } else {
            Vec::new()
        };
        let mut timeout: Option<Expr> = None;
        let mut then: Option<(Name, Vec<Expr>)> = None;
        while self.at(TokenKind::Comma) && !self.boundary() {
            self.bump();
            if self.at(TokenKind::RightParen) {
                break;
            }
            if self.at(TokenKind::Identifier) && self.next_is(TokenKind::Colon) {
                let label = self.name();
                self.bump(); // ':'
                match label.text.as_str() {
                    "timeout" => {
                        if timeout.is_some() {
                            self.error_at("duplicate 'timeout' argument in ask", label.span);
                        }
                        timeout = Some(self.expression(0, true, true));
                    }
                    "then" => {
                        if then.is_some() {
                            self.error_at("duplicate 'then' argument in ask", label.span);
                        }
                        then = Some(self.callback());
                    }
                    _ => {
                        self.error_at(
                            "unknown ask option; expected 'timeout' or 'then'",
                            label.span,
                        );
                        self.expression(0, true, true);
                    }
                }
            } else {
                self.error("ask options must be named ('timeout:' or 'then:')");
                self.expression(0, true, true);
            }
        }
        let close = self.expect(TokenKind::RightParen, "expected ')' after ask arguments");
        let mut span = Span::new(start, close.end);
        if self.at(TokenKind::Identifier)
            && &self.text[self.current().span.start..self.current().span.end] == "then"
        {
            let keyword = self.bump();
            if then.is_some() {
                self.error_at("cannot combine 'then:' and a trailing reply match", keyword);
            }
            let (handler, end) = self.reply_match(keyword);
            then = Some((handler, Vec::new()));
            span.end = end;
        }
        let timeout = timeout.unwrap_or_else(|| {
            self.error_at("ask requires 'timeout: <ms>'", span);
            Expr {
                kind: ExprKind::Error,
                span,
            }
        });
        let (then, then_args) = then.unwrap_or_else(|| {
            self.error_at("ask requires 'then: <reply_handler>'", span);
            (
                Name {
                    text: String::new(),
                    span,
                },
                Vec::new(),
            )
        });
        Expr {
            kind: ExprKind::Ask {
                target: Box::new(receiver),
                message,
                arguments,
                timeout: Box::new(timeout),
                then,
                then_args,
            },
            span,
        }
    }

    pub(super) fn expression(
        &mut self,
        minimum: u8,
        multiline: bool,
        allow_struct_init: bool,
    ) -> Expr {
        self.expression_until(minimum, multiline, allow_struct_init, false)
    }

    pub(super) fn expression_until(
        &mut self,
        minimum: u8,
        multiline: bool,
        allow_struct_init: bool,
        stop_at_and: bool,
    ) -> Expr {
        // The work-limit diagnostic fires once per statement: after recovery
        // consumes the tail, every enclosing frame re-hits the same budget
        // while unwinding, and re-reporting would bury the real error under
        // copies of itself. Silent error nodes still let the structural
        // parser consume brackets the first recovery deliberately left alone.
        if self.expression_depth >= 64 {
            let span = self.current().span;
            if !self.expression_limit_reported {
                self.expression_limit_reported = true;
                self.error("expression nesting exceeds the 64-level frontend limit");
                self.recover_expression_tail();
            }
            return Expr {
                kind: ExprKind::Error,
                span,
            };
        }
        self.expression_nodes += 1;
        if self.expression_nodes > 256 {
            let span = self.current().span;
            if !self.expression_limit_reported {
                self.expression_limit_reported = true;
                self.error("expression exceeds the 256-node frontend limit");
                self.recover_expression_tail();
            }
            return Expr {
                kind: ExprKind::Error,
                span,
            };
        }
        self.expression_depth += 1;
        let mut left = self.primary(multiline, allow_struct_init);
        let mut saw_comparison = false;
        loop {
            if self.expression_nodes > 256 || (!multiline && self.line_break()) {
                break;
            }
            if self.at(TokenKind::LeftBracket) {
                let open = self.bump();
                if self.at(TokenKind::DotDot) {
                    self.bump();
                    if self.at(TokenKind::RightBracket) {
                        let close = self.bump();
                        self.error_at(
                            "unbounded slice '[..]' is not supported",
                            Span::new(open.start, close.end),
                        );
                        left = Expr {
                            span: Span::new(left.span.start, close.end),
                            kind: ExprKind::Error,
                        };
                    } else {
                        let end = self.expression(0, true, true);
                        let close =
                            self.expect(TokenKind::RightBracket, "expected ']' after slice");
                        left = Expr {
                            span: Span::new(left.span.start, close.end),
                            kind: ExprKind::Slice {
                                receiver: Box::new(left),
                                start: None,
                                end: Some(Box::new(end)),
                            },
                        };
                    }
                    self.expression_nodes += 1;
                    continue;
                }
                if self.at(TokenKind::DotDotEqual) {
                    let dots = self.bump();
                    if !self.at(TokenKind::RightBracket) && !self.boundary() {
                        let _ = self.expression(0, true, true);
                    }
                    let close = self.expect(TokenKind::RightBracket, "expected ']' after slice");
                    self.error_at(
                        "inclusive range slice '..=' is not supported; use half-open '..'",
                        Span::new(dots.start, close.end),
                    );
                    left = Expr {
                        span: Span::new(left.span.start, close.end),
                        kind: ExprKind::Error,
                    };
                    self.expression_nodes += 1;
                    continue;
                }
                let first = self.expression(0, true, true);
                if self.at(TokenKind::DotDot) {
                    self.bump();
                    let end = if self.at(TokenKind::RightBracket) {
                        None
                    } else {
                        Some(Box::new(self.expression(0, true, true)))
                    };
                    let close = self.expect(TokenKind::RightBracket, "expected ']' after slice");
                    left = Expr {
                        span: Span::new(left.span.start, close.end),
                        kind: ExprKind::Slice {
                            receiver: Box::new(left),
                            start: Some(Box::new(first)),
                            end,
                        },
                    };
                    self.expression_nodes += 1;
                    continue;
                }
                if self.at(TokenKind::DotDotEqual) {
                    let dots = self.bump();
                    if !self.at(TokenKind::RightBracket) && !self.boundary() {
                        let _ = self.expression(0, true, true);
                    }
                    let close = self.expect(TokenKind::RightBracket, "expected ']' after slice");
                    self.error_at(
                        "inclusive range slice '..=' is not supported; use half-open '..'",
                        Span::new(dots.start, close.end),
                    );
                    left = Expr {
                        span: Span::new(left.span.start, close.end),
                        kind: ExprKind::Error,
                    };
                    self.expression_nodes += 1;
                    continue;
                }
                let close = self.expect(TokenKind::RightBracket, "expected ']' after subscript");
                left = Expr {
                    span: Span::new(left.span.start, close.end),
                    kind: ExprKind::MethodCall {
                        receiver: Box::new(left),
                        method: Name {
                            text: "$index".into(),
                            span: open,
                        },
                        arguments: vec![first],
                    },
                };
                self.expression_nodes += 1;
                continue;
            }
            if self.at(TokenKind::Question) && self.next_is(TokenKind::Dot) {
                left = self.optional_access(left);
                self.expression_nodes += 1;
                continue;
            }
            if self.at(TokenKind::Question) {
                left = self.propagate(left);
                self.expression_nodes += 4;
                continue;
            }
            if self.at(TokenKind::Dot) {
                self.bump();
                let name = self.name();
                if self.at(TokenKind::LeftParen) && !self.line_break() {
                    if name.text == "ask" {
                        left = self.ask_call(left);
                    } else if name.text == "tell" {
                        let start = left.span.start;
                        left = self.tell_call(left, start);
                    } else if name.text == "send_after" {
                        let start = left.span.start;
                        left = self.send_after_call(left, start);
                    } else if name.text == "monitor" {
                        let start = left.span.start;
                        left = self.monitor_call(left, start);
                    } else {
                        let closures = matches!(
                            name.text.as_str(),
                            "map" | "filter" | "fold" | "find" | "any" | "all"
                        );
                        let (arguments, close) = self.arguments(closures);
                        let span = Span::new(left.span.start, close.end);
                        left = Expr {
                            kind: ExprKind::MethodCall {
                                receiver: Box::new(left),
                                method: name,
                                arguments,
                            },
                            span,
                        };
                    }
                } else {
                    let span = Span::new(left.span.start, name.span.end);
                    left = Expr {
                        kind: ExprKind::Field {
                            value: Box::new(left),
                            name,
                        },
                        span,
                    };
                }
                self.expression_nodes += 1;
                continue;
            }
            if self.at(TokenKind::PipeGreater) {
                if 1 < minimum {
                    break;
                }
                self.bump();
                let right = self.expression_until(2, multiline, allow_struct_init, stop_at_and);
                let span = Span::new(left.span.start, right.span.end);
                left = match right.kind {
                    ExprKind::Name(callee) => Expr {
                        kind: ExprKind::Call {
                            callee,
                            arguments: vec![left],
                        },
                        span,
                    },
                    ExprKind::Call {
                        callee,
                        mut arguments,
                    } => {
                        arguments.insert(0, left);
                        Expr {
                            kind: ExprKind::Call { callee, arguments },
                            span,
                        }
                    }
                    ExprKind::Error => Expr {
                        kind: ExprKind::Error,
                        span,
                    },
                    _ => {
                        self.error_at("expected function name or call after '|>'", right.span);
                        Expr {
                            kind: ExprKind::Error,
                            span,
                        }
                    }
                };
                continue;
            }
            let (operator, precedence) = match self.current().kind {
                TokenKind::QuestionQuestion => (BinaryOperator::Coalesce, 2),
                TokenKind::OrOr => (BinaryOperator::Or, 3),
                TokenKind::AndAnd if stop_at_and => break,
                TokenKind::AndAnd => (BinaryOperator::And, 4),
                TokenKind::EqualEqual => (BinaryOperator::Equal, 5),
                TokenKind::NotEqual => (BinaryOperator::NotEqual, 5),
                TokenKind::Less => (BinaryOperator::Less, 5),
                TokenKind::LessEqual => (BinaryOperator::LessEqual, 5),
                TokenKind::Greater => (BinaryOperator::Greater, 5),
                TokenKind::GreaterEqual => (BinaryOperator::GreaterEqual, 5),
                TokenKind::Pipe => (BinaryOperator::BitOr, 6),
                TokenKind::Caret => (BinaryOperator::BitXor, 7),
                TokenKind::Ampersand => (BinaryOperator::BitAnd, 8),
                TokenKind::LessLess => (BinaryOperator::Shl, 9),
                TokenKind::GreaterGreater => (BinaryOperator::Shr, 9),
                TokenKind::Plus => (BinaryOperator::Add, 10),
                TokenKind::Minus => (BinaryOperator::Subtract, 10),
                TokenKind::Star => (BinaryOperator::Multiply, 11),
                TokenKind::Slash => (BinaryOperator::Divide, 11),
                TokenKind::Percent => (BinaryOperator::Remainder, 11),
                _ => break,
            };
            if precedence < minimum {
                break;
            }
            let op_span = self.bump();
            if precedence == 5 {
                if saw_comparison {
                    self.error_at("chained comparison operators are not allowed", op_span);
                }
                saw_comparison = true;
            } else if precedence < 5 {
                saw_comparison = false;
            }
            let right =
                self.expression_until(precedence + 1, multiline, allow_struct_init, stop_at_and);
            let span = Span::new(left.span.start, right.span.end);
            left = Expr {
                kind: ExprKind::Binary {
                    operator,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                span,
            };
        }
        self.expression_depth -= 1;
        left
    }
}
