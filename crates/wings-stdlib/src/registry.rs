use std::fmt::{self, Display};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Str,
    Int,
    Duration,
    Size,
    Float,
    Bool,
    Bytes,
    Json,
    List,
    Map,
    Key,
    Value,
    Element,
    Decoded,
    Mapped,
    Accumulator,
    Predicate,
    Transform,
    Step,
    MapStep,
    Optional(&'static Kind),
    Items(&'static Kind),
}

impl Display for Kind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Str => "str",
            Self::Int => "int",
            Self::Duration => "duration",
            Self::Size => "size",
            Self::Float => "float",
            Self::Bool => "bool",
            Self::Bytes => "bytes",
            Self::Json => "json",
            Self::List => "[T]",
            Self::Map => "map<K, V>",
            Self::Key => "K",
            Self::Value => "V",
            Self::Element => "T",
            Self::Decoded => "Result<T, str>",
            Self::Mapped => "U",
            Self::Accumulator => "A",
            Self::Predicate => "|T| -> bool",
            Self::Transform => "|T| -> U",
            Self::Step => "|A, T| -> A",
            Self::MapStep => "|A, K, V| -> A",
            Self::Optional(inner) => return write!(formatter, "{inner}?"),
            Self::Items(inner) => return write!(formatter, "[{inner}]"),
        })
    }
}

impl Kind {
    pub const fn as_namespace(self) -> Option<&'static str> {
        Some(match self {
            Self::Str => "str",
            Self::Int => "int",
            Self::Duration => "duration",
            Self::Size => "size",
            Self::Float => "float",
            Self::Bool => "bool",
            Self::Bytes => "bytes",
            Self::Json => "json",
            _ => return None,
        })
    }

    pub fn matches_receiver(self, expected: Self) -> bool {
        self == expected || (expected == Self::List && matches!(self, Self::Items(_)))
    }
}

#[derive(Debug)]
pub struct Builtin {
    pub is_static: bool,
    pub receiver: Kind,
    pub name: &'static str,
    pub parameters: &'static [Kind],
    pub result: Kind,
    pub lowering: Lowering,
    pub summary: &'static str,
}

impl Builtin {
    pub fn label(&self) -> String {
        if self.is_static {
            format!("{}::{}", self.receiver, self.name)
        } else {
            self.name.to_owned()
        }
    }
}

impl Display for Builtin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_static {
            let generic = if self.lowering == Lowering::Static(Static::JsonDecode) {
                "::<T>"
            } else {
                ""
            };
            write!(formatter, "{}{generic}(", self.label())?;
        } else {
            write!(formatter, "{}.{}(", self.receiver, self.name)?;
        }
        for (index, parameter) in self.parameters.iter().enumerate() {
            if index != 0 {
                formatter.write_str(", ")?;
            }
            write!(formatter, "{parameter}")?;
        }
        write!(formatter, ") -> {}", self.result)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lowering {
    Collection(Collection),
    Method(Method),
    Static(Static),
    Runtime(Runtime),
}

use Kind::*;

const STR_LIST: Kind = Items(&Str);

macro_rules! builtins {
    (@static Static) => { true };
    (@static Runtime static) => { true };
    (@static $group:ident) => { false };
    ($($group:ident { $($op:ident $(= $id:literal)?, $receiver:ident $($style:ident)?, $name:literal, [$($arg:expr),*], $result:expr, $summary:literal;)* })*) => {
        $(
            #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
            #[repr(u32)]
            pub enum $group { $($op $(= $id)?,)* }
        )*
        impl Runtime {
            pub fn from_id(id: u32) -> Option<Self> {
                match id {
                    $($($($id => Some(Self::$op),)?)*)*
                    _ => None,
                }
            }
        }
        pub static BUILTINS: &[Builtin] = &[
            $($(Builtin {
                is_static: builtins!(@static $group $($style)?),
                receiver: $receiver,
                name: $name,
                parameters: &[$($arg),*],
                result: $result,
                lowering: Lowering::$group($group::$op),
                summary: $summary,
            },)*)*
        ];
    };
}

