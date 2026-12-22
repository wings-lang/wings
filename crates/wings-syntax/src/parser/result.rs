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
            value: None,
            span,
        })
        .collect();
    EnumDecl {
        name: Name { text, span },
        is_pub: false,
        repr: None,
        variants,
        span,
    }
}

impl Parser<'_, '_> {
    pub(super) fn propagate(&mut self, input: Expr) -> Expr {
        let mark = self.bump();
        let span = Span::new(input.span.start, mark.end);
        Expr {
            kind: ExprKind::Propagate(Box::new(input)),
            span,
        }
    }
}
