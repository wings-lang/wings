use super::*;
use stdlib::{Builtin, Kind, Lowering, Method};

pub(super) fn receiver_kind(ty: &Type) -> Option<Kind> {
    Some(match ty {
        Type::Int => Kind::Int,
        Type::String => Kind::Str,
        Type::Float => Kind::Float,
        Type::Bool => Kind::Bool,
        Type::Bytes => Kind::Bytes,
        Type::Json => Kind::Json,
        Type::List(_) | Type::EmptyList => Kind::List,
        Type::Map(..) | Type::EmptyMap => Kind::Map,
        _ => return None,
    })
}

fn instantiate(kind: Kind, receiver: &Type) -> Type {
    match kind {
        Kind::Str => Type::String,
        Kind::Int => Type::Int,
        Kind::Float => Type::Float,
        Kind::Bool => Type::Bool,
        Kind::Bytes => Type::Bytes,
        Kind::Json => Type::Json,
        Kind::Optional(inner) => Type::Optional(Box::new(instantiate(*inner, receiver))),
        Kind::Items(inner) => Type::List(Box::new(instantiate(*inner, receiver))),
        Kind::Map | Kind::List => receiver.clone(),
        Kind::Element
        | Kind::Mapped
        | Kind::Accumulator
        | Kind::Predicate
        | Kind::Transform
        | Kind::Step
        | Kind::MapStep => Type::Unknown,
        Kind::Key | Kind::Value => match receiver {
            Type::Map(key, _) if kind == Kind::Key => key.as_ref().clone(),
            Type::Map(_, value) => value.as_ref().clone(),
            _ => Type::Unknown,
        },
    }
}

impl Checker {
    pub(super) fn check_builtin(
        &mut self,
        entry: &'static Builtin,
        receiver: Option<(&Type, Span)>,
        method: &Name,
        arguments: &[Expr],
        types: &[Type],
        span: Span,
    ) -> Type {
        let source = self.source_id();
        self.builtin_calls.insert((source, method.span), entry);
        let (mut container, receiver_span) = receiver.unwrap_or((&Type::Unit, span));
        if arguments.len() != entry.parameters.len() {
            let expected = entry.parameters.len();
            let description = if entry.is_static {
                let noun = if expected == 1 {
                    "argument"
                } else {
                    "arguments"
                };
                format!("{} expects {expected} {noun}", entry.label())
            } else {
                format!("method '{}' expects {expected} argument(s)", entry.name)
            };
            self.error(
                "T013",
                format!("{description}, found {}", arguments.len()),
                span,
            );
            return Type::Unknown;
        }
        let inferred;
        if let Type::EmptyMap = container {
            match entry.lowering {
                Lowering::Method(Method::MapLen) => {}
                Lowering::Method(Method::MapSet) => {
                    if !self.validate_map_key_value(&types[0], &types[1], span) {
                        return Type::Unknown;
                    }
                    self.map_types.insert(
                        (source, receiver_span),
                        (types[0].clone(), types[1].clone()),
                    );
                    inferred = Type::Map(Box::new(types[0].clone()), Box::new(types[1].clone()));
                    container = &inferred;
                }
                _ => {
                    self.error("T002", "cannot call map method on unannotated empty map '#{}'; add a ': map<K, V>' annotation", span);
                    return Type::Unknown;
                }
            }
        }
        if let Type::Map(key, value) = container {
            self.map_types.insert(
                (source, span),
                (key.as_ref().clone(), value.as_ref().clone()),
            );
        }
        for ((actual, kind), argument) in types.iter().zip(entry.parameters).zip(arguments) {
            self.require(actual, &instantiate(*kind, container), argument.span);
        }
        instantiate(entry.result, container)
    }
}
