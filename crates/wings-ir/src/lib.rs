//! Typed intermediate representation (`Program`, `Handler`, `Operation`) and
//! structural validator shared between `wings-compiler` and `wings-codegen`.

use wings_abi::{HandlerKind, MAX_SHADOW_ROOTS, ValueType};

mod root_plan;

pub const MAX_OPERATIONS: usize = 4096;
pub const MAX_HANDLERS: usize = 128;
pub const MAX_PARAMETERS: usize = 64;
pub(crate) const MAX_FUNCTIONS: usize = 64;
pub(crate) const MAX_TOTAL_OPERATIONS: usize = 65536;
pub(crate) const MAX_LITERAL_BYTES: usize = 1 << 20;

pub type Register = usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalarListCursor {
    HasNext,
    Item,
    NextList,
    NextIndex,
}

#[derive(Clone, Copy, Debug)]
pub enum Operator {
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
}

#[derive(Clone, Copy, Debug)]
pub enum Comparison {
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatPiece {
    Literal { offset: u32, len: u32 },
    String(usize),
    Int(usize),
    Float(usize),
    Bool(usize),
}

#[derive(Clone, Debug)]
pub enum Operation {
    Constant(i64),
    StringLiteral(String),
    FormatString {
        blob: String,
        pieces: Vec<FormatPiece>,
        arguments: Vec<Register>,
    },
    BytesLiteral(Vec<u8>),
    PackBytes {
        widths: Vec<u64>,
        arguments: Vec<Register>,
    },
    PackObject(Vec<Register>),
    JsonExtend(Vec<Register>),
    IntToString(Register),
    FloatToString(Register),
    BoolToString(Register),
    IntToFloat(Register),
    FloatToInt(Register),
    RecordNew {
        schema: u16,
        arguments: Vec<Register>,
    },
    RecordField {
        value: Register,
        field: usize,
    },
    State,
    Argument(usize),
    Negate(Register),
    Binary(Operator, Register, Register),
    Compare(Comparison, Register, Register),
    Collect,
    Fail(Option<Register>),
    EmptyInts,
    PrependInt(Register, Register),
    HeadInt(Register),
    TailInts(Register),
    ListCursor(ScalarListCursor, Register, Register),
    PrependRef(Register, Register),
    HeadRef(Register),
    TailRefs(Register),
    IsEmptyInts(Register),
    FillBytes(Register, Register),
    BytesLen(Register),
    ByteAt(Register, Register),
    ReplaceByte([Register; 3]),
    ReadI64Be(Register, Register),
    ReplaceI64Be([Register; 3]),
    BytesSlice([Register; 3]),
    ConcatBytes(Register, Register),
    MapEmpty(u8),
    MapLen(Register),
    MapContains(Register, Register),
    MapGet(Register, Register),
    MapSet([Register; 3]),
    MapRemove(Register, Register),
    MapKeyAt(Register, Register),
    MapValAt(Register, Register),
    StringFromBytes(Register),
    StringBytes(Register),
    StringLen(Register),
    Stdlib {
        function: wings_stdlib::Runtime,
        arguments: Vec<Register>,
    },
    StringAt(Register, Register),
    StringSlice([Register; 3]),
    ConcatStrings(Register, Register),
    EqualStrings(Register, Register),
    /// Canonical JSON constructors. `JsonParse` writes the `$Opt$` record of
    /// the given schema.
    JsonParse {
        schema: u16,
        text: Register,
    },
    JsonNull,
    JsonBool(Register),
    JsonInt(Register),
    JsonFloat(Register),
    JsonStr(Register),
    JsonArray(Register),
    JsonObject,
    JsonRender(Register),
    /// Nullable object/array access producing the `$Opt$` record of `schema`.
    JsonGet {
        schema: u16,
        value: Register,
        key: Register,
    },
    JsonAt {
        schema: u16,
        value: Register,
        index: Register,
    },
    /// Nullable scalar probes producing the `$Opt$` record of `schema`.
    JsonAsStr {
        schema: u16,
        value: Register,
    },
    JsonAsInt {
        schema: u16,
        value: Register,
    },
    JsonAsFloat {
        schema: u16,
        value: Register,
    },
    JsonAsBool {
        schema: u16,
        value: Register,
    },
    JsonLen(Register),
    JsonKind(Register),
    JsonSet([Register; 3]),
    JsonPush(Register, Register),
    JsonItem(Register, Register),
    JsonKeys(Register),
    SendSelf {
        handler: usize,
        arguments: Vec<Register>,
    },
    SendAfterSelf {
        handler: usize,
        delay: Register,
        arguments: Vec<Register>,
    },
    NullPid,
    NullRequestId,
    IntToRequestId(Register),
    SelfPid,
    StopSelf,
    SpawnSelf {
        arguments: Vec<Register>,
    },
    SpawnActor {
        actor: usize,
        arguments: Vec<Register>,
    },
    Send {
        target: Register,
        handler: usize,
        arguments: Vec<Register>,
    },
    SendActor {
        target: Register,
        actor: usize,
        handler: usize,
        arguments: Vec<Register>,
    },
    SendAfter {
        target: Register,
        handler: usize,
        delay: Register,
        arguments: Vec<Register>,
    },
    SendAfterActor {
        target: Register,
        actor: usize,
        handler: usize,
        delay: Register,
        arguments: Vec<Register>,
    },
    Monitor {
        target: Register,
        handler: usize,
    },
    Hostcall {
        timeout: Register,
        arguments: Vec<Register>,
    },
    AsyncHostcall {
        callback: usize,
        timeout: Register,
        arguments: Vec<Register>,
        context: Vec<Register>,
    },
    Request {
        target: Register,
        handler: usize,
        callback: usize,
        timeout: Register,
        arguments: Vec<Register>,
        context: Vec<Register>,
    },
    RequestActor {
        target: Register,
        actor: usize,
        handler: usize,
        callback: usize,
        timeout: Register,
        arguments: Vec<Register>,
        context: Vec<Register>,
    },
    CancelRequest(Register),
    CancelTimer(Register),
    Demonitor(Register),
    DeferReply,
    CompleteReply {
        handle: Register,
        value: Register,
    },
    SuperviseSpawn {
        child: usize,
        actor: usize,
        arguments: Vec<Register>,
    },
    SuperviseChildPid {
        child: usize,
    },
    SuperviseStartDynamic {
        actor: usize,
        arguments: Vec<Register>,
    },
    SuperviseStopDynamic {
        child: Register,
    },
    SuperviseDynamicCount,
    Call {
        function: usize,
        arguments: Vec<Register>,
    },
    If(Register),
    Else(Vec<Register>),
    EndIf(Vec<Register>),
    Loop(Vec<Register>),
    While(Register, Vec<Register>),
    EndLoop(Vec<Register>),
    Break {
        depth: usize,
        values: Vec<Register>,
    },
    Continue {
        depth: usize,
        values: Vec<Register>,
    },
    Return {
        state: Register,
        reply: Register,
    },
    PhiValue(usize),
}

impl Operation {
    /// Runtime side effects suspend the coroutine at the effect boundary and
    /// therefore require a resumable frame; pure operations execute inline.
    pub fn is_effect(&self) -> bool {
        matches!(
            self,
            Self::SendSelf { .. }
                | Self::SendAfterSelf { .. }
                | Self::Send { .. }
                | Self::SendActor { .. }
                | Self::SendAfter { .. }
                | Self::SendAfterActor { .. }
                | Self::Monitor { .. }
                | Self::Hostcall { .. }
                | Self::AsyncHostcall { .. }
                | Self::SelfPid
                | Self::StopSelf
                | Self::SpawnSelf { .. }
                | Self::SpawnActor { .. }
                | Self::Request { .. }
                | Self::RequestActor { .. }
                | Self::CancelRequest(_)
                | Self::CancelTimer(_)
                | Self::Demonitor(_)
                | Self::DeferReply
                | Self::CompleteReply { .. }
                | Self::SuperviseSpawn { .. }
                | Self::SuperviseChildPid { .. }
                | Self::SuperviseStartDynamic { .. }
                | Self::SuperviseStopDynamic { .. }
                | Self::SuperviseDynamicCount
        )
    }
}

/// 1-based source location attached to an instruction when lowered from source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceLocation {
    /// Index into [`Program::source_files`].
    pub file: u32,
    pub line: u32,
}

