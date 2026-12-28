use super::*;

pub(super) const EXIT_REASON_VARIANTS: &[&str] =
    &["Normal", "Fault", "OutOfMemory", "BudgetExceeded", "Killed"];

pub(super) const REPLY_VARIANTS: &[&str] = &["Ok", "Timeout", "Dead", "Failed", "Cancelled"];

pub(super) const SUBMIT_VARIANTS: &[&str] =
    &["Ok", "TargetFull", "TargetDead", "LocalQuota", "Rejected"];

impl Checker {
    pub(super) fn validate_down_handler(
        &mut self,
        handler_span: Span,
        parameters: &[(String, Type, Span)],
        reply: Option<&(Type, Span)>,
    ) {
        if let Some((_, span)) = reply {
            self.error(
                "T018",
                "'on down' monitor handlers cannot return a reply value",
                *span,
            );
        }
        let valid_sig = parameters.len() == 2
            && matches!(
                parameters[0].1,
                Type::Pid | Type::ActorPid(_) | Type::Unknown
            )
            && matches!(parameters[1].1, Type::ExitReason | Type::Unknown);
        if !valid_sig {
            self.error(
                "T018",
                "'on down' requires (dead: pid<Actor>, reason: ExitReason)",
                handler_span,
            );
        }
    }

    pub(super) fn validate_reply_handler(
        &mut self,
        handler_span: Span,
        parameters: &[(String, Type, Span)],
        reply: Option<&(Type, Span)>,
    ) {
        if let Some((_, span)) = reply {
            self.error(
                "T018",
                "'on reply' completion handlers cannot return a reply value",
                *span,
            );
        }
        let last_reply = parameters.last().and_then(|(_, ty, span)| match ty {
            Type::Reply(inner) => Some((inner.as_ref(), *span)),
            _ => None,
        });
        let valid_sig = parameters.len() >= 2
            && parameters[0].1 == Type::RequestId
            && last_reply.is_some_and(|(inner, _)| {
                matches!(
                    inner,
                    Type::Int
                        | Type::Float
                        | Type::Bool
                        | Type::Unit
                        | Type::List(_)
                        | Type::Map(_, _)
                        | Type::Bytes
                        | Type::String
                        | Type::Json
                        | Type::Struct(_)
                        | Type::Enum(_)
                        | Type::ExitReason
                        | Type::Optional(_)
                        | Type::Pid
                        | Type::ActorPid(_)
                )
            });
        if !valid_sig {
            self.error(
                "T018",
                "'on reply' requires (id: req, [ctx...], res: Reply<T>)",
                handler_span,
            );
            return;
        }
        for (_, ctx_ty, ctx_span) in &parameters[1..parameters.len() - 1] {
            if !matches!(
                ctx_ty,
                Type::Int
                    | Type::Float
                    | Type::Bool
                    | Type::String
                    | Type::Bytes
                    | Type::Json
                    | Type::Pid
                    | Type::ActorPid(_)
                    | Type::Unknown
            ) {
                self.error(
                    "T018",
                    format!(
                        "callback context parameter '{ctx_ty}' is not supported (allowed: int, float, bool, str, bytes, json, pid)"
                    ),
                    *ctx_span,
                );
            }
        }
        if let Some((inner, res_span)) = last_reply {
            if let Type::Struct(name) = inner {
                if !self.expandable_struct(name) {
                    self.error(
                        "T011",
                        "struct completion expansion exceeds 64 total nodes",
                        res_span,
                    );
                }
            } else if let Type::Enum(name) = inner
                && !self.expandable_enum(name)
            {
                self.error(
                    "T011",
                    "enum completion expansion exceeds 64 total nodes",
                    res_span,
                );
            }
            let ctx_len = parameters.len().saturating_sub(2);
            if let Some(nodes) = self.message_nodes(inner)
                && nodes + 2 + ctx_len > 64
            {
                self.error(
                    "T016",
                    "completion handler parameters exceed 64 total nodes",
                    handler_span,
                );
            }
        }
    }

