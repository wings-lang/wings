mod closures;
mod comprehension;
mod enum_decl;
mod expr;
pub(crate) mod generics;
mod item;
mod native;
mod parameters;
mod pattern;
mod primary;
mod result;
mod service;
mod stmt;
mod sugar;
mod supervisor;
mod tuple;

use crate::ast::{
    Actor, AssignTarget, BinaryOperator, Block, ConstDecl, DynamicChild, EnumDecl, EnumPatternArgs,
    EnumVariant, EnumVariantFields, Expr, ExprKind, Function, Handler, ImportDecl, IntPatternBound,
    InterpolatedPart, MatchArm, MatchPattern, Name, Parameter, Program, ServiceDecl,
    ServiceMessage, State, Statement, StructDecl, Supervisor, SupervisorChild, TypeAliasDecl,
    TypeExpr, TypeKind,
};
use crate::string::RawSegment;
use crate::{Token, TokenKind};
use wings_source::{Diagnostic, MAX_DIAGNOSTICS, Span};

pub(super) const MAX_TUPLE_ELEMENTS: usize = 16;
pub(super) const MAX_TYPE_PARAMETERS: usize = 16;

pub(super) fn is_upper_snake_case(text: &str) -> bool {
    let mut has_upper = false;
    for byte in text.bytes() {
        if byte.is_ascii_uppercase() {
            has_upper = true;
        } else if !(byte.is_ascii_digit() || byte == b'_') {
            return false;
        }
    }
    has_upper
}

fn new_parser<'source, 'tokens>(
    text: &'source str,
    tokens: &'tokens [&'tokens Token],
    diagnostics: Vec<Diagnostic>,
) -> Parser<'source, 'tokens> {
    Parser {
        text,
        tokens,
        cursor: 0,
        expression_nodes: 0,
        expression_depth: 0,
        expression_limit_reported: false,
        bracket_depth: 0,
        block_depth: 0,
        pending_gt: None,
        type_angle_depth: 0,
        generic: Default::default(),
        lifted: Default::default(),
        result: None,
        diagnostics,
    }
}

