use super::*;

impl Parser<'_, '_> {
    pub(super) fn parameter_list(&mut self) -> Vec<Parameter> {
        self.parameters(false)
    }

    pub(super) fn parameters(&mut self, defaults: bool) -> Vec<Parameter> {
        let mut parameters = Vec::new();
        if !self.at(TokenKind::LeftParen) {
            return parameters;
        }
        self.bump();
        while !self.at(TokenKind::RightParen)
            && !self.at(TokenKind::LeftBrace)
            && !self.at(TokenKind::FatArrow)
            && !self.at(TokenKind::Arrow)
            && !self.boundary()
        {
            let previous = self.cursor;
            let name = self.name();
            self.expect(TokenKind::Colon, "expected ':' after parameter name");
            let ty = self.parse_type();
            let default = if defaults && self.at(TokenKind::Equal) {
                self.bump();
                self.expression_nodes = 0;
                let value = self.expression(0, true, false);
                if parameters.is_empty() && name.text == "this" {
                    self.error_at("extension receiver cannot have a default", name.span);
                }
                if !matches!(
                    value.kind,
                    ExprKind::Integer(_)
                        | ExprKind::Duration(_)
                        | ExprKind::Size(_)
                        | ExprKind::Float(_)
                        | ExprKind::Boolean(_)
                        | ExprKind::String(_)
                        | ExprKind::Bytes(_)
                        | ExprKind::Null
                ) || value.span.end - value.span.start > 256
                {
                    self.error_at(
                        "expected a literal default of at most 256 source bytes",
                        value.span,
                    );
                }
                Some(Box::new(value))
            } else {
                None
            };
            parameters.push(Parameter { name, ty, default });
            if self.cursor == previous || !self.at(TokenKind::Comma) {
                break;
            }
            self.bump();
        }
        self.expect(TokenKind::RightParen, "expected ')' after parameters");
        parameters
    }
}
