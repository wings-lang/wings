use super::*;
use stdlib::{Builtin, Kind, Lowering, Method};

pub(super) fn receiver_kind(ty: &Type) -> Option<Kind> {
    Some(match ty {
        Type::Int => Kind::Int,
        Type::Duration => Kind::Duration,
        Type::Size => Kind::Size,
        Type::String => Kind::Str,
        Type::Float => Kind::Float,
        Type::Bool => Kind::Bool,
        Type::Bytes => Kind::Bytes,
        Type::Json => Kind::Json,
        Type::List(inner) if matches!(inner.as_ref(), Type::String) => Kind::Items(&Kind::Str),
        Type::List(_) | Type::EmptyList => Kind::List,
        Type::Map(..) | Type::EmptyMap => Kind::Map,
        _ => return None,
    })
}

fn instantiate(kind: Kind, receiver: &Type) -> Type {
    match kind {
        Kind::Str => Type::String,
        Kind::Int => Type::Int,
        Kind::Duration => Type::Duration,
        Kind::Size => Type::Size,
        Kind::Float => Type::Float,
        Kind::Bool => Type::Bool,
        Kind::Bytes => Type::Bytes,
        Kind::Json => Type::Json,
        Kind::Optional(inner) => Type::Optional(Box::new(instantiate(*inner, receiver))),
        Kind::Items(inner) => Type::List(Box::new(instantiate(*inner, receiver))),
        Kind::Map | Kind::List => receiver.clone(),
        Kind::Element
        | Kind::Mapped
        | Kind::Decoded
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
    pub(super) fn typed_json(
        &mut self,
        namespace: &Name,
        method: &Name,
        arguments: &[Type],
        span: Span,
    ) -> Type {
        let name = if method.text == "$decode" {
            "decode"
        } else {
            "encode"
        };
        if let Some(entry) = stdlib::constructor("json", name) {
            self.builtin_calls
                .insert((self.source_id(), method.span), entry);
        }
        let [input] = arguments else {
            self.error("T013", "JSON conversion requires one argument", span);
            return Type::Unknown;
        };
        let (output, payload) = if method.text == "$decode" {
            self.require(input, &Type::String, span);
            let result = Type::Enum(namespace.text.clone());
            let Some((item, Type::String)) = self.result_parts(&result) else {
                self.error("T005", "expected json::decode::<T>(text)", span);
                return Type::Unknown;
            };
            (result, item)
        } else {
            (Type::Json, input)
        };
        if !self.json_shape(payload, 0, 0, &mut 64) {
            self.error("T005", format!("unsupported JSON shape '{payload}': expected scalars, structs, nullable fields or lists within the static expansion limit"), span);
            return Type::Unknown;
        }
        output
    }

    fn json_shape(&self, ty: &Type, depth: usize, lists: usize, remaining: &mut usize) -> bool {
        if depth > 32 || lists > 7 || *remaining == 0 {
            return false;
        }
        *remaining -= 1;
        match ty {
            Type::Int | Type::Bool | Type::Float | Type::String => true,
            Type::Optional(item) => self.json_shape(item, depth, lists, remaining),
            Type::List(item) => self.json_shape(item, depth + 1, lists + 1, remaining),
            Type::Struct(name) => self.structs.get(name).is_some_and(|(_, fields)| {
                fields
                    .iter()
                    .all(|(_, field)| self.json_shape(field, depth + 1, lists, remaining))
            }),
            _ => false,
        }
    }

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
                Lowering::Method(Method::MapLen | Method::MapEmpty) => {}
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

    pub(super) fn check_opaque_raw_method(
        &mut self,
        name: &str,
        repr: OpaqueRepr,
        method_span: Span,
        arg_count: usize,
        call_span: Span,
    ) -> Type {
        if let Some(&(_, decl_source, _)) = self.opaque_types.get(name)
            && decl_source != self.source_id()
        {
            self.error(
                "T008",
                format!(
                    "opaque type '{name}' can only be unwrapped with '.raw()' inside its defining module"
                ),
                method_span,
            );
        }
        if arg_count != 0 {
            self.error(
                "T013",
                format!("method 'raw' expects 0 argument(s), found {arg_count}"),
                call_span,
            );
        }
        match repr {
            OpaqueRepr::Int => Type::Int,
            OpaqueRepr::String => Type::String,
        }
    }

    pub(super) fn check_opaque_constructor(
        &mut self,
        callee: &Name,
        arguments: &[Expr],
        arg_types: &[Type],
        call_span: Span,
    ) -> Option<Type> {
        let (sym, decl_source, repr) = self
            .opaque_types
            .get(&callee.text)
            .copied()
            .filter(|_| self.type_name_visible(&callee.text))?;
        self.references.push(Reference {
            source: self.source_id(),
            span: callee.span,
            symbol: sym,
        });
        if decl_source != self.source_id() {
            self.error(
                "T008",
                format!(
                    "opaque type '{}' can only be constructed inside its defining module",
                    callee.text
                ),
                callee.span,
            );
        }
        if arguments.len() != 1 {
            self.error(
                "T013",
                format!(
                    "opaque type '{}' constructor expects 1 argument, found {}",
                    callee.text,
                    arguments.len()
                ),
                call_span,
            );
        }
        let expected = match repr {
            OpaqueRepr::Int => Type::Int,
            OpaqueRepr::String => Type::String,
        };
        if let (Some(actual), Some(arg)) = (arg_types.first(), arguments.first()) {
            self.require(actual, &expected, arg.span);
        }
        Some(Type::Opaque(callee.text.clone(), repr))
    }

    pub(super) fn check_builtin_call(
        &mut self,
        callee: &Name,
        arguments: &[Expr],
        arg_types: &[Type],
        expr_span: Span,
    ) -> Type {
        match callee.text.as_str() {
            "gc" => {
                if !arguments.is_empty() {
                    self.error("T013", "gc() takes no arguments", expr_span);
                }
                Type::Unit
            }
            "defer_reply" => {
                if !self.effects_allowed || self.in_one_way_handler {
                    self.error(
                        "T018",
                        "'defer_reply()' is only supported in request handlers returning '-> T'",
                        expr_span,
                    );
                    return Type::Unknown;
                }
                if !arguments.is_empty() {
                    self.error("T013", "defer_reply() takes no arguments", expr_span);
                }
                let reply_ty = self.current_return_type.clone().unwrap_or(Type::Unknown);
                Type::ReplyTo(Box::new(reply_ty))
            }
            "fail" => {
                if arguments.len() > 1 {
                    self.error(
                        "T013",
                        format!("fail expects 0 or 1 argument(s), found {}", arguments.len()),
                        expr_span,
                    );
                } else if let Some(arg) = arguments.first() {
                    self.require(&arg_types[0], &Type::String, arg.span);
                }
                Type::Never
            }
            "hostcall" => {
                if !self.effects_allowed {
                    self.error(
                        "T018",
                        "'hostcall(...)' is only supported in handlers",
                        expr_span,
                    );
                }
                if arguments.len() != 3 {
                    self.error(
                        "T013",
                        format!("hostcall expects 3 argument(s), found {}", arguments.len()),
                        expr_span,
                    );
                } else {
                    self.require(&arg_types[0], &Type::String, arguments[0].span);
                    self.host_requirement(&arguments[0], false);
                    self.require(&arg_types[1], &Type::Bytes, arguments[1].span);
                    self.require(&arg_types[2], &Type::Duration, arguments[2].span);
                }
                Type::Bytes
            }
            _ => {
                self.error(
                    "T012",
                    format!("unknown function '{}'", callee.text),
                    callee.span,
                );
                Type::Unknown
            }
        }
    }
}
