use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Library {
    pub name: String,
    pub link: String,
    pub header: String,
    pub resources: Vec<String>,
    pub functions: Vec<Function>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    pub name: String,
    pub symbol: String,
    pub parameters: Vec<Parameter>,
    pub result: Return,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Parameter {
    Int,
    Int32,
    Float,
    Str,
    Bytes,
    Config,
    Length,
    Tail,
    Null,
    Constant(String),
    Borrow(String),
    Out(String),
    Take(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Return {
    Int,
    Float,
    Str,
    Bytes(String),
    Void,
}

fn identifier(name: &str) -> bool {
    name.len() <= 120
        && name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

impl Library {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !identifier(&self.name) || !identifier(&self.link) || !identifier(&self.header) {
            return Err("expected simple ASCII identifiers for native alias, library and header");
        }
        if self.resources.len() > 16 || !(1..=64).contains(&self.functions.len()) {
            return Err("native library requires 1..64 functions and at most 16 resources");
        }
        let mut resources = HashSet::new();
        for name in &self.resources {
            if !identifier(name) || !resources.insert(name) {
                return Err("invalid or duplicate native resource");
            }
        }
        let mut names = HashSet::new();
        for function in &self.functions {
            if !identifier(&function.name)
                || !identifier(&function.symbol)
                || !names.insert(&function.name)
            {
                return Err("invalid native symbol or duplicate method");
            }
            if function.parameters.len() > 16 {
                return Err("native function supports at most 16 parameters");
            }
            let mut handles = HashSet::new();
            let mut tail = false;
            for (index, param) in function.parameters.iter().enumerate() {
                match param {
                    Parameter::Out(name) | Parameter::Take(name) | Parameter::Borrow(name) => {
                        if !resources.contains(name) || !handles.insert(name) {
                            return Err("undeclared or repeated native resource in call");
                        }
                    }
                    Parameter::Constant(name) if !identifier(name) => {
                        return Err("invalid native constant");
                    }
                    Parameter::Length
                        if index == 0
                            || !matches!(
                                function.parameters[index - 1],
                                Parameter::Str | Parameter::Bytes
                            ) =>
                    {
                        return Err("len must follow str or bytes");
                    }
                    Parameter::Tail => {
                        if tail || !function.parameters[..index].contains(&Parameter::Str) {
                            return Err("tail requires an earlier str and may appear only once");
                        }
                        tail = true;
                    }
                    _ => (),
                }
            }
            if let Return::Bytes(length) = &function.result {
                if !identifier(length)
                    || function.parameters.iter().any(|param| {
                        matches!(
                            param,
                            Parameter::Out(_) | Parameter::Take(_) | Parameter::Tail
                        )
                    })
                {
                    return Err("bytes requires a length symbol and non-consuming parameters");
                }
            }
        }
        Ok(())
    }
}
