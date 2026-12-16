use super::*;
use wings_analysis::native::{Function as Binding, Library, Parameter, Return};
use wings_syntax::ast::{NativeLibrary, NativeType};

fn parts(ty: &NativeType) -> (&str, Option<&str>) {
    (
        &ty.name.text,
        ty.detail.as_ref().map(|name| name.text.as_str()),
    )
}

fn parameter(ty: &NativeType) -> Result<Parameter, &'static str> {
    Ok(match parts(ty) {
        ("int", None) => Parameter::Int,
        ("i32", None) => Parameter::Int32,
        ("float", None) => Parameter::Float,
        ("str", None) => Parameter::Str,
        ("bytes", None) => Parameter::Bytes,
        ("len", None) => Parameter::Length,
        ("tail", None) => Parameter::Tail,
        ("config", None) => Parameter::Config,
        ("nil", None) => Parameter::Null,
        ("constant", Some(value)) => Parameter::Constant(value.into()),
        ("borrow", Some(name)) => Parameter::Borrow(name.into()),
        ("out", Some(name)) => Parameter::Out(name.into()),
        ("take", Some(name)) => Parameter::Take(name.into()),
        _ => return Err("unsupported native parameter"),
    })
}

fn library(decl: &NativeLibrary) -> Result<Library, &'static str> {
    let mut library = Library {
        name: decl.name.text.clone(),
        link: decl.link.text.clone(),
        header: decl.header.text.clone(),
        resources: decl
            .resources
            .iter()
            .map(|name| name.text.clone())
            .collect(),
        functions: Vec::new(),
    };
    for function in &decl.functions {
        library.functions.push(Binding {
            name: function.name.text.clone(),
            symbol: function.symbol.text.clone(),
            parameters: function
                .parameters
                .iter()
                .map(parameter)
                .collect::<Result<_, _>>()?,
            result: match parts(&function.result) {
                ("int", None) => Return::Int,
                ("float", None) => Return::Float,
                ("str", None) => Return::Str,
                ("bytes", Some(length)) => Return::Bytes(length.into()),
                ("void", None) => Return::Void,
                _ => return Err("unsupported native result"),
            },
        });
    }
    library.validate()?;
    Ok(library)
}

impl Checker {
    pub(super) fn check_native_libraries(
        &mut self,
        declarations: &[NativeLibrary],
    ) -> Vec<Library> {
        self.native.clear();
        let mut libraries = Vec::new();
        let mut names = HashSet::new();
        for decl in declarations {
            if !names.insert(&decl.name.text) || names.len() > 16 {
                self.error(
                    "T019",
                    "expected at most 16 distinct native aliases",
                    decl.name.span,
                );
                continue;
            }
            let library = match library(decl) {
                Ok(library) => library,
                Err(message) => {
                    self.error("T019", message, decl.name.span);
                    continue;
                }
            };
            for function in &library.functions {
                let types = function
                    .parameters
                    .iter()
                    .filter_map(|parameter| match parameter {
                        Parameter::Int | Parameter::Int32 => Some(Type::Int),
                        Parameter::Float => Some(Type::Float),
                        Parameter::Str => Some(Type::String),
                        Parameter::Bytes => Some(Type::Bytes),
                        _ => None,
                    })
                    .collect();
                self.native
                    .insert((library.name.clone(), function.name.clone()), types);
            }
            libraries.push(library);
        }
        libraries
    }

    pub(super) fn check_native_call(&mut self, payload: &Expr, scope: &HashMap<String, usize>) {
        let ExprKind::StaticCall {
            namespace,
            method,
            arguments,
        } = &payload.kind
        else {
            self.error("T019", "expected a native call", payload.span);
            return;
        };
        let Some(types) = self
            .native
            .get(&(namespace.text.clone(), method.text.clone()))
            .cloned()
        else {
            self.error(
                "T019",
                "native function not declared by this actor",
                method.span,
            );
            return;
        };
        if types.len() != arguments.len() {
            self.error("T019", "wrong native argument count", payload.span);
        }
        for (expected, argument) in types.iter().zip(arguments) {
            let actual = self.expression(argument, scope);
            self.require(&actual, expected, argument.span);
        }
    }
}
