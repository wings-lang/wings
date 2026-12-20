use super::*;

fn tail(value: Expr) -> Block {
    Block {
        statements: Vec::new(),
        span: value.span,
        tail: Some(Box::new(value)),
    }
}

impl Parser<'_, '_> {
    pub(super) fn byte_pattern(&mut self) -> MatchPattern {
        use crate::ast::BytePattern;
        let start = self.bump().start;
        let mut parts = Vec::new();
        while !self.at(TokenKind::GreaterGreater) && !self.boundary() {
            if parts.len() == 16 {
                self.error("at most 16 byte segments");
                break;
            }
            if self.at(TokenKind::Integer) {
                let span = self.bump();
                let literal = self.text[span.start..span.end]
                    .parse::<u8>()
                    .unwrap_or_else(|_| {
                        self.error_at("expected byte literal 0..255", span);
                        0
                    });
                parts.push(BytePattern {
                    width: 1,
                    binding: None,
                    literal: Some(literal),
                });
            } else if self.at(TokenKind::Identifier) {
                let name = self.name();
                let width = if self.at(TokenKind::Colon) {
                    self.bump();
                    let ty = self.name();
                    match ty.text.as_str() {
                        "bytes" => 0,
                        "i64be" => 8,
                        "u8" => 1,
                        _ => {
                            self.error_at("expected u8, i64be or bytes", ty.span);
                            1
                        }
                    }
                } else {
                    1
                };
                parts.push(BytePattern {
                    width,
                    binding: (name.text != "_").then_some(name),
                    literal: None,
                });
                if width == 0 {
                    break;
                }
            } else {
                self.error("expected a byte literal or binding");
                break;
            }
            if !self.at(TokenKind::Comma) {
                break;
            }
            self.bump();
        }
        let end = self
            .expect(
                TokenKind::GreaterGreater,
                "expected '>>' after byte pattern",
            )
            .end;
        MatchPattern::Bytes(parts, Span::new(start, end))
    }

    pub(super) fn finish_object(
        &mut self,
        name: Name,
        base: Option<Box<Expr>>,
        mut fields: Vec<(Name, Expr)>,
        span: Span,
    ) -> Expr {
        if name.text != "json" {
            return Expr {
                kind: ExprKind::StructInit { name, base, fields },
                span,
            };
        }
        if let Some(base) = base {
            self.error_at("JSON literals do not accept a base", base.span);
        }
        for (_, value) in &mut fields {
            json_value(value);
        }
        let method = Name {
            text: "$object".into(),
            span: name.span,
        };
        Expr {
            kind: ExprKind::NamedStaticCall {
                namespace: name,
                method,
                fields,
            },
            span,
        }
    }

    pub(super) fn binary_literal(&mut self) -> Expr {
        let opening = self.bump();
        let mut fields = Vec::new();
        while !self.at(TokenKind::GreaterGreater) && !self.boundary() {
            let previous = self.cursor;
            let value = self.expression(10, true, true);
            let width = if self.at(TokenKind::Colon) {
                self.bump();
                self.name()
            } else {
                Name {
                    text: "u8".into(),
                    span: value.span,
                }
            };
            fields.push((width, value));
            if self.cursor == previous || !self.at(TokenKind::Comma) {
                break;
            }
            self.bump();
        }
        let close = self.expect(
            TokenKind::GreaterGreater,
            "expected '>>' after byte segments",
        );
        Expr {
            kind: ExprKind::NamedStaticCall {
                namespace: Name {
                    text: "bytes".into(),
                    span: opening,
                },
                method: Name {
                    text: "$pack".into(),
                    span: opening,
                },
                fields,
            },
            span: Span::new(opening.start, close.end),
        }
    }

    pub(super) fn optional_access(&mut self, value: Expr) -> Expr {
        let marker = self.bump();
        self.bump();
        let name = self.name();
        let temporary = Name {
            text: format!("$opt{}", marker.start),
            span: marker,
        };
        let receiver = Box::new(Expr {
            kind: ExprKind::Name(temporary.clone()),
            span: marker,
        });
        let (kind, end) = if self.at(TokenKind::LeftParen) && !self.line_break() {
            let (arguments, close) = self.arguments();
            (
                ExprKind::MethodCall {
                    receiver,
                    method: name,
                    arguments,
                },
                close.end,
            )
        } else {
            let end = name.span.end;
            (
                ExprKind::Field {
                    value: receiver,
                    name,
                },
                end,
            )
        };
        Expr {
            span: Span::new(value.span.start, end),
            kind: ExprKind::IfLet {
                pattern: Box::new(MatchPattern::Binding(temporary)),
                guards: Vec::new(),
                value: Box::new(value),
                then_branch: tail(Expr {
                    kind,
                    span: Span::new(marker.start, end),
                }),
                else_branch: Some(tail(Expr {
                    kind: ExprKind::Null,
                    span: marker,
                })),
            },
        }
    }
}

fn json_value(value: &mut Expr) {
    let span = value.span;
    let method = match &mut value.kind {
        ExprKind::List {
            elements,
            tail: None,
        } => {
            for item in elements {
                json_value(item);
            }
            "array"
        }
        ExprKind::Null => "null",
        _ => "$value",
    };
    let arguments = if method == "null" {
        Vec::new()
    } else {
        vec![std::mem::replace(
            value,
            Expr {
                kind: ExprKind::Error,
                span,
            },
        )]
    };
    value.kind = ExprKind::StaticCall {
        namespace: Name {
            text: "json".into(),
            span,
        },
        method: Name {
            text: method.into(),
            span,
        },
        arguments,
    };
}
