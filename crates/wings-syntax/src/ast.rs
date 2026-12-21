use wings_source::Span;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name {
    pub text: String,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeExpr {
    pub kind: TypeKind,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeKind {
    Tuple(Vec<TypeExpr>),
    Named(Name),
    Unit,
    List(Box<TypeExpr>),
    Map(Box<TypeExpr>, Box<TypeExpr>),
    ActorPid(Name),
    Reply(Box<TypeExpr>),
    Optional(Box<TypeExpr>),
    Error,
}

#[derive(Clone, Debug)]
pub struct ImportDecl {
    pub is_pub: bool,
    pub path: String,
    pub path_span: Span,
    pub items: Vec<ImportItem>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct ImportItem {
    pub name: Name,
    pub alias: Option<Name>,
}

impl ImportItem {
    pub fn binding(&self) -> &Name {
        self.alias.as_ref().unwrap_or(&self.name)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Program {
    pub tests: Vec<TestCase>,
    pub imports: Vec<ImportDecl>,
    pub consts: Vec<ConstDecl>,
    pub type_aliases: Vec<TypeAliasDecl>,
    pub structs: Vec<StructDecl>,
    pub enums: Vec<EnumDecl>,
    pub functions: Vec<Function>,
    pub actors: Vec<Actor>,
    pub supervisors: Vec<Supervisor>,
}

#[derive(Clone, Debug)]
pub struct TestCase {
    pub name: Name,
    pub body: Block,
    pub functions: Vec<Function>,
}

#[derive(Clone, Debug)]
pub struct ConstDecl {
    pub is_pub: bool,
    pub name: Name,
    pub ty: Option<TypeExpr>,
    pub value: Expr,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct TypeAliasDecl {
    pub is_pub: bool,
    pub name: Name,
    pub target: TypeExpr,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Supervisor {
    pub is_pub: bool,
    pub name: Name,
    pub parameters: Vec<Parameter>,
    pub strategy: Option<Name>,
    pub max_restarts: Option<(Span, Expr)>,
    pub within: Option<(Span, Expr)>,
    pub children: Vec<SupervisorChild>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct SupervisorChild {
    pub name: Name,
    pub actor: Name,
    pub arguments: Vec<Expr>,
    pub restart: Option<Name>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Actor {
    pub is_pub: bool,
    pub name: Name,
    pub native: Vec<NativeLibrary>,
    pub parameters: Vec<Parameter>,
    pub structs: Vec<StructDecl>,
    pub enums: Vec<EnumDecl>,
    pub states: Vec<State>,
    pub handlers: Vec<Handler>,
    pub functions: Vec<Function>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct NativeLibrary {
    pub name: Name,
    pub link: Name,
    pub header: Name,
    pub resources: Vec<Name>,
    pub functions: Vec<NativeFunction>,
}

#[derive(Clone, Debug)]
pub struct NativeFunction {
    pub name: Name,
    pub parameters: Vec<NativeType>,
    pub result: NativeType,
    pub symbol: Name,
}

#[derive(Clone, Debug)]
pub struct NativeType {
    pub name: Name,
    pub detail: Option<Name>,
}

#[derive(Clone, Debug)]
pub struct StructDecl {
    pub is_pub: bool,
    pub name: Name,
    pub fields: Vec<Parameter>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct EnumDecl {
    pub is_pub: bool,
    pub name: Name,
    pub variants: Vec<EnumVariant>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct EnumVariant {
    pub name: Name,
    pub fields: EnumVariantFields,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum EnumVariantFields {
    Unit,
    Tuple(Vec<TypeExpr>),
    Named(Vec<Parameter>),
}

#[derive(Clone, Debug)]
pub struct State {
    pub name: Name,
    pub ty: Option<TypeExpr>,
    pub default: Expr,
}

#[derive(Clone, Debug)]
pub struct Parameter {
    pub name: Name,
    pub ty: TypeExpr,
    pub default: Option<Box<Expr>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandlerKind {
    Message,
    Request,
    Reply,
    Down,
}

#[derive(Clone, Debug)]
pub struct Handler {
    pub kind: HandlerKind,
    pub name: Name,
    pub parameters: Vec<Parameter>,
    pub reply_type: Option<TypeExpr>,
    pub body: Block,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Function {
    pub is_pub: bool,
    pub name: Name,
    pub parameters: Vec<Parameter>,
    pub result: Option<TypeExpr>,
    pub body: Block,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Block {
    pub statements: Vec<Statement>,
    pub tail: Option<Box<Expr>>,
    pub span: Span,
}

impl Block {
    pub fn sole_if_expression(&self) -> Option<&Expr> {
        if !self.statements.is_empty() {
            return None;
        }
        self.tail
            .as_deref()
            .filter(|tail| matches!(tail.kind, ExprKind::If { .. } | ExprKind::IfLet { .. }))
    }
}

#[derive(Clone, Debug)]
pub struct AssignTarget {
    pub base: Name,
    pub fields: Vec<Name>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum Statement {
    Let {
        mutable: bool,
        name: Name,
        ty: Option<TypeExpr>,
        value: Expr,
    },
    LetElse {
        pattern: Box<MatchPattern>,
        value: Expr,
        else_branch: Block,
        span: Span,
    },
    Assign {
        target: AssignTarget,
        operator: Option<BinaryOperator>,
        value: Expr,
    },
    While {
        condition: Expr,
        body: Block,
    },
    ForRange {
        binding: Name,
        start: Expr,
        end: Expr,
        inclusive: bool,
        body: Block,
        span: Span,
    },
    ForList {
        binding: Name,
        list: Expr,
        body: Block,
        span: Span,
    },
    ForMap {
        key: Name,
        value: Name,
        map: Expr,
        body: Block,
        span: Span,
    },
    Expr(Expr),
}

#[derive(Clone, Debug)]
pub enum InterpolatedPart {
    Literal(String),
    Expr(Expr),
}

#[derive(Clone, Debug)]
pub enum EnumPatternArgs {
    Unit,
    Tuple(Vec<MatchPattern>),
    Named(Vec<(Name, MatchPattern)>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ByteIntWidth {
    U8,
    U16Be,
    U16Le,
    U32Be,
    U32Le,
    I64Be,
}

impl ByteIntWidth {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "u8" => Some(Self::U8),
            "u16be" => Some(Self::U16Be),
            "u16le" => Some(Self::U16Le),
            "u32be" => Some(Self::U32Be),
            "u32le" => Some(Self::U32Le),
            "i64be" => Some(Self::I64Be),
            _ => None,
        }
    }

    pub fn byte_len(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::U16Be | Self::U16Le => 2,
            Self::U32Be | Self::U32Le => 4,
            Self::I64Be => 8,
        }
    }

    pub fn contains_i64(self, value: i64) -> bool {
        match self {
            Self::U8 => (0..=i64::from(u8::MAX)).contains(&value),
            Self::U16Be | Self::U16Le => (0..=i64::from(u16::MAX)).contains(&value),
            Self::U32Be | Self::U32Le => (0..=i64::from(u32::MAX)).contains(&value),
            Self::I64Be => true,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::U8 => "u8",
            Self::U16Be => "u16be",
            Self::U16Le => "u16le",
            Self::U32Be => "u32be",
            Self::U32Le => "u32le",
            Self::I64Be => "i64be",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BytePatternLength {
    Const(i64, Span),
    Name(Name),
}

#[derive(Clone, Debug)]
pub enum BytePatternKind {
    Int {
        width: ByteIntWidth,
        binding: Option<Name>,
    },
    IntLiteral {
        width: ByteIntWidth,
        value: i64,
    },
    BytesLiteral(Vec<u8>),
    SizedBytes {
        length: BytePatternLength,
        binding: Option<Name>,
    },
    RestBytes {
        binding: Option<Name>,
    },
}

#[derive(Clone, Debug)]
pub struct BytePattern {
    pub kind: BytePatternKind,
    pub span: Span,
}

impl BytePattern {
    pub fn binding(&self) -> Option<&Name> {
        match &self.kind {
            BytePatternKind::Int { binding, .. }
            | BytePatternKind::SizedBytes { binding, .. }
            | BytePatternKind::RestBytes { binding } => binding.as_ref(),
            BytePatternKind::IntLiteral { .. } | BytePatternKind::BytesLiteral(_) => None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum MatchPattern {
    Bytes(Vec<BytePattern>, Span),
    Wildcard(Span),
    Binding(Name),
    Null(Span),
    Integer(i64, Span),
    Boolean(bool, Span),
    String(String, Span),
    EmptyList(Span),
    ConsList {
        head: Box<MatchPattern>,
        tail: Box<MatchPattern>,
        span: Span,
    },
    Or {
        patterns: Vec<MatchPattern>,
        span: Span,
    },
    EnumVariant {
        enum_name: Name,
        variant: Name,
        args: EnumPatternArgs,
        span: Span,
    },
}

impl MatchPattern {
    pub fn span(&self) -> Span {
        match self {
            Self::Wildcard(s)
            | Self::Bytes(_, s)
            | Self::Null(s)
            | Self::Integer(_, s)
            | Self::Boolean(_, s)
            | Self::String(_, s)
            | Self::EmptyList(s)
            | Self::ConsList { span: s, .. }
            | Self::Or { span: s, .. }
            | Self::EnumVariant { span: s, .. } => *s,
            Self::Binding(name) => name.span,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MatchArm {
    pub pattern: MatchPattern,
    pub guard: Option<Expr>,
    pub body: Block,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Integer(i64),
    Float(f64),
    String(String),
    InterpolatedString(Vec<InterpolatedPart>),
    Bytes(Vec<u8>),
    Boolean(bool),
    Unit,
    Null,
    SelfPid,
    Spawn {
        actor: Name,
        arguments: Vec<Expr>,
    },
    Name(Name),
    List {
        elements: Vec<Expr>,
        tail: Option<Box<Expr>>,
    },
    Map(Vec<(Expr, Expr)>),
    StructInit {
        name: Name,
        base: Option<Box<Expr>>,
        fields: Vec<(Name, Expr)>,
    },
    Field {
        value: Box<Expr>,
        name: Name,
    },
    MethodCall {
        receiver: Box<Expr>,
        method: Name,
        arguments: Vec<Expr>,
    },
    Path {
        namespace: Name,
        member: Name,
    },
    StaticCall {
        namespace: Name,
        method: Name,
        arguments: Vec<Expr>,
    },
    NamedStaticCall {
        namespace: Name,
        method: Name,
        fields: Vec<(Name, Expr)>,
    },
    Argument {
        label: Option<Name>,
        slot: usize,
        value: Box<Expr>,
    },
    Call {
        callee: Name,
        arguments: Vec<Expr>,
    },
    Send {
        target: Box<Expr>,
        message: Name,
        arguments: Vec<Expr>,
    },
    SendAfter {
        target: Box<Expr>,
        delay: Box<Expr>,
        message: Name,
        arguments: Vec<Expr>,
    },
    Monitor {
        target: Box<Expr>,
        handler: Name,
    },
    Ask {
        target: Box<Expr>,
        message: Name,
        arguments: Vec<Expr>,
        timeout: Box<Expr>,
        then: Name,
        then_args: Vec<Expr>,
    },
    HostcallAsync {
        native: bool,
        capability: Box<Expr>,
        payload: Box<Expr>,
        timeout: Box<Expr>,
        then: Name,
        then_args: Vec<Expr>,
    },
    If {
        condition: Box<Expr>,
        then_branch: Block,
        else_branch: Option<Block>,
    },
    IfLet {
        pattern: Box<MatchPattern>,
        value: Box<Expr>,
        guards: Vec<(Option<MatchPattern>, Expr)>,
        then_branch: Block,
        else_branch: Option<Block>,
    },
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<MatchArm>,
    },
    Closure {
        parameters: Vec<Name>,
        body: Box<Expr>,
    },
    Propagate(Box<Expr>),
    Return(Option<Box<Expr>>),
    Break,
    Continue,
    Negate(Box<Expr>),
    Not(Box<Expr>),
    Binary {
        operator: BinaryOperator,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOperator {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    And,
    Or,
    Coalesce,
}
