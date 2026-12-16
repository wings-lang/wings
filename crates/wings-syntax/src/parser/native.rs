use super::*;
use crate::ast::{NativeFunction, NativeLibrary, NativeType};

impl Parser<'_, '_> {
    fn native_type(&mut self) -> NativeType {
        let name = self.name();
        let detail = self.at(TokenKind::Less).then(|| {
            self.bump();
            let detail = self.name();
            self.expect(
                TokenKind::Greater,
                "expected '>' after native type argument",
            );
            detail
        });
        NativeType { name, detail }
    }

    pub(super) fn native_library(&mut self) -> NativeLibrary {
        self.bump();
        let name = self.name();
        self.expect(
            TokenKind::LeftParen,
            "expected '(link, header)' after native alias",
        );
        let link = self.name();
        self.expect(TokenKind::Comma, "expected ',' before native header");
        let header = self.name();
        self.expect(TokenKind::RightParen, "expected ')' after native header");
        self.expect(TokenKind::LeftBrace, "expected '{' after native library");
        let mut resources = Vec::new();
        let mut functions = Vec::new();
        while !self.at(TokenKind::RightBrace) && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Identifier) && self.current_text() == "resource" {
                self.bump();
                self.expect(TokenKind::Less, "expected resource<Type>");
                resources.push(self.name());
                self.expect(TokenKind::Greater, "expected '>' after resource type");
            } else if self.at(TokenKind::Fn) {
                self.bump();
                let function = self.name();
                self.expect(TokenKind::LeftParen, "expected '(' after native function");
                let mut parameters = Vec::new();
                while self.at(TokenKind::Identifier) {
                    parameters.push(self.native_type());
                    if !self.at(TokenKind::Comma) {
                        break;
                    }
                    self.bump();
                }
                self.expect(
                    TokenKind::RightParen,
                    "expected ')' after native argument types",
                );
                self.expect(TokenKind::Arrow, "expected '->' before native result");
                let result = self.native_type();
                self.expect(TokenKind::Equal, "expected '=' before C symbol");
                let symbol = self.name();
                functions.push(NativeFunction {
                    name: function,
                    parameters,
                    result,
                    symbol,
                });
            } else if self.at(TokenKind::Semicolon) {
                self.bump();
            } else {
                self.error("expected resource<Type> or fn in native library");
                break;
            }
        }
        self.expect(TokenKind::RightBrace, "expected '}' after native library");
        NativeLibrary {
            name,
            link,
            header,
            resources,
            functions,
        }
    }
}