builtins! {
    Collection {
        MapItems, List, "map", [Transform], Items(&Mapped), "Transform each item in input order.";
        Filter, List, "filter", [Predicate], List, "Keep matching items in input order.";
        Fold, List, "fold", [Accumulator, Step], Accumulator, "Reduce in order, starting from the seed.";
        Find, List, "find", [Predicate], Optional(&Element), "Stop at the first match, or return null.";
        Any, List, "any", [Predicate], Bool, "Stop at the first match. Empty lists return false.";
        All, List, "all", [Predicate], Bool, "Stop at the first mismatch. Empty lists return true.";
        Sum, List, "sum", [], Element, "Add integers or floats in input order, starting at zero.";
        Sort, List, "sort", [], List, "Stably sort up to 256 integers or finite floats in ascending order.";
        Min, List, "min", [], Optional(&Element), "Return the smallest integer or finite float, or null if empty.";
        Max, List, "max", [], Optional(&Element), "Return the largest integer or finite float, or null if empty.";
        ListLen, List, "len", [], Int, "Count list elements in O(n) time.";
        MapFold, Map, "fold", [Accumulator, MapStep], Accumulator, "Reduce a snapshot from the seed in unspecified order.";
        Keys, Map, "keys", [], Items(&Key), "List snapshot keys in unspecified order.";
        Values, Map, "values", [], Items(&Value), "List snapshot values in unspecified order, retaining duplicates.";
    }
    Method {
        StringLen, Str, "len", [], Int, "Count Unicode scalar values.";
        StringEmpty, Str, "is_empty", [], Bool, "Check whether the string is empty.";
        StringAt, Str, "at", [Int], Int, "Read the Unicode scalar at a zero-based index.";
        StringBytes, Str, "bytes", [], Bytes, "Copy the UTF-8 encoding.";
        BytesLen, Bytes, "len", [], Int, "Count bytes.";
        BytesEmpty, Bytes, "is_empty", [], Bool, "Check whether the buffer is empty.";
        BytesAt, Bytes, "at", [Int], Int, "Read an unsigned byte.";
        BytesSet, Bytes, "set", [Int, Int], Bytes, "Return a copy with one byte replaced.";
        BytesI64At, Bytes, "i64_at", [Int], Int, "Read a signed big-endian integer at a byte offset.";
        BytesSetI64, Bytes, "set_i64", [Int, Int], Bytes, "Write a big-endian integer into a new buffer.";
        BytesStr, Bytes, "to_str", [], Str, "Decode UTF-8, failing on invalid input.";
        IntStr, Int, "to_str", [], Str, "Format a signed decimal integer.";
        IntFloat, Int, "to_float", [], Float, "Convert an integer to a floating-point number.";
        DurationAsMs, Duration, "as_ms", [], Int, "Return the duration in milliseconds.";
        SizeAsBytes, Size, "as_bytes", [], Int, "Return the size in bytes.";
        FloatStr, Float, "to_str", [], Str, "Format a floating-point number.";
        FloatInt, Float, "to_int", [], Int, "Convert a floating-point number to an integer.";
        BoolStr, Bool, "to_str", [], Str, "Format a boolean as true or false.";
        ListEmpty, List, "is_empty", [], Bool, "Check whether the list has no elements.";
        MapLen, Map, "len", [], Int, "Count entries in this snapshot.";
        MapEmpty, Map, "is_empty", [], Bool, "Check whether this snapshot has no entries.";
        MapContains, Map, "contains", [Key], Bool, "Test key membership.";
        MapGet, Map, "get", [Key], Optional(&Value), "Read a value or return null for an absent key.";
        MapSet, Map, "set", [Key, Value], Map, "Return a snapshot with the entry inserted or replaced.";
        MapRemove, Map, "remove", [Key], Map, "Return a snapshot without the entry.";
        JsonLen, Json, "len", [], Int, "Count array elements or object fields, otherwise return zero.";
        JsonKind, Json, "kind", [], Int, "Read the JSON kind tag.";
        JsonGet, Json, "get", [Str], Optional(&Json), "Look up an object field, preserving explicit JSON null.";
        JsonAt, Json, "at", [Int], Optional(&Json), "Read a zero-based JSON array element.";
        JsonAsStr, Json, "as_str", [], Optional(&Str), "Read a JSON string or return null.";
        JsonAsInt, Json, "as_int", [], Optional(&Int), "Read a JSON integer without truncating floats.";
        JsonAsFloat, Json, "as_float", [], Optional(&Float), "Read a JSON number as a float.";
        JsonAsBool, Json, "as_bool", [], Optional(&Bool), "Read a JSON boolean or return null.";
        JsonRender, Json, "render", [], Str, "Return canonical JSON text.";
        JsonSet, Json, "set", [Str, Json], Json, "Return an object with one field set.";
        JsonPush, Json, "push", [Json], Json, "Return an array with one item appended.";
        JsonKeys, Json, "keys", [], Items(&Str), "List object keys in insertion order.";
    }
    Static {
        JsonDecode, Json, "decode", [Str], Decoded, "Decode a statically typed value or report the first error path.";
        JsonEncode, Json, "encode", [Element], Json, "Encode scalars, nullable values, structs and lists in declaration order.";
        BytesFill, Bytes, "fill", [Int, Int], Bytes, "Create a buffer from a byte count and fill value.";
        JsonParse, Json, "parse", [Str], Optional(&Json), "Parse JSON text or return null.";
        JsonNull, Json, "null", [], Json, "Construct an explicit JSON null.";
        JsonBool, Json, "bool", [Bool], Json, "Construct a JSON boolean.";
        JsonInt, Json, "int", [Int], Json, "Construct a JSON integer.";
        JsonFloat, Json, "float", [Float], Json, "Construct a finite JSON number.";
        JsonStr, Json, "str", [Str], Json, "Construct a JSON string.";
        JsonArray, Json, "array", [Items(&Json)], Json, "Construct a JSON array from a list.";
        JsonObject, Json, "object", [], Json, "Construct an empty JSON object.";
        DurationFromMs, Duration, "from_ms", [Int], Duration, "Construct a duration from milliseconds.";
        DurationFromSecs, Duration, "from_secs", [Int], Duration, "Construct a duration from seconds.";
        SizeFromBytes, Size, "from_bytes", [Int], Size, "Construct a size from bytes.";
    }
    Runtime {
        Trim = 0, Str, "trim", [], Str, "Remove leading and trailing Unicode whitespace.";
        Contains = 1, Str, "contains", [Str], Bool, "Check for an exact substring, including the empty string.";
        Split = 2, Str, "split", [Str], Items(&Str), "Split at a nonempty separator, preserving empty fields (up to 1024 fields).";
        Replace = 3, Str, "replace", [Str, Str], Str, "Replace non-overlapping matches of a nonempty substring from left to right.";
        Lowercase = 4, Str, "to_lowercase", [], Str, "Lowercase each Unicode scalar without locale or context rules.";
        ParseInt = 5, Int static, "parse", [Str], Optional(&Int), "Parse a signed decimal integer of at most 1024 bytes or return null.";
        ParseFloat = 6, Float static, "parse", [Str], Optional(&Float), "Parse a finite decimal float of at most 1024 bytes or return null.";
        IntAbs = 7, Int, "abs", [], Int, "Return the absolute value; fail on integer overflow.";
        IntMin = 8, Int, "min", [Int], Int, "Return the smaller integer.";
        IntMax = 9, Int, "max", [Int], Int, "Return the larger integer.";
        IntClamp = 10, Int, "clamp", [Int, Int], Int, "Clamp to inclusive bounds; fail if the lower bound exceeds the upper bound.";
        FloatAbs = 11, Float, "abs", [], Float, "Return the absolute value of a finite number.";
        FloatMin = 12, Float, "min", [Float], Float, "Return the smaller of two finite numbers.";
        FloatMax = 13, Float, "max", [Float], Float, "Return the larger of two finite numbers.";
        FloatClamp = 14, Float, "clamp", [Float, Float], Float, "Clamp finite numbers to inclusive bounds; fail on reversed bounds.";
        BytesContains = 15, Bytes, "contains", [Bytes], Bool, "Search for an exact byte sequence.";
        BytesStarts = 16, Bytes, "starts_with", [Bytes], Bool, "Test the first bytes against a prefix.";
        BytesEnds = 17, Bytes, "ends_with", [Bytes], Bool, "Test the last bytes against a suffix.";
        Hex = 18, Bytes, "to_hex", [], Str, "Encode as lowercase hexadecimal.";
        Base64 = 19, Bytes, "to_base64", [], Str, "Encode as padded standard Base64.";
        Url = 20, Bytes, "url_encode", [], Str, "Percent-encode a URL component, retaining unreserved bytes.";
        FromHex = 21, Bytes static, "from_hex", [Str], Optional(&Bytes), "Decode pairs of hexadecimal digits or return null.";
        FromBase64 = 22, Bytes static, "from_base64", [Str], Optional(&Bytes), "Decode canonical padded standard Base64 or return null.";
        FromUrl = 23, Bytes static, "url_decode", [Str], Optional(&Bytes), "Decode percent escapes or return null; plus signs are literal.";
        Join = 24, STR_LIST, "join", [Str], Str, "Join a list of strings with a separator.";
        StartsWith = 25, Str, "starts_with", [Str], Bool, "Test whether the string begins with an exact prefix.";
        EndsWith = 26, Str, "ends_with", [Str], Bool, "Test whether the string ends with an exact suffix.";
        IndexOf = 27, Str, "index_of", [Str], Optional(&Int), "Return the zero-based Unicode scalar index of the first match, or null.";
        BytesIndexOf = 28, Bytes, "index_of", [Bytes], Optional(&Int), "Return the zero-based byte index of the first match, or null.";
        ByteLen = 29, Str, "byte_len", [], Int, "Count UTF-8 bytes without copying.";
        BytesTryToStr = 30, Bytes, "try_to_str", [], Optional(&Str), "Decode UTF-8 or return null on invalid input.";
        Uppercase = 31, Str, "to_uppercase", [], Str, "Uppercase each Unicode scalar without locale or context rules.";
        FloatIsFinite = 32, Float, "is_finite", [], Bool, "Check whether the floating-point number is finite.";
        TrimStart = 33, Str, "trim_start", [], Str, "Remove leading Unicode whitespace.";
        TrimEnd = 34, Str, "trim_end", [], Str, "Remove trailing Unicode whitespace.";
        StripPrefix = 35, Str, "strip_prefix", [Str], Optional(&Str), "Remove one exact prefix or return null if absent.";
        StripSuffix = 36, Str, "strip_suffix", [Str], Optional(&Str), "Remove one exact suffix or return null if absent.";
        IntCheckedAdd = 37, Int, "checked_add", [Int], Optional(&Int), "Add two integers or return null on overflow.";
        IntCheckedMul = 38, Int, "checked_mul", [Int], Optional(&Int), "Multiply two integers or return null on overflow.";
        ParseRadix = 39, Int static, "parse_radix", [Str, Int], Optional(&Int), "Parse a signed integer of at most 1024 bytes in base 2 through 36, or return null.";
        Sha256 = 40, Bytes, "sha256", [], Bytes, "Compute the 32-byte SHA-256 digest (FIPS 180-4).";
        HmacSha256 = 41, Bytes, "hmac_sha256", [Bytes], Bytes, "Compute the 32-byte HMAC-SHA-256 authentication tag (RFC 2104).";
        ConstantTimeEq = 42, Bytes, "ct_eq", [Bytes], Bool, "Compare two byte buffers in constant time when lengths match.";
        Base64Url = 43, Bytes, "to_base64url", [], Str, "Encode as unpadded URL-safe Base64 (RFC 4648 section 5).";
        FromBase64Url = 44, Bytes static, "from_base64url", [Str], Optional(&Bytes), "Decode canonical unpadded URL-safe Base64 or return null.";
        FloatFloor = 45, Float, "floor", [], Float, "Return the largest integer value less than or equal to a finite float.";
        FloatCeil = 46, Float, "ceil", [], Float, "Return the smallest integer value greater than or equal to a finite float.";
        FloatRound = 47, Float, "round", [], Float, "Round a finite float to the nearest integer, half-way cases away from zero.";
        FloatSqrt = 48, Float, "sqrt", [], Optional(&Float), "Return the square root of a finite non-negative float, or null.";
    }
}