    pub(super) fn check_builtin_enum_path(
        &mut self,
        namespace: &Name,
        member: &Name,
        span: Span,
    ) -> Option<Type> {
        match namespace.text.as_str() {
            "ExitReason" => {
                match member.text.as_str() {
                    "Normal" | "OutOfMemory" | "BudgetExceeded" | "Killed" => {}
                    "Fault" => self.error(
                        "T013",
                        "enum variant 'ExitReason::Fault' expects 1 argument(s)",
                        span,
                    ),
                    _ => self.error(
                        "T012",
                        format!("unknown variant '{}' on enum 'ExitReason'", member.text),
                        member.span,
                    ),
                }
                Some(Type::ExitReason)
            }
            "Reply" => {
                match member.text.as_str() {
                    "Timeout" | "Dead" | "Cancelled" => {}
                    "Ok" | "Failed" => self.error(
                        "T013",
                        format!(
                            "enum variant 'Reply::{}' expects 1 argument(s)",
                            member.text
                        ),
                        span,
                    ),
                    _ => self.error(
                        "T012",
                        format!("unknown variant '{}' on enum 'Reply'", member.text),
                        member.span,
                    ),
                }
                Some(Type::Reply(Box::new(Type::Unknown)))
            }
            "Submit" => {
                match member.text.as_str() {
                    "TargetFull" | "TargetDead" | "LocalQuota" | "Rejected" => {}
                    "Ok" => self.error(
                        "T013",
                        "enum variant 'Submit::Ok' expects 1 argument(s)",
                        span,
                    ),
                    _ => self.error(
                        "T012",
                        format!("unknown variant '{}' on enum 'Submit'", member.text),
                        member.span,
                    ),
                }
                Some(Type::Submit(Box::new(Type::Unknown)))
            }
            _ => None,
        }
    }

    pub(super) fn check_builtin_enum_call(
        &mut self,
        namespace: &Name,
        method: &Name,
        arguments: &[Expr],
        arg_types: &[Type],
        span: Span,
    ) -> Option<Type> {
        match namespace.text.as_str() {
            "ExitReason" => {
                match method.text.as_str() {
                    "Fault" => {
                        if arguments.len() != 1 {
                            self.error(
                                "T013",
                                format!(
                                    "enum variant 'ExitReason::Fault' expects 1 argument(s), found {}",
                                    arguments.len()
                                ),
                                span,
                            );
                        } else {
                            self.require(&arg_types[0], &Type::String, arguments[0].span);
                        }
                    }
                    "Normal" | "OutOfMemory" | "BudgetExceeded" | "Killed" => {
                        self.error(
                            "T013",
                            format!(
                                "unit enum variant 'ExitReason::{}' takes no arguments",
                                method.text
                            ),
                            span,
                        );
                    }
                    _ => self.error(
                        "T012",
                        format!("unknown variant '{}' on enum 'ExitReason'", method.text),
                        method.span,
                    ),
                }
                Some(Type::ExitReason)
            }
            "Reply" => match method.text.as_str() {
                "Ok" => {
                    if arguments.len() != 1 {
                        self.error(
                            "T013",
                            format!(
                                "enum variant 'Reply::Ok' expects 1 argument(s), found {}",
                                arguments.len()
                            ),
                            span,
                        );
                        Some(Type::Reply(Box::new(Type::Unknown)))
                    } else {
                        Some(Type::Reply(Box::new(arg_types[0].clone())))
                    }
                }
                "Failed" => {
                    if arguments.len() != 1 {
                        self.error(
                            "T013",
                            format!(
                                "enum variant 'Reply::Failed' expects 1 argument(s), found {}",
                                arguments.len()
                            ),
                            span,
                        );
                    } else {
                        self.require(&arg_types[0], &Type::ExitReason, arguments[0].span);
                    }
                    Some(Type::Reply(Box::new(Type::Unknown)))
                }
                "Timeout" | "Dead" | "Cancelled" => {
                    self.error(
                        "T013",
                        format!(
                            "unit enum variant 'Reply::{}' takes no arguments",
                            method.text
                        ),
                        span,
                    );
                    Some(Type::Reply(Box::new(Type::Unknown)))
                }
                _ => {
                    self.error(
                        "T012",
                        format!("unknown variant '{}' on enum 'Reply'", method.text),
                        method.span,
                    );
                    Some(Type::Reply(Box::new(Type::Unknown)))
                }
            },
            "Submit" => match method.text.as_str() {
                "Ok" => {
                    if arguments.len() != 1 {
                        self.error(
                            "T013",
                            format!(
                                "enum variant 'Submit::Ok' expects 1 argument(s), found {}",
                                arguments.len()
                            ),
                            span,
                        );
                        Some(Type::Submit(Box::new(Type::Unknown)))
                    } else {
                        Some(Type::Submit(Box::new(arg_types[0].clone())))
                    }
                }
                "TargetFull" | "TargetDead" | "LocalQuota" | "Rejected" => {
                    self.error(
                        "T013",
                        format!(
                            "unit enum variant 'Submit::{}' takes no arguments",
                            method.text
                        ),
                        span,
                    );
                    Some(Type::Submit(Box::new(Type::Unknown)))
                }
                _ => {
                    self.error(
                        "T012",
                        format!("unknown variant '{}' on enum 'Submit'", method.text),
                        method.span,
                    );
                    Some(Type::Submit(Box::new(Type::Unknown)))
                }
            },
            _ => None,
        }
    }

