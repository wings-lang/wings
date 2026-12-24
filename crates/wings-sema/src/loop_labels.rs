use super::*;

impl Checker {
    pub(super) fn check_loop_jump(
        &mut self,
        keyword: &str,
        label: &Option<Name>,
        span: Span,
    ) -> Type {
        if self.in_guard {
            self.error(
                "T008",
                format!("'{keyword}' is only allowed inside a loop"),
                span,
            );
            return Type::Never;
        }
        match label {
            Some(name) => {
                if !self
                    .loop_labels
                    .iter()
                    .any(|entry| entry.as_deref() == Some(name.text.as_str()))
                {
                    self.error(
                        "T008",
                        format!("unknown loop label '{}'", name.text),
                        name.span,
                    );
                }
            }
            None if self.loop_labels.is_empty() => {
                self.error(
                    "T008",
                    format!("'{keyword}' is only allowed inside a loop"),
                    span,
                );
            }
            None => {}
        }
        Type::Never
    }

    pub(super) fn enter_loop(&mut self, label: &Option<Name>) {
        if let Some(name) = label {
            if self
                .loop_labels
                .iter()
                .any(|entry| entry.as_deref() == Some(name.text.as_str()))
            {
                self.error(
                    "T008",
                    format!("duplicate loop label '{}'", name.text),
                    name.span,
                );
            }
            self.loop_labels.push(Some(name.text.clone()));
        } else {
            self.loop_labels.push(None);
        }
    }
}
