//! Strongly-typed managed heap opcodes, FBIP in-place flag validation, and the
//! `HEAP_STDLIB_BASE` extension range decoder.

use std::fmt;

/// Built-in managed heap opcode (`2..=68`; `0` and `1` are reserved/invalid).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum HeapOp {
    Collect = 2,
    EmptyInts = 3,
    PrependInt = 4,
    HeadInt = 5,
    TailInts = 6,
    IsEmptyInts = 7,
    FillBytes = 8,
    BytesLen = 9,
    ByteAt = 10,
    ReplaceByte = 11,
    ReadI64Be = 12,
    ReplaceI64Be = 13,
    StringFromBytes = 14,
    StringBytes = 15,
    StringLen = 16,
    ConcatStrings = 17,
    StringLiteral = 18,
    RecordNew = 19,
    RecordField = 20,
    EqualStrings = 21,
    StringAt = 22,
    StringSlice = 23,
    IntToString = 24,
    BoolToString = 25,
    BytesLiteral = 26,
    FormatString = 27,
    FailMessage = 28,
    PrependRef = 29,
    HeadRef = 30,
    TailRefs = 31,
    BytesSlice = 32,
    ConcatBytes = 33,
    MapEmpty = 34,
    MapLen = 35,
    MapContains = 36,
    MapGet = 37,
    MapSet = 38,
    MapRemove = 39,
    MapKeyAt = 40,
    MapValAt = 41,
    FloatToString = 42,
    JsonParse = 43,
    JsonNull = 44,
    JsonBool = 45,
    JsonInt = 46,
    JsonFloat = 47,
    JsonStr = 48,
    JsonRender = 49,
    JsonArray = 50,
    JsonObject = 51,
    JsonGet = 52,
    JsonAt = 53,
    JsonAsStr = 54,
    JsonAsInt = 55,
    JsonAsFloat = 56,
    JsonAsBool = 57,
    JsonLen = 58,
    JsonKind = 59,
    JsonSet = 60,
    JsonPush = 61,
    JsonKeys = 62,
    IntSliceAt = 63,
    PackBytes = 64,
    PackObject = 65,
    JsonItem = 66,
    JsonExtend = 67,
    JsonScalar = 68,
}

/// Error returned when decoding a raw `heap_call` operation word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidHeapOp {
    UnknownOpcode(u32),
    UnsupportedInplaceFlag { op: HeapOp, raw: u32 },
    InplaceOnStdlib(u32),
}

impl fmt::Display for InvalidHeapOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownOpcode(raw) => write!(f, "unknown heap opcode {raw:#x}"),
            Self::UnsupportedInplaceFlag { op, raw } => {
                write!(
                    f,
                    "heap op {op:?} does not support HEAP_OP_INPLACE_FLAG ({raw:#x})"
                )
            }
            Self::InplaceOnStdlib(raw) => {
                write!(
                    f,
                    "stdlib heap opcode cannot carry HEAP_OP_INPLACE_FLAG ({raw:#x})"
                )
            }
        }
    }
}

impl std::error::Error for InvalidHeapOp {}

