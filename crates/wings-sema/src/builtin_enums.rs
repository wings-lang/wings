use super::*;
use wings_syntax::ast::{ByteIntWidth, BytePatternKind, BytePatternLength};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum PatternCase<'pattern> {
    Fallback,
    Null,
    NonNull,
    Integer(i64),
    Boolean(bool),
    String(&'pattern str),
    EmptyList,
    NonemptyList,
    EnumVariant(&'pattern str),
}

fn pattern_is_nested_irrefutable(pattern: &MatchPattern) -> bool {
    matches!(
        pattern,
        MatchPattern::Wildcard(_) | MatchPattern::Binding(_)
    )
}

fn enum_args_irrefutable(args: &EnumPatternArgs) -> bool {
    match args {
        EnumPatternArgs::Unit => true,
        EnumPatternArgs::Tuple(pats) => pats.iter().all(pattern_is_nested_irrefutable),
        EnumPatternArgs::Named(fields) => {
            fields.iter().all(|(_, p)| pattern_is_nested_irrefutable(p))
        }
    }
}

pub(super) fn pattern_case<'pattern>(
    pattern: &'pattern MatchPattern,
    scrutinee_ty: &Type,
) -> Option<PatternCase<'pattern>> {
    match pattern {
        MatchPattern::Wildcard(_) => Some(PatternCase::Fallback),
        MatchPattern::Bytes(parts, _) => {
            let rest = matches!(parts.as_slice(), [p] if matches!(p.kind, BytePatternKind::RestBytes { .. }));
            rest.then_some(PatternCase::Fallback)
        }
        MatchPattern::Binding(_) => {
            if matches!(scrutinee_ty, Type::Optional(_)) {
                Some(PatternCase::NonNull)
            } else {
                Some(PatternCase::Fallback)
            }
        }
        MatchPattern::Null(_) => Some(PatternCase::Null),
        MatchPattern::Integer(value, _) => Some(PatternCase::Integer(*value)),
        MatchPattern::Boolean(value, _) => Some(PatternCase::Boolean(*value)),
        MatchPattern::String(value, _) => Some(PatternCase::String(value)),
        MatchPattern::EmptyList(_) => Some(PatternCase::EmptyList),
        MatchPattern::ConsList { head, tail, .. } => {
            if pattern_is_nested_irrefutable(head) && pattern_is_nested_irrefutable(tail) {
                Some(PatternCase::NonemptyList)
            } else {
                None
            }
        }
        MatchPattern::Or { .. } => None,
        MatchPattern::EnumVariant { variant, args, .. } => {
            if enum_args_irrefutable(args) {
                Some(PatternCase::EnumVariant(&variant.text))
            } else {
                None
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) enum BytePatternKey<'pattern> {
    Int(ByteIntWidth),
    IntLiteral(ByteIntWidth, i64),
    BytesLiteral(&'pattern [u8]),
    SizedConst(i64),
    SizedName(&'pattern str),
    Rest,
}

/// Span- and binding-name-insensitive pattern shape used to detect repeated
/// nested arms that do not have a shallow `PatternCase`.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) enum PatternKey<'pattern> {
    Bytes(Vec<BytePatternKey<'pattern>>),
    Wildcard,
    Null,
    Integer(i64),
    Boolean(bool),
    String(&'pattern str),
    EmptyList,
    ConsList(Box<PatternKey<'pattern>>, Box<PatternKey<'pattern>>),
    Or(Vec<PatternKey<'pattern>>),
    EnumVariant(&'pattern str, &'pattern str, EnumArgsKey<'pattern>),
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) enum EnumArgsKey<'pattern> {
    Unit,
    Tuple(Vec<PatternKey<'pattern>>),
    Named(Vec<(&'pattern str, PatternKey<'pattern>)>),
}

pub(super) fn pattern_key(pattern: &MatchPattern) -> PatternKey<'_> {
    match pattern {
        MatchPattern::Wildcard(_) | MatchPattern::Binding(_) => PatternKey::Wildcard,
        MatchPattern::Bytes(parts, _) => PatternKey::Bytes(
            parts
                .iter()
                .map(|part| match &part.kind {
                    BytePatternKind::Int { width, .. } => BytePatternKey::Int(*width),
                    BytePatternKind::IntLiteral { width, value } => {
                        BytePatternKey::IntLiteral(*width, *value)
                    }
                    BytePatternKind::BytesLiteral(bytes) => BytePatternKey::BytesLiteral(bytes),
                    BytePatternKind::SizedBytes { length, .. } => match length {
                        BytePatternLength::Const(v, _) => BytePatternKey::SizedConst(*v),
                        BytePatternLength::Name(n) => BytePatternKey::SizedName(&n.text),
                    },
                    BytePatternKind::RestBytes { .. } => BytePatternKey::Rest,
                })
                .collect(),
        ),
        MatchPattern::Null(_) => PatternKey::Null,
        MatchPattern::Integer(value, _) => PatternKey::Integer(*value),
        MatchPattern::Boolean(value, _) => PatternKey::Boolean(*value),
        MatchPattern::String(value, _) => PatternKey::String(value),
        MatchPattern::EmptyList(_) => PatternKey::EmptyList,
        MatchPattern::ConsList { head, tail, .. } => {
            PatternKey::ConsList(Box::new(pattern_key(head)), Box::new(pattern_key(tail)))
        }
        MatchPattern::Or { patterns, .. } => {
            PatternKey::Or(patterns.iter().map(pattern_key).collect())
        }
        MatchPattern::EnumVariant {
            enum_name,
            variant,
            args,
            ..
        } => {
            let args = match args {
                EnumPatternArgs::Unit => EnumArgsKey::Unit,
                EnumPatternArgs::Tuple(patterns) => {
                    EnumArgsKey::Tuple(patterns.iter().map(pattern_key).collect())
                }
                EnumPatternArgs::Named(fields) => {
                    let mut fields: Vec<_> = fields
                        .iter()
                        .map(|(name, pattern)| (name.text.as_str(), pattern_key(pattern)))
                        .collect();
                    fields.sort_unstable_by(|left, right| left.0.cmp(right.0));
                    EnumArgsKey::Named(fields)
                }
            };
            PatternKey::EnumVariant(&enum_name.text, &variant.text, args)
        }
    }
}

pub(super) const EXIT_REASON_VARIANTS: &[&str] =
    &["Normal", "Fault", "OutOfMemory", "BudgetExceeded", "Killed"];

pub(super) const REPLY_VARIANTS: &[&str] = &["Ok", "Timeout", "Dead", "Failed", "Cancelled"];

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
            } else if let Type::Enum(name) = inner {
                if !self.expandable_enum(name) {
                    self.error(
                        "T011",
                        "enum completion expansion exceeds 64 total nodes",
                        res_span,
                    );
                }
            }
            let ctx_len = parameters.len().saturating_sub(2);
            if let Some(nodes) = self.message_nodes(inner) {
                if nodes + 2 + ctx_len > 64 {
                    self.error(
                        "T016",
                        "completion handler parameters exceed 64 total nodes",
                        handler_span,
                    );
                }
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
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_builtin_enum_pattern(
        &mut self,
        enum_name: &Name,
        variant: &Name,
        args: &EnumPatternArgs,
        pat_span: Span,
        scrutinee_ty: &Type,
        body_span: Span,
        seen: &mut HashSet<String>,
        arm_scope: &mut HashMap<String, usize>,
    ) -> bool {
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
            _ => false,
        }
    }
}