#[derive(Clone, Debug)]
pub struct Instruction {
    pub ty: ValueType,
    pub operation: Operation,
    pub source: Option<SourceLocation>,
}

#[derive(Clone, Debug)]
pub struct Function {
    pub instructions: Vec<Instruction>,
    pub state: Register,
    pub reply: Register,
}

#[derive(Clone, Debug)]
pub struct Handler {
    pub name: String,
    pub public: bool,
    pub source_line: Option<u32>,
    pub kind: HandlerKind,
    pub parameters: Vec<(String, ValueType)>,
    pub source_parameters: Option<Vec<ValueType>>,
    pub reply: Option<ValueType>,
    pub completion: Option<ValueType>,
    pub context: Vec<ValueType>,
    pub function: Function,
}

impl Handler {
    pub fn is_completion(&self) -> bool {
        self.kind == HandlerKind::Reply
    }

    pub fn is_down(&self) -> bool {
        self.kind == HandlerKind::Down
    }

    pub fn is_system(&self) -> bool {
        self.kind.is_system()
    }

    pub fn completion_reply(&self) -> Option<ValueType> {
        if self.kind != HandlerKind::Reply {
            return None;
        }
        wings_abi::completion_reply_with_context(
            self.completion,
            self.reply,
            &self.parameters,
            self.context.len(),
        )
    }
}

