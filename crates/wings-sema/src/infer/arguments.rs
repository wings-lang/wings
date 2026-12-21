use super::*;

pub(super) fn assign(
    params: &[Parameter],
    args: &mut Vec<Expr>,
    span: Span,
) -> Result<(), Diagnostic> {
    if params.len() > 64
        || (!args
            .iter()
            .any(|arg| matches!(arg.kind, ExprKind::Argument { .. }))
            && !params
                .iter()
                .skip(args.len())
                .any(|param| param.default.is_some()))
    {
        return Ok(());
    }
    let mut used = [false; 64];
    let mut named = false;
    for (index, arg) in args.iter_mut().enumerate() {
        let (target, at) = match &mut arg.kind {
            ExprKind::Argument {
                label: Some(label),
                slot,
                ..
            } => {
                named = true;
                *slot = params
                    .iter()
                    .position(|param| param.name.text == label.text && label.text != "_")
                    .ok_or_else(|| {
                        Diagnostic::error(
                            "T013",
                            format!("unknown parameter '{}'", label.text),
                            label.span,
                        )
                    })?;
                (*slot, label.span)
            }
            _ if named => {
                return Err(Diagnostic::error(
                    "T013",
                    "positional argument after named argument",
                    arg.span,
                ));
            }
            _ => (index, arg.span),
        };
        if target >= params.len() {
            return Err(Diagnostic::error("T013", "too many arguments", at));
        }
        if std::mem::replace(&mut used[target], true) {
            return Err(Diagnostic::error(
                "T013",
                format!("duplicate argument '{}'", params[target].name.text),
                at,
            ));
        }
    }
    for (slot, param) in params.iter().enumerate() {
        if !used[slot] {
            let Some(mut value) = param.default.clone() else {
                return Err(Diagnostic::error(
                    "T013",
                    format!("missing argument '{}'", param.name.text),
                    span,
                ));
            };
            value.span = span;
            args.push(Expr {
                span,
                kind: ExprKind::Argument {
                    label: None,
                    slot,
                    value,
                },
            });
        }
    }
    Ok(())
}
