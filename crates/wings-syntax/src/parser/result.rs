use super::*;

pub(super) fn declaration(text: String, span: Span, args: Vec<TypeExpr>) -> EnumDecl {
    let variants = ["Ok", "Err"]
        .into_iter()
        .zip(args)
        .map(|(tag, ty)| EnumVariant {
            name: Name {
                text: tag.into(),
                span,
            },
            fields: EnumVariantFields::Tuple(vec![ty]),
            span,
        })
        .collect();
    EnumDecl {
        name: Name { text, span },
        is_pub: false,
        variants,
        span,
    }
}

impl Parser<'_, '_> {
    pub(super) fn propagate(&mut self, input: Expr) -> Expr {
        let mark = self.bump();
        let span = Span::new(input.span.start, mark.end);
        let Some(mut result) = self.result.clone() else {
            self.error_at("'?' requires a Result return type", mark);
            return Expr {
                kind: ExprKind::Error,
                span,
            };
        };
        result.span = mark;
        let arms = ["Ok", "Err"]
            .into_iter()
            .map(|tag| {
                let variant = Name {
                    text: tag.into(),
                    span: mark,
                };
                let bound = Name {
                    text: format!("$try{}", mark.start),
                    span: mark,
                };
                let value = Expr {
                    kind: ExprKind::Name(bound.clone()),
                    span: mark,
                };
                let tail = if tag == "Ok" {
                    value
                } else {
                    let error = Expr {
                        kind: ExprKind::StaticCall {
                            namespace: result.clone(),
                            method: variant.clone(),
                            arguments: vec![value],
                        },
                        span: mark,
                    };
                    Expr {
                        kind: ExprKind::Return(Some(Box::new(error))),
                        span: mark,
                    }
                };
                MatchArm {
                    pattern: MatchPattern::EnumVariant {
                        enum_name: result.clone(),
                        variant,
                        args: EnumPatternArgs::Tuple(vec![MatchPattern::Binding(bound)]),
                        span: mark,
                    },
                    guard: None,
                    body: Block {
                        statements: Vec::new(),
                        tail: Some(Box::new(tail)),
                        span: mark,
                    },
                    span: mark,
                }
            })
            .collect();
        Expr {
            kind: ExprKind::Match {
                scrutinee: Box::new(input),
                arms,
            },
            span,
        }
    }
}
