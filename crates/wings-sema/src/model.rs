use std::collections::HashMap;

use wings_source::{Diagnostic, SourceId, Span};
use wings_syntax::Parse;
pub use wings_syntax::ast::{ByteIntWidth, HandlerKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpaqueRepr {
    Int,
    String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Type {
    Tuple(Vec<Type>),
    Int,
    Duration,
    Size,
    Float,
    Bool,
    Unit,
    List(Box<Type>),
    EmptyList,
    Map(Box<Type>, Box<Type>),
    EmptyMap,
    Bytes,
    String,
    Json,
    Opaque(String, OpaqueRepr),
    Struct(String),
    Enum(String),
    Pid,
    ActorPid(String),
    ServicePid(String),
    Optional(Box<Type>),
    ExitReason,
    Reply(Box<Type>),
    ReplyTo(Box<Type>),
    Submit(Box<Type>),
    Null,
    RequestId,
    Timer,
    Monitor,
    Never,
    Function {
        parameters: Vec<(String, Type)>,
        result: Box<Type>,
    },
    Message {
        parameters: Vec<(String, Type)>,
        reply: Option<Box<Type>>,
        kind: HandlerKind,
        is_pub: bool,
    },
    Unknown,
}

impl Type {
    pub fn contains_request_id(&self) -> bool {
        match self {
            Self::RequestId | Self::Timer | Self::Monitor | Self::ReplyTo(_) => true,
            Self::Tuple(items) => items.iter().any(Self::contains_request_id),
            Self::Optional(inner)
            | Self::List(inner)
            | Self::Reply(inner)
            | Self::Submit(inner) => inner.contains_request_id(),
            Self::Map(key, value) => key.contains_request_id() || value.contains_request_id(),
            _ => false,
        }
    }

    pub fn contains_function(&self) -> bool {
        match self {
            Self::Function { .. } => true,
            Self::Tuple(items) => items.iter().any(Self::contains_function),
            Self::Optional(inner)
            | Self::List(inner)
            | Self::Reply(inner)
            | Self::ReplyTo(inner)
            | Self::Submit(inner) => inner.contains_function(),
            Self::Map(key, value) => key.contains_function() || value.contains_function(),
            _ => false,
        }
    }

    pub fn contains_service_pid(&self) -> bool {
        match self {
            Self::ServicePid(_) => true,
            Self::Tuple(items) => items.iter().any(Self::contains_service_pid),
            Self::Optional(inner)
            | Self::List(inner)
            | Self::Reply(inner)
            | Self::ReplyTo(inner)
            | Self::Submit(inner) => inner.contains_service_pid(),
            Self::Map(key, value) => key.contains_service_pid() || value.contains_service_pid(),
            Self::Function { parameters, result } => {
                parameters.iter().any(|(_, ty)| ty.contains_service_pid())
                    || result.contains_service_pid()
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for Type {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Int => formatter.write_str("int"),
            Self::Duration => formatter.write_str("duration"),
            Self::Size => formatter.write_str("size"),
            Self::Float => formatter.write_str("float"),
            Self::Bool => formatter.write_str("bool"),
            Self::Unit => formatter.write_str("()"),
            Self::Tuple(items) => write!(
                formatter,
                "({})",
                items
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::List(inner) => write!(formatter, "[{inner}]"),
            Self::EmptyList => formatter.write_str("[]"),
            Self::Map(key, value) => write!(formatter, "map<{key}, {value}>"),
            Self::EmptyMap => formatter.write_str("#{}"),
            Self::Bytes => formatter.write_str("bytes"),
            Self::String => formatter.write_str("str"),
            Self::Json => formatter.write_str("json"),
            Self::Struct(name) | Self::Enum(name) | Self::Opaque(name, _) => {
                formatter.write_str(name)
            }
            Self::Pid => formatter.write_str("pid"),
            Self::ActorPid(name) | Self::ServicePid(name) => write!(formatter, "pid<{name}>"),
            Self::Optional(inner) => write!(formatter, "{inner}?"),
            Self::ExitReason => formatter.write_str("ExitReason"),
            Self::Reply(inner) => write!(formatter, "Reply<{inner}>"),
            Self::ReplyTo(inner) => write!(formatter, "ReplyTo<{inner}>"),
            Self::Submit(inner) => write!(formatter, "Submit<{inner}>"),
            Self::Null => formatter.write_str("null"),
            Self::RequestId => formatter.write_str("req"),
            Self::Timer => formatter.write_str("timer"),
            Self::Monitor => formatter.write_str("mon"),
            Self::Never => formatter.write_str("!"),
            Self::Function { parameters, result } => {
                if !parameters.is_empty() && parameters.iter().all(|(name, _)| name == "_") {
                    formatter.write_str("fn(")?;
                    for (index, (_, ty)) in parameters.iter().enumerate() {
                        if index != 0 {
                            formatter.write_str(", ")?;
                        }
                        write!(formatter, "{ty}")?;
                    }
                    write!(formatter, ") -> {result}")
                } else {
                    formatter.write_str("(")?;
                    for (index, (name, ty)) in parameters.iter().enumerate() {
                        if index != 0 {
                            formatter.write_str(", ")?;
                        }
                        write!(formatter, "{name}: {ty}")?;
                    }
                    write!(formatter, ") -> {result}")
                }
            }
            Self::Message {
                parameters,
                reply,
                kind,
                ..
            } => {
                formatter.write_str("(")?;
                for (index, (name, ty)) in parameters.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{name}: {ty}")?;
                }
                formatter.write_str(")")?;
                match kind {
                    HandlerKind::Reply => formatter.write_str(" (reply)"),
                    HandlerKind::Down => formatter.write_str(" (down)"),
                    HandlerKind::Request => {
                        if let Some(ty) = reply {
                            write!(formatter, " -> {ty}")
                        } else {
                            formatter.write_str(" (request)")
                        }
                    }
                    HandlerKind::Message => formatter.write_str(" (one-way)"),
                }
            }
            Self::Unknown => formatter.write_str("unknown"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolKind {
    Actor,
    Service,
    Struct,
    Enum,
    EnumVariant,
    Const,
    TypeAlias,
    Handler,
    Function,
    Parameter,
    State,
    Local,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ConstValue {
    Int(i64),
    Duration(i64),
    Size(i64),
    Float(f64),
    Bool(bool),
}

impl ConstValue {
    pub fn ty(self) -> Type {
        match self {
            Self::Int(_) => Type::Int,
            Self::Duration(_) => Type::Duration,
            Self::Size(_) => Type::Size,
            Self::Float(_) => Type::Float,
            Self::Bool(_) => Type::Bool,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Symbol {
    pub source: SourceId,
    pub name: String,
    pub kind: SymbolKind,
    pub ty: Type,
    pub span: Span,
    pub scope: Span,
}

#[derive(Clone, Debug)]
pub struct Reference {
    pub source: SourceId,
    pub span: Span,
    pub symbol: usize,
}

/// One struct declaration with its resolved field types, in declaration
/// order.
#[derive(Clone, Debug)]
pub struct StructSchema {
    pub name: String,
    pub fields: Vec<(String, Type)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnumVariantFieldsSchema {
    Unit,
    Tuple(Vec<Type>),
    Named(Vec<(String, Type)>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumVariantSchema {
    pub name: String,
    pub fields: EnumVariantFieldsSchema,
    pub value: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumSchema {
    pub name: String,
    pub repr: Option<ByteIntWidth>,
    pub variants: Vec<EnumVariantSchema>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeDeclKind {
    Struct(usize),
    Enum(usize),
}

/// A handler's resolved signature: parameter names with types in declaration
/// order, the reply type when declared, and its explicit entry kind.
#[derive(Clone, Debug)]
pub struct HandlerSignature {
    pub parameters: Vec<(String, Type)>,
    pub reply: Option<Type>,
    pub kind: HandlerKind,
    pub is_pub: bool,
}

/// A managed function's resolved signature.
#[derive(Clone, Debug)]
pub struct FunctionSignature {
    pub parameters: Vec<(String, Type)>,
    pub result: Type,
}

pub(crate) fn declaration_counts(program: &wings_syntax::ast::Program) -> (usize, usize, usize) {
    (
        program.actors.len(),
        program.supervisors.len(),
        program.functions.len(),
    )
}

/// Per-actor resolved declaration tables, parallel to the actor's AST
/// declarations. Structs merge the shared top-level declarations ahead of
/// the actor-local ones, matching record-schema registration order.
///
/// Entries are only positionally aligned with their AST declarations when
/// the analysis is diagnostic-free: semantic errors can skip registrations,
/// and consumers reject dirty analyses before reading these tables.
#[derive(Clone, Debug, Default)]
pub struct ActorTables {
    pub targets: std::collections::BTreeSet<String>,
    pub mock_host: Option<String>,
    pub reject_host: Option<String>,
    pub native: Vec<wings_analysis::native::Library>,
    pub capabilities: std::collections::BTreeMap<(String, bool), Span>,
    pub init_parameters: Vec<(String, Type)>,
    pub structs: Vec<StructSchema>,
    pub enums: Vec<EnumSchema>,
    pub type_order: Vec<TypeDeclKind>,
    pub handlers: Vec<HandlerSignature>,
    pub functions: Vec<FunctionSignature>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupervisorStrategy {
    OneForOne,
    OneForAll,
    RestForOne,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildRestart {
    Permanent,
    Transient,
    Temporary,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupervisorChildSchema {
    pub name: String,
    pub actor: String,
    pub restart: ChildRestart,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicChildSchema {
    pub actor: String,
    pub restart: ChildRestart,
    pub max_children: u32,
}

#[derive(Clone, Debug)]
pub struct SupervisorSchema {
    pub strategy: SupervisorStrategy,
    pub max_restarts: u32,
    pub within_ms: u64,
    pub init_parameters: Vec<(String, Type)>,
    pub structs: Vec<StructSchema>,
    pub enums: Vec<EnumSchema>,
    pub type_order: Vec<TypeDeclKind>,
    pub children: Vec<SupervisorChildSchema>,
    pub dynamic: Option<DynamicChildSchema>,
}

#[derive(Clone, Debug, Default)]
pub struct InstanceTypes {
    pub optional_expr_types: HashMap<(SourceId, Span), Type>,
    pub list_elem_types: HashMap<(SourceId, Span), Type>,
    pub map_types: HashMap<(SourceId, Span), (Type, Type)>,
    pub reply_inner_types: HashMap<(SourceId, Span), Type>,
    pub reply_expr_types: HashMap<(SourceId, Span), Type>,
    pub handle_cancel_kinds: HashMap<(SourceId, Span), u8>,
}

#[derive(Clone, Debug)]
pub struct Analysis {
    pub builtin_calls: HashMap<(SourceId, Span), &'static wings_stdlib::Builtin>,
    pub instance_types: HashMap<String, InstanceTypes>,
    pub http_route: Option<String>,
    pub rpc: Option<Vec<String>>,
    pub sources: crate::ProgramSources,
    /// Line-start offsets for each analyzed source, used for source locations in artifacts.
    pub source_lines: HashMap<SourceId, Vec<usize>>,
    /// Source file paths keyed by [`SourceId`], used for debug line tables.
    pub source_files: HashMap<SourceId, String>,
    /// Source files owned by the root package (excluding all dependency packages).
    pub root_sources: Option<std::collections::HashSet<SourceId>>,
    pub actor_exports: Vec<(String, String)>,
    pub target: Option<crate::project::Target>,
    pub parsed: Parse,
    pub diagnostics: Vec<Diagnostic>,
    pub symbols: Vec<Symbol>,
    pub references: Vec<Reference>,
    pub shorthand_spans: std::collections::HashSet<(usize, usize)>,
    pub actor_states: Vec<Vec<(String, Type)>>,
    pub actor_tables: Vec<ActorTables>,
    pub supervisor_schemas: Vec<SupervisorSchema>,
    pub functions: Vec<FunctionSignature>,
    pub target_actors: HashMap<(SourceId, Span), String>,
    pub target_services: HashMap<(SourceId, Span), String>,
    pub service_injections: HashMap<(SourceId, Span), (String, String)>,
    pub optional_service_injections: std::collections::HashSet<(SourceId, Span)>,
    pub services: std::collections::BTreeMap<String, crate::service_contract::ServiceContract>,
    pub actor_implements: std::collections::BTreeMap<String, Vec<String>>,
    pub optional_expr_types: HashMap<(SourceId, Span), Type>,
    pub list_elem_types: HashMap<(SourceId, Span), Type>,
    pub map_types: HashMap<(SourceId, Span), (Type, Type)>,
    pub const_values: HashMap<String, ConstValue>,
    pub opaque_types: std::collections::HashSet<String>,
    /// Resolved `Reply<T>` inner types for constructor expressions whose own
    /// arguments cannot determine the payload type (`Reply::Failed` and the
    /// unit variants), keyed by the constructor expression span.
    pub reply_inner_types: HashMap<(SourceId, Span), Type>,
    /// Joined concrete `Reply<T>` types of expressions, mirroring
    /// `optional_expr_types`: lowering coerces every branch of `if`/`match`
    /// expressions into this single record schema.
    pub reply_expr_types: HashMap<(SourceId, Span), Type>,
    pub handle_cancel_kinds: HashMap<(SourceId, Span), u8>,
}

impl Analysis {
    /// 1-based source line containing `offset` in `source`.
    pub fn line_number(&self, source: SourceId, offset: usize) -> Option<u32> {
        let starts = self.source_lines.get(&source)?;
        let line = starts.partition_point(|start| *start <= offset);
        u32::try_from(line).ok().filter(|line| *line > 0)
    }

    pub fn symbol_at(&self, offset: usize) -> Option<&Symbol> {
        let idx = self.references.partition_point(|r| r.span.start <= offset);
        if idx > 0 {
            let reference = &self.references[idx - 1];
            if reference.span.contains(offset) {
                return self.symbols.get(reference.symbol);
            }
        }
        self.symbols
            .iter()
            .find(|symbol| symbol.span.contains(offset))
    }

    pub fn visible_symbols(&self, offset: usize) -> impl Iterator<Item = &Symbol> {
        self.symbols.iter().filter(move |symbol| {
            matches!(symbol.kind, SymbolKind::Actor | SymbolKind::Service)
                || symbol.scope.contains(offset)
        })
    }
}
