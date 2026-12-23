use super::*;

impl<'source, 'tokens> Parser<'source, 'tokens> {
    pub(super) fn enum_decl(&mut self) -> EnumDecl {
        let start = self.bump().start;
        let name = self.name();
        self.template_parameters();
        let repr = if self.at(TokenKind::Colon) {
            self.bump();
            Some(self.name())
        } else {
            None
        };
        self.expect(TokenKind::LeftBrace, "expected '{' after enum name");
        let mut variants = Vec::new();
        while !self.at(TokenKind::RightBrace) && !self.boundary() {
            if self.at(TokenKind::Comma) || self.at(TokenKind::Semicolon) {
                self.bump();
                continue;
            }
            let previous = self.cursor;
            let var_name = self.name();
            let var_start = var_name.span.start;
            let (fields, var_end) = if self.at(TokenKind::LeftParen) && !self.line_break() {
                self.bump();
                if self.at(TokenKind::RightParen) {
                    let end = self.bump().end;
                    (EnumVariantFields::Tuple(Vec::new()), end)
                } else if self.at(TokenKind::Identifier) && self.next_is(TokenKind::Colon) {
                    let mut named = Vec::new();
                    while !self.at(TokenKind::RightParen) && !self.boundary() {
                        let prev_f = self.cursor;
                        let field_name = self.name();
                        self.expect(TokenKind::Colon, "expected ':' after variant field name");
                        let ty = self.parse_type();
                        named.push(Parameter {
                            default: None,
                            name: field_name,
                            ty,
                        });
                        if self.at(TokenKind::Comma)
                            || (!self.at(TokenKind::RightParen) && self.cursor == prev_f)
                        {
                            self.bump();
                        } else if !self.at(TokenKind::RightParen) {
                            self.error("expected ',' or ')' after variant field");
                            break;
                        }
                    }
                    let end = self
                        .expect(TokenKind::RightParen, "expected ')' after variant fields")
                        .end;
                    (EnumVariantFields::Named(named), end)
                } else {
                    let mut tuple = Vec::new();
                    while !self.at(TokenKind::RightParen) && !self.type_boundary() {
                        let prev_f = self.cursor;
                        tuple.push(self.parse_type());
                        if self.at(TokenKind::Comma)
                            || (!self.at(TokenKind::RightParen) && self.cursor == prev_f)
                        {
                            self.bump();
                        } else if !self.at(TokenKind::RightParen) {
                            self.error("expected ',' or ')' after variant type");
                            break;
                        }
                    }
                    let end = self
                        .expect(TokenKind::RightParen, "expected ')' after variant fields")
                        .end;
                    (EnumVariantFields::Tuple(tuple), end)
                }
            } else {
                (EnumVariantFields::Unit, var_name.span.end)
            };
            let (value, var_end) = if self.at(TokenKind::Equal) {
                self.bump();
                if self.at(TokenKind::Integer)
                    || (self.at(TokenKind::Minus) && self.next_is(TokenKind::Integer))
                {
                    let val_span;
                    let val = if self.at(TokenKind::Minus) {
                        let minus = self.bump();
                        let num = self.bump();
                        val_span = Span::new(minus.start, num.end);
                        match self
                            .integer(&format!("-{}", &self.text[num.start..num.end]), val_span)
                        {
                            ExprKind::Integer(v) => v,
                            _ => 0,
                        }
                    } else {
                        val_span = self.bump();
                        match self.integer(&self.text[val_span.start..val_span.end], val_span) {
                            ExprKind::Integer(v) => v,
                            _ => 0,
                        }
                    };
                    (Some((val, val_span)), val_span.end)
                } else {
                    let err_span = self.current().span;
                    self.error_at("expected integer literal for enum variant value", err_span);
                    (None, var_end)
                }
            } else {
                (None, var_end)
            };
            variants.push(EnumVariant {
                name: var_name,
                fields,
                value,
                span: Span::new(var_start, var_end),
            });
            if self.at(TokenKind::Comma) {
                self.bump();
            } else if !self.at(TokenKind::RightBrace) && !self.line_break() {
                self.error("expected ',' or newline after enum variant");
                if self.cursor == previous {
                    self.bump();
                }
            }
        }
        let end = self
            .expect(TokenKind::RightBrace, "expected '}' after enum body")
            .end;
        EnumDecl {
            is_pub: false,
            name,
            repr,
            variants,
            span: Span::new(start, end),
        }
    }
}