    pub(super) fn check_builtin_enum_pattern(
        &mut self,
        enum_name: &Name,
        variant: &Name,
        args: &EnumPatternArgs,
        ctx: crate::pattern::PatternMatchCtx<'_>,
        seen: &mut HashSet<String>,
        arm_scope: &mut HashMap<String, usize>,
    ) -> bool {
        let crate::pattern::PatternMatchCtx {
            pat_span,
            scrutinee_ty,
            body_span,
        } = ctx;
        match enum_name.text.as_str() {
            "ExitReason" => {
                self.require(&Type::ExitReason, scrutinee_ty, pat_span);
                match (variant.text.as_str(), args) {
                    (
                        "Normal" | "OutOfMemory" | "BudgetExceeded" | "Killed",
                        EnumPatternArgs::Unit,
                    ) => {}
                    ("Normal" | "OutOfMemory" | "BudgetExceeded" | "Killed", _) => {
                        self.error(
                            "T013",
                            format!(
                                "unit enum variant 'ExitReason::{}' has no fields to destructure",
                                variant.text
                            ),
                            pat_span,
                        );
                    }
                    ("Fault", EnumPatternArgs::Tuple(bindings)) => {
                        if bindings.len() != 1 {
                            self.error(
                                "T013",
                                format!(
                                    "enum variant 'ExitReason::Fault' expects 1 binding(s), found {}",
                                    bindings.len()
                                ),
                                pat_span,
                            );
                        }
                        if let Some(subpat) = bindings.first() {
                            self.check_pattern(
                                subpat,
                                &Type::String,
                                body_span,
                                false,
                                seen,
                                arm_scope,
                            );
                        }
                    }
                    ("Fault", _) => {
                        self.error(
                            "T013",
                            "pattern shape does not match variant 'ExitReason::Fault'",
                            pat_span,
                        );
                    }
                    _ => {
                        self.error(
                            "T012",
                            format!("unknown variant '{}' on enum 'ExitReason'", variant.text),
                            variant.span,
                        );
                    }
                }
                true
            }
            "Reply" => {
                let inner_ty = match scrutinee_ty {
                    Type::Reply(inner) => (**inner).clone(),
                    Type::Unknown => Type::Unknown,
                    other => {
                        self.error(
                            "T005",
                            format!("expected Reply<T>, found {other}"),
                            pat_span,
                        );
                        Type::Unknown
                    }
                };
                match (variant.text.as_str(), args) {
                    ("Timeout" | "Dead" | "Cancelled", EnumPatternArgs::Unit) => {}
                    ("Timeout" | "Dead" | "Cancelled", _) => {
                        self.error(
                            "T013",
                            format!(
                                "unit enum variant 'Reply::{}' has no fields to destructure",
                                variant.text
                            ),
                            pat_span,
                        );
                    }
                    ("Ok", EnumPatternArgs::Tuple(bindings)) => {
                        if bindings.len() != 1 {
                            self.error(
                                "T013",
                                format!(
                                    "enum variant 'Reply::Ok' expects 1 binding(s), found {}",
                                    bindings.len()
                                ),
                                pat_span,
                            );
                        }
                        if let Some(subpat) = bindings.first() {
                            self.check_pattern(
                                subpat, &inner_ty, body_span, false, seen, arm_scope,
                            );
                        }
                    }
                    ("Failed", EnumPatternArgs::Tuple(bindings)) => {
                        if bindings.len() != 1 {
                            self.error(
                                "T013",
                                format!(
                                    "enum variant 'Reply::Failed' expects 1 binding(s), found {}",
                                    bindings.len()
                                ),
                                pat_span,
                            );
                        }
                        if let Some(subpat) = bindings.first() {
                            self.check_pattern(
                                subpat,
                                &Type::ExitReason,
                                body_span,
                                false,
                                seen,
                                arm_scope,
                            );
                        }
                    }
                    ("Ok" | "Failed", _) => {
                        self.error(
                            "T013",
                            format!(
                                "pattern shape does not match variant 'Reply::{}'",
                                variant.text
                            ),
                            pat_span,
                        );
                    }
                    _ => {
                        self.error(
                            "T012",
                            format!("unknown variant '{}' on enum 'Reply'", variant.text),
                            variant.span,
                        );
                    }
                }
                true
            }
            "Submit" => {
                let inner_ty = match scrutinee_ty {
                    Type::Submit(inner) => (**inner).clone(),
                    Type::Unknown => Type::Unknown,
                    other => {
                        self.error(
                            "T005",
                            format!("expected Submit<T>, found {other}"),
                            pat_span,
                        );
                        Type::Unknown
                    }
                };
                match (variant.text.as_str(), args) {
                    (
                        "TargetFull" | "TargetDead" | "LocalQuota" | "Rejected",
                        EnumPatternArgs::Unit,
                    ) => {}
                    ("TargetFull" | "TargetDead" | "LocalQuota" | "Rejected", _) => {
                        self.error(
                            "T013",
                            format!(
                                "unit enum variant 'Submit::{}' has no fields to destructure",
                                variant.text
                            ),
                            pat_span,
                        );
                    }
                    ("Ok", EnumPatternArgs::Tuple(bindings)) => {
                        if bindings.len() != 1 {
                            self.error(
                                "T013",
                                format!(
                                    "enum variant 'Submit::Ok' expects 1 binding(s), found {}",
                                    bindings.len()
                                ),
                                pat_span,
                            );
                        }
                        if let Some(subpat) = bindings.first() {
                            self.check_pattern(
                                subpat, &inner_ty, body_span, false, seen, arm_scope,
                            );
                        }
                    }
                    ("Ok", _) => {
                        self.error(
                            "T013",
                            "pattern shape does not match variant 'Submit::Ok'",
                            pat_span,
                        );
                    }
                    _ => {
                        self.error(
                            "T012",
                            format!("unknown variant '{}' on enum 'Submit'", variant.text),
                            variant.span,
                        );
                    }
                }
                true
            }
            _ => false,
        }
    }
}
