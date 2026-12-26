use super::*;
use crate::ast::HandlerKind;

impl<'source, 'tokens> Parser<'source, 'tokens> {
    pub(super) fn service_decl(&mut self) -> ServiceDecl {
        let start = self.bump().start;
        let name = self.name();
        if self.at(TokenKind::LeftParen) {
            self.error("'service' cannot declare constructor parameters");
            let _ = self.parameter_list();
        }
        self.expect(TokenKind::LeftBrace, "expected '{' after service name");
        let mut messages = Vec::new();
        while !matches!(
            self.current().kind,
            TokenKind::RightBrace | TokenKind::Actor | TokenKind::Eof
        ) && !self.is_supervisor_start()
        {
            match self.current().kind {
                TokenKind::Pub => {
                    let pub_span = self.bump();
                    if self.at(TokenKind::On) {
                        messages.push(self.service_message(true, Some(pub_span)));
                    } else {
                        self.error_at("'service' can only declare 'pub on' messages", pub_span);
                        if !self.at(TokenKind::RightBrace) && !self.at(TokenKind::Eof) {
                            self.bump();
                        }
                    }
                }
                TokenKind::On => {
                    let on_span = self.current().span;
                    self.error_at("service messages must be marked 'pub on'", on_span);
                    messages.push(self.service_message(false, None));
                }
                TokenKind::Semicolon => {
                    self.bump();
                }
                TokenKind::State => {
                    self.error("'service' cannot declare 'state'");
                    let _ = self.state();
                }
                TokenKind::Fn => {
                    self.error("'service' cannot declare functions");
                    let _ = self.function();
                }
                TokenKind::Struct => {
                    self.error("'service' cannot declare structs");
                    let _ = self.struct_decl();
                }
                TokenKind::Enum => {
                    self.error("'service' cannot declare enums");
                    let _ = self.enum_decl();
                }
                TokenKind::Identifier if self.next_is(TokenKind::Colon) => {
                    self.error(
                        "'service' cannot declare fields; use 'protocol' for data field constraints",
                    );
                    self.bump();
                    self.bump();
                    let _ = self.parse_type();
                    if self.at(TokenKind::Comma) || self.at(TokenKind::Semicolon) {
                        self.bump();
                    }
                }
                _ => {
                    self.error("expected 'pub on' message declaration inside service");
                    self.bump();
                }
            }
        }
        let end = self
            .expect(TokenKind::RightBrace, "expected '}' after service")
            .end;
        ServiceDecl {
            is_pub: false,
            name,
            messages,
            span: Span::new(start, end),
        }
    }

    fn service_message(&mut self, is_pub: bool, pub_span: Option<Span>) -> ServiceMessage {
        let on_span = self.bump();
        let start = pub_span.map_or(on_span.start, |span| span.start);
        let mut modifier = None;
        if self.at(TokenKind::Identifier) && self.next_is(TokenKind::Identifier) {
            match &self.text[self.current().span.start..self.current().span.end] {
                crate::REPLY_MODIFIER => {
                    let span = self.bump();
                    self.error_at("'service' cannot declare 'on reply' handlers", span);
                    modifier = Some(HandlerKind::Reply);
                }
                crate::DOWN_MODIFIER => {
                    let span = self.bump();
                    self.error_at("'service' cannot declare 'on down' handlers", span);
                    modifier = Some(HandlerKind::Down);
                }
                _ => {}
            }
        }
        let name = self.name();
        let parameters = self.parameter_list();
        let reply_type = if self.at(TokenKind::Arrow) {
            self.bump();
            Some(self.parse_type())
        } else {
            None
        };
        let mut end = reply_type
            .as_ref()
            .map(|ty| ty.span.end)
            .or_else(|| parameters.last().map(|p| p.ty.span.end))
            .unwrap_or(name.span.end);
        if self.at(TokenKind::LeftBrace) || self.at(TokenKind::FatArrow) {
            self.error("service messages cannot have a body");
            let body = self.callable_body();
            end = body.span.end;
        } else {
            self.separator();
        }
        let kind = modifier.unwrap_or(if reply_type.is_some() {
            HandlerKind::Request
        } else {
            HandlerKind::Message
        });
        ServiceMessage {
            is_pub,
            kind,
            name,
            parameters,
            reply_type,
            span: Span::new(start, end),
        }
    }
}
