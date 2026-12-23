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
        use crate::ast::{ByteIntWidth, BytePattern, BytePatternKind, BytePatternLength};
        let start = self.bump().start;
        let mut parts = Vec::new();
        while !self.at(TokenKind::GreaterGreater) && !self.boundary() {
            if parts.len() == 16 {
                self.error("at most 16 byte segments");
                break;
            }
            if self.at(TokenKind::Bytes) {
                let span = self.bump();
                let bytes = match crate::string::decode_bytes(&self.text[span.start..span.end]) {
                    Ok(bytes) => bytes,
                    Err(message) => {
                        let already_reported = self
                            .diagnostics
                            .iter()
                            .any(|d| d.code == "S005" && d.span == span);
                        if !already_reported && self.diagnostics.len() < MAX_DIAGNOSTICS {
                            self.diagnostics
                                .push(Diagnostic::error("S005", message, span));
                        }
                        Vec::new()
                    }
                };
                let mut seg_end = span.end;
                if self.at(TokenKind::Colon) {
                    let colon = self.bump();
                    let ty = self.name();
                    seg_end = ty.span.end;
                    self.error_at(
                        "bytes literal segment does not take a width suffix",
                        Span::new(colon.start, seg_end),
                    );
                }
                parts.push(BytePattern {
                    kind: BytePatternKind::BytesLiteral(bytes),
                    span: Span::new(span.start, seg_end),
                });
            } else if self.at(TokenKind::Integer)
                || (self.at(TokenKind::Minus) && self.next_is(TokenKind::Integer))
            {
                let lit_span;
                let value = if self.at(TokenKind::Minus) {
                    let minus = self.bump();
                    let num = self.bump();
                    lit_span = Span::new(minus.start, num.end);
                    match self.integer(&format!("-{}", &self.text[num.start..num.end]), lit_span) {
                        ExprKind::Integer(v) => Some(v),
                        _ => None,
                    }
                } else {
                    lit_span = self.bump();
                    match self.integer(&self.text[lit_span.start..lit_span.end], lit_span) {
                        ExprKind::Integer(v) => Some(v),
                        _ => None,
                    }
                };
                let (width, seg_end) = if self.at(TokenKind::Colon) {
                    self.bump();
                    let ty = self.name();
                    let w = match ByteIntWidth::from_name(&ty.text) {
                        Some(w) => w,
                        None => {
                            self.error_at(
                                "expected u8, u16be, u16le, u32be, u32le or i64be",
                                ty.span,
                            );
                            ByteIntWidth::U8
                        }
                    };
                    (w, ty.span.end)
                } else {
                    self.error_at(
                        "integer segment requires an explicit width such as :u8, :u16be, :u32be or :i64be",
                        lit_span,
                    );
                    (ByteIntWidth::U8, lit_span.end)
                };
                let value = value.unwrap_or(0);
                if !width.contains_i64(value) {
                    self.error_at(
                        &format!(
                            "integer literal {value} is out of range for {}",
                            width.name()
                        ),
                        lit_span,
                    );
                }
                parts.push(BytePattern {
                    kind: BytePatternKind::IntLiteral { width, value },
                    span: Span::new(lit_span.start, seg_end),
                });
            } else if self.at(TokenKind::Identifier) {
                let name = self.name();
                let binding = (name.text != "_").then_some(name.clone());
                if !self.at(TokenKind::Colon) {
                    self.error_at(
                        "byte pattern segment requires an explicit width such as :u8, :u16be, :u32be, :i64be or :bytes",
                        name.span,
                    );
                    parts.push(BytePattern {
                        kind: BytePatternKind::Int {
                            width: ByteIntWidth::U8,
                            binding,
                        },
                        span: name.span,
                    });
                } else {
                    self.bump();
                    let ty = self.name();
                    if ty.text == "bytes" {
                        if self.at(TokenKind::LeftParen) {
                            self.bump();
                            let length = if self.at(TokenKind::Integer)
                                || (self.at(TokenKind::Minus) && self.next_is(TokenKind::Integer))
                            {
                                let len_span;
                                let val = if self.at(TokenKind::Minus) {
                                    let minus = self.bump();
                                    let num = self.bump();
                                    len_span = Span::new(minus.start, num.end);
                                    match self.integer(
                                        &format!("-{}", &self.text[num.start..num.end]),
                                        len_span,
                                    ) {
                                        ExprKind::Integer(v) => v,
                                        _ => -1,
                                    }
                                } else {
                                    len_span = self.bump();
                                    match self
                                        .integer(&self.text[len_span.start..len_span.end], len_span)
                                    {
                                        ExprKind::Integer(v) => v,
                                        _ => -1,
                                    }
                                };
                                BytePatternLength::Const(val, len_span)
                            } else if self.at(TokenKind::Identifier) {
                                BytePatternLength::Name(self.name())
                            } else {
                                let err_span =
                                    self.tokens.get(self.cursor).map_or(ty.span, |t| t.span);
                                self.error_at(
                                    "expected non-negative integer constant or binding for :bytes(n)",
                                    err_span,
                                );
                                BytePatternLength::Const(0, err_span)
                            };
                            let close = self.expect(
                                TokenKind::RightParen,
                                "expected ')' after :bytes(n) length",
                            );
                            parts.push(BytePattern {
                                kind: BytePatternKind::SizedBytes { length, binding },
                                span: Span::new(name.span.start, close.end),
                            });
                        } else {
                            parts.push(BytePattern {
                                kind: BytePatternKind::RestBytes { binding },
                                span: Span::new(name.span.start, ty.span.end),
                            });
                            if self.at(TokenKind::Comma) {
                                let comma = self.bump();
                                if !self.at(TokenKind::GreaterGreater) {
                                    self.error_at(
                                        "unsized ':bytes' segment must be last in a byte pattern",
                                        comma,
                                    );
                                }
                            }
                            break;
                        }
                    } else if let Some(width) = ByteIntWidth::from_name(&ty.text) {
                        if is_upper_snake_case(&name.text) {
                            parts.push(BytePattern {
                                kind: BytePatternKind::IntConst {
                                    width,
                                    name: name.clone(),
                                },
                                span: Span::new(name.span.start, ty.span.end),
                            });
                        } else {
                            parts.push(BytePattern {
                                kind: BytePatternKind::Int { width, binding },
                                span: Span::new(name.span.start, ty.span.end),
                            });
                        }
                    } else if ty
                        .text
                        .as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_uppercase)
                    {
                        parts.push(BytePattern {
                            kind: BytePatternKind::Enum {
                                enum_name: ty.clone(),
                                binding,
                            },
                            span: Span::new(name.span.start, ty.span.end),
                        });
                    } else {
                        self.error_at(
                            "expected u8, u16be, u16le, u32be, u32le, i64be, bytes or a protocol enum type",
                            ty.span,
                        );
                        parts.push(BytePattern {
                            kind: BytePatternKind::Int {
                                width: ByteIntWidth::U8,
                                binding,
                            },
                            span: Span::new(name.span.start, ty.span.end),
                        });
                    }
                }
            } else {
                self.error("expected a byte literal, integer literal, or binding");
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
            let width = if matches!(value.kind, ExprKind::Bytes(_)) {
                if self.at(TokenKind::Colon) {
                    let colon = self.bump();
                    let ty = self.name();
                    let mut err_end = ty.span.end;
                    if self.at(TokenKind::LeftParen) {
                        self.bump();
                        while !self.at(TokenKind::RightParen) && !self.boundary() {
                            self.bump();
                        }
                        if self.at(TokenKind::RightParen) {
                            err_end = self.bump().end;
                        }
                    }
                    self.error_at(
                        "bytes literal segment does not take a width suffix",
                        Span::new(colon.start, err_end),
                    );
                }
                Name {
                    text: "bytes".into(),
                    span: value.span,
                }
            } else if self.at(TokenKind::Colon) {
                self.bump();
                let ty = self.name();
                if self.at(TokenKind::LeftParen) {
                    let lparen = self.bump();
                    while !self.at(TokenKind::RightParen) && !self.boundary() {
                        self.bump();
                    }
                    let end = if self.at(TokenKind::RightParen) {
                        self.bump().end
                    } else {
                        lparen.end
                    };
                    self.error_at(
                        "sized :bytes(n) is only allowed in byte patterns",
                        Span::new(ty.span.start, end),
                    );
                }
                ty
            } else {
                self.error_at(
                    "byte segment requires an explicit width such as :u8, :u16be, :u32be, :i64be or :bytes",
                    value.span,
                );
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
            let closures = matches!(
                name.text.as_str(),
                "map" | "filter" | "fold" | "find" | "any" | "all"
            );
            let (arguments, close) = self.arguments(closures);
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
