use wings_source::Span;

use super::{Block, Expr, Name};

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
    IntConst {
        width: ByteIntWidth,
        name: Name,
    },
    Enum {
        enum_name: Name,
        binding: Option<Name>,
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
            | BytePatternKind::Enum { binding, .. }
            | BytePatternKind::SizedBytes { binding, .. }
            | BytePatternKind::RestBytes { binding } => binding.as_ref(),
            BytePatternKind::IntLiteral { .. }
            | BytePatternKind::IntConst { .. }
            | BytePatternKind::BytesLiteral(_) => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IntPatternBound {
    Literal(i64, Span),
    Const(Name),
}

impl IntPatternBound {
    pub fn span(&self) -> Span {
        match self {
            Self::Literal(_, span) => *span,
            Self::Const(name) => name.span,
        }
    }
}

#[derive(Clone, Debug)]
pub enum MatchPattern {
    Bytes(Vec<BytePattern>, Span),
    Wildcard(Span),
    Binding(Name),
    Const(Name),
    Null(Span),
    Integer(i64, Span),
    IntRange {
        start: Option<IntPatternBound>,
        end: Option<IntPatternBound>,
        inclusive: bool,
        span: Span,
    },
    Boolean(bool, Span),
    Float(f64, Span),
    String(String, Span),
    EmptyList(Span),
    ConsList {
        head: Box<MatchPattern>,
        tail: Box<MatchPattern>,
        span: Span,
    },
    Tuple {
        elements: Vec<MatchPattern>,
        span: Span,
    },
    Struct {
        name: Name,
        fields: Vec<(Name, MatchPattern)>,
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
            | Self::IntRange { span: s, .. }
            | Self::Boolean(_, s)
            | Self::Float(_, s)
            | Self::String(_, s)
            | Self::EmptyList(s)
            | Self::ConsList { span: s, .. }
            | Self::Tuple { span: s, .. }
            | Self::Struct { span: s, .. }
            | Self::Or { span: s, .. }
            | Self::EnumVariant { span: s, .. } => *s,
            Self::Binding(name) | Self::Const(name) => name.span,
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