#[derive(Clone, Debug)]
pub struct ExternalHandler {
    pub name: String,
    pub kind: HandlerKind,
    pub parameters: Vec<(String, ValueType)>,
    pub reply: Option<ValueType>,
}

#[derive(Clone, Debug)]
pub struct ExternalActor {
    pub name: String,
    pub records: Vec<wings_abi::RecordSchema>,
    pub list_schemas: Vec<ValueType>,
    pub map_schemas: Vec<wings_abi::MapSchema>,
    pub init_parameters: Vec<(String, ValueType)>,
    pub handlers: Vec<ExternalHandler>,
}

#[derive(Clone, Debug)]
pub struct Program {
    /// Source file paths indexed by [`SourceLocation::file`].
    pub source_files: Vec<String>,
    pub native: Vec<wings_analysis::native::Library>,
    pub capabilities: Vec<(String, bool)>,
    pub name: String,
    pub records: Vec<wings_abi::RecordSchema>,
    pub list_schemas: Vec<ValueType>,
    pub map_schemas: Vec<wings_abi::MapSchema>,
    pub external_actors: Vec<ExternalActor>,
    pub state: ValueType,
    pub init_parameters: Vec<(String, ValueType)>,
    pub init_source_parameters: Option<Vec<ValueType>>,
    pub initializer: Function,
    pub functions: Vec<Procedure>,
    pub handlers: Vec<Handler>,
    pub supervisor: Option<wings_abi::SupervisorSpec>,
}

impl Program {
    /// Reference-typed values and explicit collection require a managed heap.
    pub fn uses_heap(&self) -> bool {
        let function_uses_heap = |function: &Function| {
            function.instructions.iter().any(|instruction| {
                instruction.ty.is_reference() || matches!(instruction.operation, Operation::Collect)
            })
        };
        self.state.is_reference()
            || self.init_parameters.iter().any(|(_, ty)| ty.is_reference())
            || function_uses_heap(&self.initializer)
            || self.handlers.iter().any(|handler| {
                handler.parameters.iter().any(|(_, ty)| ty.is_reference())
                    || handler.reply.is_some_and(ValueType::is_reference)
                    || handler.completion.is_some_and(ValueType::is_reference)
                    || function_uses_heap(&handler.function)
            })
            || self.functions.iter().any(|procedure| {
                procedure.result.is_reference()
                    || procedure.parameters.iter().any(|(_, ty)| ty.is_reference())
                    || function_uses_heap(&procedure.function)
            })
    }
}

#[derive(Clone, Debug)]
pub struct Procedure {
    pub name: String,
    /// 1-based source line of the function declaration, when compiled from source.
    pub source_line: Option<u32>,
    pub parameters: Vec<(String, ValueType)>,
    pub result: ValueType,
    pub function: Function,
}

enum Region {
    Branch(usize, Option<Vec<ValueType>>),
    Loop(usize, Vec<ValueType>, bool),
}

mod validate;
pub use validate::operands;

pub struct RootPlan {
    pub capacity: usize,
    pub at: Vec<Vec<Register>>,
}