impl HeapOp {
    #[inline]
    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    #[inline]
    pub const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            2 => Some(Self::Collect),
            3 => Some(Self::EmptyInts),
            4 => Some(Self::PrependInt),
            5 => Some(Self::HeadInt),
            6 => Some(Self::TailInts),
            7 => Some(Self::IsEmptyInts),
            8 => Some(Self::FillBytes),
            9 => Some(Self::BytesLen),
            10 => Some(Self::ByteAt),
            11 => Some(Self::ReplaceByte),
            12 => Some(Self::ReadI64Be),
            13 => Some(Self::ReplaceI64Be),
            14 => Some(Self::StringFromBytes),
            15 => Some(Self::StringBytes),
            16 => Some(Self::StringLen),
            17 => Some(Self::ConcatStrings),
            18 => Some(Self::StringLiteral),
            19 => Some(Self::RecordNew),
            20 => Some(Self::RecordField),
            21 => Some(Self::EqualStrings),
            22 => Some(Self::StringAt),
            23 => Some(Self::StringSlice),
            24 => Some(Self::IntToString),
            25 => Some(Self::BoolToString),
            26 => Some(Self::BytesLiteral),
            27 => Some(Self::FormatString),
            28 => Some(Self::FailMessage),
            29 => Some(Self::PrependRef),
            30 => Some(Self::HeadRef),
            31 => Some(Self::TailRefs),
            32 => Some(Self::BytesSlice),
            33 => Some(Self::ConcatBytes),
            34 => Some(Self::MapEmpty),
            35 => Some(Self::MapLen),
            36 => Some(Self::MapContains),
            37 => Some(Self::MapGet),
            38 => Some(Self::MapSet),
            39 => Some(Self::MapRemove),
            40 => Some(Self::MapKeyAt),
            41 => Some(Self::MapValAt),
            42 => Some(Self::FloatToString),
            43 => Some(Self::JsonParse),
            44 => Some(Self::JsonNull),
            45 => Some(Self::JsonBool),
            46 => Some(Self::JsonInt),
            47 => Some(Self::JsonFloat),
            48 => Some(Self::JsonStr),
            49 => Some(Self::JsonRender),
            50 => Some(Self::JsonArray),
            51 => Some(Self::JsonObject),
            52 => Some(Self::JsonGet),
            53 => Some(Self::JsonAt),
            54 => Some(Self::JsonAsStr),
            55 => Some(Self::JsonAsInt),
            56 => Some(Self::JsonAsFloat),
            57 => Some(Self::JsonAsBool),
            58 => Some(Self::JsonLen),
            59 => Some(Self::JsonKind),
            60 => Some(Self::JsonSet),
            61 => Some(Self::JsonPush),
            62 => Some(Self::JsonKeys),
            63 => Some(Self::IntSliceAt),
            64 => Some(Self::PackBytes),
            65 => Some(Self::PackObject),
            66 => Some(Self::JsonItem),
            67 => Some(Self::JsonExtend),
            68 => Some(Self::JsonScalar),
            _ => None,
        }
    }

    /// Whether this heap opcode accepts `HEAP_OP_INPLACE_FLAG` for FBIP reuse.
    #[inline]
    pub const fn supports_inplace(self) -> bool {
        matches!(
            self,
            Self::ReplaceByte
                | Self::ReplaceI64Be
                | Self::ConcatStrings
                | Self::FormatString
                | Self::MapSet
        )
    }
}

impl From<HeapOp> for u32 {
    #[inline]
    fn from(op: HeapOp) -> Self {
        op.as_u32()
    }
}

impl TryFrom<u32> for HeapOp {
    type Error = InvalidHeapOp;

    #[inline]
    fn try_from(raw: u32) -> Result<Self, Self::Error> {
        Self::from_u32(raw).ok_or(InvalidHeapOp::UnknownOpcode(raw))
    }
}

/// Decoded `heap_call` operation: either a built-in `HeapOp` (with validated
/// FBIP `inplace` flag) or a zero-based extension ID in the `HEAP_STDLIB_BASE`
/// region.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DecodedHeapOp {
    BuiltIn { op: HeapOp, inplace: bool },
    Stdlib(u32),
}

impl DecodedHeapOp {
    #[inline]
    pub const fn decode(raw: u32) -> Result<Self, InvalidHeapOp> {
        let inplace = (raw & HEAP_OP_INPLACE_FLAG) != 0;
        let base = raw & !HEAP_OP_INPLACE_FLAG;
        if base >= HEAP_STDLIB_BASE {
            if inplace {
                return Err(InvalidHeapOp::InplaceOnStdlib(raw));
            }
            return Ok(Self::Stdlib(base - HEAP_STDLIB_BASE));
        }
        let Some(op) = HeapOp::from_u32(base) else {
            return Err(InvalidHeapOp::UnknownOpcode(raw));
        };
        if inplace && !op.supports_inplace() {
            return Err(InvalidHeapOp::UnsupportedInplaceFlag { op, raw });
        }
        Ok(Self::BuiltIn { op, inplace })
    }

    #[inline]
    pub const fn encode(self) -> u32 {
        match self {
            Self::BuiltIn { op, inplace } => {
                op.as_u32() | if inplace { HEAP_OP_INPLACE_FLAG } else { 0 }
            }
            Self::Stdlib(id) => HEAP_STDLIB_BASE + id,
        }
    }
}

