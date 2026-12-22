use super::*;

impl Parser<'_, '_> {
    pub(super) fn comprehension(&mut self, start: usize) -> Expr {
        self.bump(); // 'for'
        let binding = self.name();
        self.expect(TokenKind::In, "expected 'in' in list comprehension");
        let list = self.expression(0, true, true);
        let mut conditions = Vec::new();
        if self.at(TokenKind::If) {
            self.bump();
            if self.at(TokenKind::Let) {
                let pattern = self.condition_pattern();
                let value = self.expression_until(0, true, true, true);
                conditions.push((Some(pattern), value));
                while self.at(TokenKind::AndAnd) {
                    self.bump();
                    if conditions.len() >= 16 {
                        self.error("binding chain exceeds 16 conditions");
                        break;
                    }
                    let next = self.at(TokenKind::Let).then(|| self.condition_pattern());
                    conditions.push((next, self.expression_until(0, true, true, true)));
                }
            } else {
                conditions.push((None, self.expression(0, true, true)));
            }
        }
        self.expect(TokenKind::FatArrow, "expected '=>' before element");
        let body = self.expression(0, true, true);
        if self.at(TokenKind::Colon) {
            let colon = self.bump();
            let ty = self.parse_type();
            self.error_at(
                "list comprehension element type annotation ': T' is not supported; annotate the binding instead",
                Span::new(colon.start, ty.span.end),
            );
        }
        let close = self.expect(TokenKind::RightBracket, "expected ']' after comprehension");
        Expr {
            kind: ExprKind::ListComprehension {
                binding,
                list: Box::new(list),
                conditions,
                body: Box::new(body),
            },
            span: Span::new(start, close.end),
        }
    }
}