pub fn method(receiver: Kind, name: &str) -> Option<&'static Builtin> {
    BUILTINS.iter().find(|entry| {
        receiver.matches_receiver(entry.receiver) && entry.name == name && !entry.is_static
    })
}

pub fn constructor(namespace: &str, name: &str) -> Option<&'static Builtin> {
    BUILTINS.iter().find(|entry| {
        entry.is_static && entry.name == name && entry.receiver.as_namespace() == Some(namespace)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn signatures_resolve_uniquely_and_runtime_calls_fit_scratch() {
        let mut names = HashSet::new();
        for entry in BUILTINS {
            assert!(names.insert((entry.receiver, entry.label())), "{entry}");
            assert!(!entry.summary.is_empty());
            if let Lowering::Runtime(function) = entry.lowering {
                assert_eq!(Runtime::from_id(function as u32), Some(function));
                assert!(
                    entry.parameters.len()
                        + usize::from(!entry.is_static)
                        + usize::from(matches!(entry.result, Optional(_)))
                        <= 3
                );
            }
            let resolved = if entry.is_static {
                constructor(&entry.receiver.to_string(), entry.name)
            } else {
                method(entry.receiver, entry.name)
            };
            assert_eq!(resolved.unwrap().lowering, entry.lowering);
        }
    }
}
