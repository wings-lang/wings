use super::*;

impl<'source, 'tokens> Parser<'source, 'tokens> {
    pub(super) fn is_supervisor_start(&self) -> bool {
        self.at(TokenKind::Identifier)
            && self.next_is(TokenKind::Identifier)
            && self.current_text() == crate::SUPERVISOR_MODIFIER
    }

    pub(super) fn current_text(&self) -> &'source str {
        let span = self.current().span;
        &self.text[span.start..span.end]
    }

    pub(super) fn supervisor(&mut self) -> Supervisor {
        let start = self.bump().start; // contextual 'supervisor'
        let name = self.name();
        let parameters = self.parameter_list();
        self.expect(TokenKind::LeftBrace, "expected '{' after supervisor name");

        let mut strategy = None;
        let mut max_restarts = None;
        let mut within = None;
        let mut children = Vec::new();

        while !matches!(
            self.current().kind,
            TokenKind::RightBrace | TokenKind::Actor | TokenKind::Eof
        ) && !self.is_supervisor_start()
        {
            if self.at(TokenKind::Semicolon) || self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            if !self.at(TokenKind::Identifier) {
                self.error(
                    "expected 'strategy', 'max_restarts', 'within' or 'child' inside supervisor",
                );
                self.bump();
                continue;
            }
            let entry_span = self.current().span;
            match self.current_text() {
                "strategy" => {
                    self.bump();
                    self.expect(TokenKind::Colon, "expected ':' after 'strategy'");
                    let value = self.name();
                    if strategy.is_some() {
                        self.error_at("duplicate 'strategy' in supervisor", entry_span);
                    } else {
                        strategy = Some(value);
                    }
                    self.supervisor_entry_sep();
                }
                "max_restarts" => {
                    self.bump();
                    self.expect(TokenKind::Colon, "expected ':' after 'max_restarts'");
                    let expr = self.expression(0, true, false);
                    if max_restarts.is_some() {
                        self.error_at("duplicate 'max_restarts' in supervisor", entry_span);
                    } else {
                        max_restarts = Some((entry_span, expr));
                    }
                    self.supervisor_entry_sep();
                }
                "within" => {
                    self.bump();
                    self.expect(TokenKind::Colon, "expected ':' after 'within'");
                    let expr = self.expression(0, true, false);
                    if within.is_some() {
                        self.error_at("duplicate 'within' in supervisor", entry_span);
                    } else {
                        within = Some((entry_span, expr));
                    }
                    self.supervisor_entry_sep();
                }
                "child" => {
                    let child_start = self.bump().start;
                    let child_name = self.name();
                    self.expect(TokenKind::Colon, "expected ':' after child name");
                    let actor = self.name();
                    let (arguments, mut child_end) = if self.at(TokenKind::LeftParen) {
                        let (args, close) = self.arguments(false);
                        (args, close.end)
                    } else {
                        self.error("expected '(' after child actor name");
                        (Vec::new(), actor.span.end)
                    };
                    if self.at(TokenKind::Comma) && !self.line_break() {
                        self.bump();
                    }
                    let restart = if self.at(TokenKind::Identifier)
                        && !self.line_break()
                        && self.current_text() == "restart"
                    {
                        self.bump();
                        self.expect(TokenKind::Colon, "expected ':' after 'restart'");
                        let policy = self.name();
                        child_end = policy.span.end.max(child_end);
                        Some(policy)
                    } else {
                        None
                    };
                    children.push(SupervisorChild {
                        name: child_name,
                        actor,
                        arguments,
                        restart,
                        span: Span::new(child_start, child_end),
                    });
                    self.supervisor_entry_sep();
                }
                _ => {
                    self.error("expected 'strategy', 'max_restarts', 'within' or 'child' inside supervisor");
                    self.bump();
                }
            }
        }
        let end = self
            .expect(TokenKind::RightBrace, "expected '}' after supervisor")
            .end;
        Supervisor {
            is_pub: false,
            name,
            parameters,
            strategy,
            max_restarts,
            within,
            children,
            span: Span::new(start, end),
        }
    }

    fn supervisor_entry_sep(&mut self) {
        if self.at(TokenKind::Semicolon) || self.at(TokenKind::Comma) {
            self.bump();
        } else if !self.line_break() && !self.boundary() {
            self.error("expected a newline, ',' or ';' between supervisor entries");
            self.recover_statement();
        }
    }
}