impl TryFrom<u32> for DecodedHeapOp {
    type Error = InvalidHeapOp;

    #[inline]
    fn try_from(raw: u32) -> Result<Self, Self::Error> {
        Self::decode(raw)
    }
}

pub const HEAP_COLLECT: u32 = HeapOp::Collect.as_u32();
pub const HEAP_EMPTY_INTS: u32 = HeapOp::EmptyInts.as_u32();
pub const HEAP_PREPEND_INT: u32 = HeapOp::PrependInt.as_u32();
pub const HEAP_HEAD_INT: u32 = HeapOp::HeadInt.as_u32();
pub const HEAP_TAIL_INTS: u32 = HeapOp::TailInts.as_u32();
pub const HEAP_IS_EMPTY_INTS: u32 = HeapOp::IsEmptyInts.as_u32();
pub const HEAP_FILL_BYTES: u32 = HeapOp::FillBytes.as_u32();
pub const HEAP_BYTES_LEN: u32 = HeapOp::BytesLen.as_u32();
pub const HEAP_BYTE_AT: u32 = HeapOp::ByteAt.as_u32();
pub const HEAP_REPLACE_BYTE: u32 = HeapOp::ReplaceByte.as_u32();
pub const HEAP_READ_I64_BE: u32 = HeapOp::ReadI64Be.as_u32();
pub const HEAP_REPLACE_I64_BE: u32 = HeapOp::ReplaceI64Be.as_u32();
pub const HEAP_STRING_FROM_BYTES: u32 = HeapOp::StringFromBytes.as_u32();
pub const HEAP_STRING_BYTES: u32 = HeapOp::StringBytes.as_u32();
pub const HEAP_STRING_LEN: u32 = HeapOp::StringLen.as_u32();
pub const HEAP_CONCAT_STRINGS: u32 = HeapOp::ConcatStrings.as_u32();
pub const HEAP_STRING_LITERAL: u32 = HeapOp::StringLiteral.as_u32();
pub const HEAP_RECORD_NEW: u32 = HeapOp::RecordNew.as_u32();
pub const HEAP_RECORD_FIELD: u32 = HeapOp::RecordField.as_u32();
pub const HEAP_EQUAL_STRINGS: u32 = HeapOp::EqualStrings.as_u32();
pub const HEAP_STRING_AT: u32 = HeapOp::StringAt.as_u32();
pub const HEAP_STRING_SLICE: u32 = HeapOp::StringSlice.as_u32();
pub const HEAP_INT_TO_STRING: u32 = HeapOp::IntToString.as_u32();
pub const HEAP_BOOL_TO_STRING: u32 = HeapOp::BoolToString.as_u32();
pub const HEAP_BYTES_LITERAL: u32 = HeapOp::BytesLiteral.as_u32();
pub const HEAP_FORMAT_STRING: u32 = HeapOp::FormatString.as_u32();
pub const HEAP_FLOAT_TO_STRING: u32 = HeapOp::FloatToString.as_u32();
pub const HEAP_FAIL_MESSAGE: u32 = HeapOp::FailMessage.as_u32();
pub const HEAP_PREPEND_REF: u32 = HeapOp::PrependRef.as_u32();
pub const HEAP_HEAD_REF: u32 = HeapOp::HeadRef.as_u32();
pub const HEAP_TAIL_REFS: u32 = HeapOp::TailRefs.as_u32();
pub const HEAP_BYTES_SLICE: u32 = HeapOp::BytesSlice.as_u32();
pub const HEAP_CONCAT_BYTES: u32 = HeapOp::ConcatBytes.as_u32();
pub const HEAP_MAP_EMPTY: u32 = HeapOp::MapEmpty.as_u32();
pub const HEAP_MAP_LEN: u32 = HeapOp::MapLen.as_u32();
pub const HEAP_MAP_CONTAINS: u32 = HeapOp::MapContains.as_u32();
pub const HEAP_MAP_GET: u32 = HeapOp::MapGet.as_u32();
pub const HEAP_MAP_SET: u32 = HeapOp::MapSet.as_u32();
pub const HEAP_MAP_REMOVE: u32 = HeapOp::MapRemove.as_u32();
pub const HEAP_MAP_KEY_AT: u32 = HeapOp::MapKeyAt.as_u32();
pub const HEAP_MAP_VAL_AT: u32 = HeapOp::MapValAt.as_u32();
/// Parses and canonicalizes a JSON document from a string argument, writing a
/// `$Opt$json` record: the first packed argument is the opt schema index, the
/// second is the source string. Parse failure yields the absent record.
pub const HEAP_JSON_PARSE: u32 = HeapOp::JsonParse.as_u32();
/// Canonical object/array/scalar constructors. `HEAP_JSON_INT` / `HEAP_JSON_FLOAT`
/// take the raw scalar; non-finite floats fault with `STATUS_INVALID_ROOT`.
pub const HEAP_JSON_NULL: u32 = HeapOp::JsonNull.as_u32();
pub const HEAP_JSON_BOOL: u32 = HeapOp::JsonBool.as_u32();
pub const HEAP_JSON_INT: u32 = HeapOp::JsonInt.as_u32();
pub const HEAP_JSON_FLOAT: u32 = HeapOp::JsonFloat.as_u32();
/// Wraps string content into a canonical JSON string literal.
pub const HEAP_JSON_STR: u32 = HeapOp::JsonStr.as_u32();
/// Identity conversion exposing the canonical document as a plain string.
pub const HEAP_JSON_RENDER: u32 = HeapOp::JsonRender.as_u32();
/// Object/array construction from a typed json element list.
pub const HEAP_JSON_ARRAY: u32 = HeapOp::JsonArray.as_u32();
pub const HEAP_JSON_OBJECT: u32 = HeapOp::JsonObject.as_u32();
/// Nullable container access, writing the `$Opt$` record whose schema index is
/// packed ahead of the receiver/key/index arguments.
pub const HEAP_JSON_GET: u32 = HeapOp::JsonGet.as_u32();
pub const HEAP_JSON_AT: u32 = HeapOp::JsonAt.as_u32();
/// Nullable scalar probes, same `$Opt$` result shape.
pub const HEAP_JSON_AS_STR: u32 = HeapOp::JsonAsStr.as_u32();
pub const HEAP_JSON_AS_INT: u32 = HeapOp::JsonAsInt.as_u32();
pub const HEAP_JSON_AS_FLOAT: u32 = HeapOp::JsonAsFloat.as_u32();
pub const HEAP_JSON_AS_BOOL: u32 = HeapOp::JsonAsBool.as_u32();
/// Total observers: entry count of containers (0 otherwise) and the kind tag
/// (0 null, 1 bool, 2 int, 3 float, 4 string, 5 array, 6 object).
pub const HEAP_JSON_LEN: u32 = HeapOp::JsonLen.as_u32();
pub const HEAP_JSON_KIND: u32 = HeapOp::JsonKind.as_u32();
/// Total combinators returning a new canonical document.
pub const HEAP_JSON_SET: u32 = HeapOp::JsonSet.as_u32();
pub const HEAP_JSON_PUSH: u32 = HeapOp::JsonPush.as_u32();
/// Object keys as a typed string list (empty for non-objects).
pub const HEAP_JSON_KEYS: u32 = HeapOp::JsonKeys.as_u32();
pub const HEAP_INT_SLICE_AT: u32 = HeapOp::IntSliceAt.as_u32();
pub const HEAP_PACK_BYTES: u32 = HeapOp::PackBytes.as_u32();
pub const HEAP_PACK_OBJECT: u32 = HeapOp::PackObject.as_u32();
pub const HEAP_JSON_ITEM: u32 = HeapOp::JsonItem.as_u32();
pub const HEAP_JSON_EXTEND: u32 = HeapOp::JsonExtend.as_u32();
pub const HEAP_JSON_SCALAR: u32 = HeapOp::JsonScalar.as_u32();
pub const HEAP_STDLIB_BASE: u32 = 0x100;

/// Bit flag on `HEAP_REPLACE_BYTE`, `HEAP_REPLACE_I64_BE`,
/// `HEAP_CONCAT_STRINGS`, `HEAP_FORMAT_STRING`, and `HEAP_MAP_SET` indicating
/// the compiler proved the source reference is linearly consumed (dead after
/// the operation), permitting FBIP in-place mutation when uniquely owned.
pub const HEAP_OP_INPLACE_FLAG: u32 = 1 << 31;