pub fn parse(
    text: &str,
    tokens: &[Token],
    diagnostics: Vec<Diagnostic>,
) -> (crate::Parse, generics::Generics) {
    let filtered: Vec<&Token> = tokens
        .iter()
        .filter(|token| !token.kind.is_trivia())
        .collect();
    let mut parser = new_parser(text, &filtered, diagnostics);
    let mut program = Program::default();
    let mut test_names = std::collections::HashSet::new();
    while !parser.at(TokenKind::Eof) {
        if parser.at(TokenKind::Identifier) && parser.current_text() == "test" {
            let case = parser.test_case();
            if !test_names.insert(case.name.text.clone()) {
                parser.error_at("duplicate test name", case.name.span);
            }
            if program.tests.len() < 64 {
                program.tests.push(case);
            } else {
                parser.error_at("at most 64 tests per file", case.name.span);
            }
        } else if parser.at(TokenKind::Identifier) && parser.current_text() == "protocol" {
            parser.protocol(false);
        } else if parser.at(TokenKind::Identifier) && parser.current_text() == "service" {
            program.services.push(parser.service_decl());
        } else if parser.is_template() {
            parser.template(false);
        } else if parser.at(TokenKind::Import) {
            program.imports.push(parser.import_decl(None));
        } else if parser.at(TokenKind::Pub) {
            let pub_start = parser.bump().start;
            if parser.is_template() {
                parser.template(true);
            } else if parser.at(TokenKind::Identifier) && parser.current_text() == "protocol" {
                parser.protocol(true);
            } else if parser.at(TokenKind::Identifier) && parser.current_text() == "service" {
                let mut decl = parser.service_decl();
                decl.is_pub = true;
                decl.span = Span::new(pub_start, decl.span.end);
                program.services.push(decl);
            } else if parser.at(TokenKind::Import) {
                program.imports.push(parser.import_decl(Some(pub_start)));
            } else if parser.at(TokenKind::Actor) {
                let mut actor = parser.actor();
                actor.is_pub = true;
                actor.span = Span::new(pub_start, actor.span.end);
                program.actors.push(actor);
            } else if parser.at(TokenKind::Struct) {
                let mut decl = parser.struct_decl();
                decl.is_pub = true;
                decl.span = Span::new(pub_start, decl.span.end);
                program.structs.push(decl);
            } else if parser.at(TokenKind::Enum) {
                let mut decl = parser.enum_decl();
                decl.is_pub = true;
                decl.span = Span::new(pub_start, decl.span.end);
                program.enums.push(decl);
            } else if parser.at(TokenKind::Fn) {
                let mut func = parser.function();
                func.is_pub = true;
                func.span = Span::new(pub_start, func.span.end);
                program.functions.push(func);
            } else if parser.at(TokenKind::Const) {
                let mut decl = parser.const_decl();
                decl.is_pub = true;
                decl.span = Span::new(pub_start, decl.span.end);
                program.consts.push(decl);
            } else if parser.at(TokenKind::Identifier)
                && parser.current_text() == "opaque"
                && parser.next_is(TokenKind::Type)
            {
                let opaque_start = parser.bump().start;
                let mut decl = parser.type_alias_decl(Some(opaque_start));
                decl.is_pub = true;
                decl.span = Span::new(pub_start, decl.span.end);
                program.type_aliases.push(decl);
            } else if parser.at(TokenKind::Type) {
                let mut decl = parser.type_alias_decl(None);
                decl.is_pub = true;
                decl.span = Span::new(pub_start, decl.span.end);
                program.type_aliases.push(decl);
            } else if parser.is_supervisor_start() {
                let mut sup = parser.supervisor();
                sup.is_pub = true;
                sup.span = Span::new(pub_start, sup.span.end);
                program.supervisors.push(sup);
            } else {
                parser.error(
                    "expected 'import', 'actor', 'supervisor', 'struct', 'enum', 'const', 'type' or 'fn' after 'pub'",
                );
            }
        } else if parser.at(TokenKind::Actor) {
            program.actors.push(parser.actor());
        } else if parser.is_supervisor_start() {
            program.supervisors.push(parser.supervisor());
        } else if parser.at(TokenKind::Const) {
            program.consts.push(parser.const_decl());
        } else if parser.at(TokenKind::Identifier)
            && parser.current_text() == "opaque"
            && parser.next_is(TokenKind::Type)
        {
            let opaque_start = parser.bump().start;
            program
                .type_aliases
                .push(parser.type_alias_decl(Some(opaque_start)));
        } else if parser.at(TokenKind::Type) {
            program.type_aliases.push(parser.type_alias_decl(None));
        } else if parser.at(TokenKind::Struct) {
            program.structs.push(parser.struct_decl());
        } else if parser.at(TokenKind::Enum) {
            program.enums.push(parser.enum_decl());
        } else if parser.at(TokenKind::Fn) {
            program.functions.push(parser.function());
        } else if parser.at(TokenKind::Semicolon) {
            parser.bump();
        } else {
            parser
                .error("expected 'actor', 'supervisor', 'struct', 'enum', 'const', 'type' or 'fn'");
            parser.bump();
        }
    }
    program.functions.append(&mut parser.lifted.functions);
    parser.diagnostics.truncate(MAX_DIAGNOSTICS);
    (
        crate::Parse {
            program,
            diagnostics: parser.diagnostics,
        },
        parser.generic,
    )
}

struct Parser<'source, 'tokens> {
    text: &'source str,
    tokens: &'tokens [&'tokens Token],
    cursor: usize,
    expression_nodes: usize,
    expression_depth: usize,
    expression_limit_reported: bool,
    block_depth: usize,
    bracket_depth: usize,
    pending_gt: Option<Span>,
    type_angle_depth: usize,
    generic: generics::Generics,
    lifted: closures::Lifted,
    result: Option<Name>,
    diagnostics: Vec<Diagnostic>,
}

impl<'source, 'tokens> Parser<'source, 'tokens> {
    fn current(&self) -> &Token {
        self.tokens[self.cursor]
    }

    fn at(&self, kind: TokenKind) -> bool {
        self.current().kind == kind
    }

    fn next_is(&self, kind: TokenKind) -> bool {
        self.tokens
            .get(self.cursor + 1)
            .is_some_and(|token| token.kind == kind)
    }

    fn line_break(&self) -> bool {
        self.cursor > 0
            && self.text[self.tokens[self.cursor - 1].span.end..self.current().span.start]
                .contains(['\n', '\r'])
    }

    fn bump(&mut self) -> Span {
        let span = self.current().span;
        if !self.at(TokenKind::Eof) {
            match self.current().kind {
                TokenKind::LeftParen | TokenKind::LeftBracket => self.bracket_depth += 1,
                TokenKind::RightParen | TokenKind::RightBracket => {
                    self.bracket_depth = self.bracket_depth.saturating_sub(1)
                }
                _ => {}
            }
            self.cursor += 1;
        }
        span
    }

    fn error(&mut self, message: &str) {
        self.error_at(message, self.current().span);
    }

