use std::fmt::{self, Display};

pub mod text;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Str,
    Int,
}

impl Display for Kind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Str => "str",
            Self::Int => "int",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Runtime {
    Trim = 0,
}

impl Runtime {
    pub fn from_id(id: u32) -> Option<Self> {
        match id {
            0 => Some(Self::Trim),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lowering {
    StringLen,
    Runtime(Runtime),
}

#[derive(Debug)]
pub struct Builtin {
    pub receiver: Kind,
    pub name: &'static str,
    pub parameters: &'static [Kind],
    pub result: Kind,
    pub lowering: Lowering,
    pub summary: &'static str,
}

impl Display for Builtin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}(", self.receiver, self.name)?;
        for (index, parameter) in self.parameters.iter().enumerate() {
            if index != 0 {
                formatter.write_str(", ")?;
            }
            write!(formatter, "{parameter}")?;
        }
        write!(formatter, ") -> {}", self.result)
    }
}

pub static BUILTINS: &[Builtin] = &[
    Builtin {
        receiver: Kind::Str,
        name: "len",
        parameters: &[],
        result: Kind::Int,
        lowering: Lowering::StringLen,
        summary: "Count Unicode scalar values.",
    },
    Builtin {
        receiver: Kind::Str,
        name: "trim",
        parameters: &[],
        result: Kind::Str,
        lowering: Lowering::Runtime(Runtime::Trim),
        summary: "Remove leading and trailing Unicode whitespace.",
    },
];

pub fn method(receiver: Kind, name: &str) -> Option<&'static Builtin> {
    BUILTINS
        .iter()
        .find(|entry| entry.receiver == receiver && entry.name == name)
}