    fn error_at(&mut self, message: &str, span: Span) {
        if self.diagnostics.len() < MAX_DIAGNOSTICS {
            self.diagnostics
                .push(Diagnostic::error("S003", message, span));
        }
    }

    fn expect(&mut self, kind: TokenKind, message: &str) -> Span {
        if self.at(kind) {
            self.bump()
        } else {
            self.error(message);
            Span::new(self.current().span.start, self.current().span.start)
        }
    }

    fn name(&mut self) -> Name {
        if self.at(TokenKind::Identifier) {
            let span = self.bump();
            Name {
                text: self.text[span.start..span.end].to_owned(),
                span,
            }
        } else {
            self.error("expected a name");
            Name {
                text: String::new(),
                span: Span::new(self.current().span.start, self.current().span.start),
            }
        }
    }

    fn label(&mut self) -> Name {
        if self.at(TokenKind::Label) {
            let span = self.bump();
            Name {
                text: self.text[span.start + 1..span.end].to_owned(),
                span,
            }
        } else {
            self.error("expected a loop label");
            Name {
                text: String::new(),
                span: Span::new(self.current().span.start, self.current().span.start),
            }
        }
    }

    fn expect_type_close(&mut self, message: &str) -> Span {
        if let Some(span) = self.pending_gt.take() {
            return span;
        }
        if self.at(TokenKind::Greater) {
            return self.bump();
        }
        if self.type_angle_depth > 1 && self.at(TokenKind::GreaterGreater) {
            let full = self.bump();
            let mid = full.start + 1;
            self.pending_gt = Some(Span::new(mid, full.end));
            return Span::new(full.start, mid);
        }
        self.error(message);
        Span::new(self.current().span.start, self.current().span.start)
    }

    fn boundary(&self) -> bool {
        matches!(
            self.current().kind,
            TokenKind::Struct
                | TokenKind::Enum
                | TokenKind::Const
                | TokenKind::Type
                | TokenKind::Pub
                | TokenKind::Import
                | TokenKind::On
                | TokenKind::Fn
                | TokenKind::State
                | TokenKind::Actor
                | TokenKind::RightBrace
                | TokenKind::Eof
        ) || self.is_supervisor_start()
    }

    fn type_boundary(&self) -> bool {
        !self.at(TokenKind::Fn) && self.boundary()
    }

    fn separator(&mut self) {
        if self.at(TokenKind::Semicolon) {
            self.bump();
        } else if !self.line_break() && !self.boundary() {
            self.error("expected a newline or ';' between statements");
            self.recover_statement();
        }
    }

    fn recover_statement(&mut self) {
        while !self.boundary() && !self.at(TokenKind::Semicolon) && !self.line_break() {
            self.bump();
        }
        if self.at(TokenKind::Semicolon) {
            self.bump();
        }
    }

    /// Consumes the unread tail of a poisoned expression so its tokens are
    /// not re-parsed as follow-up statements. Newlines only terminate the
    /// scan at bracket depth zero: inside parentheses they are whitespace in
    /// a multiline continuation, and stopping there would strand the rest of
    /// the same expression as phantom statements. Closing brackets at or
    /// below the depth the scan started at belong to the enclosing construct
    /// and are left in place so the caller can close it cleanly.
    fn recover_expression_tail(&mut self) {
        let entry = self.bracket_depth;
        loop {
            if self.at(TokenKind::Eof) || self.boundary() {
                return;
            }
            let at_closer = matches!(
                self.current().kind,
                TokenKind::RightParen | TokenKind::RightBracket
            );
            if at_closer && self.bracket_depth <= entry {
                return;
            }
            if self.bracket_depth == 0 && self.at(TokenKind::Semicolon) {
                self.bump();
                return;
            }
            if self.bracket_depth == 0 && self.line_break() {
                return;
            }
            self.bump();
        }
    }

    pub(super) fn test_case(&mut self) -> crate::ast::TestCase {
        self.bump();
        let span = self.expect(TokenKind::String, "expected a quoted test name");
        let text = crate::string::decode(&self.text[span.start..span.end]).unwrap_or_default();
        if text.trim().is_empty() || text.len() > 256 || text.chars().any(char::is_control) {
            self.error_at(
                "expected a nonempty single-line test name of up to 256 bytes",
                span,
            );
        }
        let outer = std::mem::take(&mut self.lifted);
        let body = self.block();
        let functions = std::mem::replace(&mut self.lifted, outer).functions;
        crate::ast::TestCase {
            name: Name { text, span },
            body,
            functions,
        }
    }
}
