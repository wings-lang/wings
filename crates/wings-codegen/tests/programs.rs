#![cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]

use std::sync::atomic::{AtomicU64, Ordering};
use std::{fs, path::PathBuf};

use wings_abi::{HandlerKind, RecordSchema, ValueType};
use wings_artifact::{ArtifactManifest, Manifest, direct_handler_symbol, library_name};
use wings_codegen::{build, build_app};
use wings_ir::*;

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let id = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("wings-cg-{}-{id}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn artifact(&self) -> PathBuf {
        self.0.join("artifact")
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn instruction(ty: ValueType, operation: Operation) -> Instruction {
    Instruction {
        ty,
        operation,
        source: None,
    }
}
fn int(operation: Operation) -> Instruction {
    instruction(ValueType::Int, operation)
}
fn unit_function() -> Function {
    Function {
        instructions: vec![
            int(Operation::Constant(0)),
            instruction(ValueType::Unit, Operation::Constant(0)),
        ],
        state: 0,
        reply: 1,
    }
}

fn program() -> Program {
    Program {
        source_files: Vec::new(),
        schemas: wings_abi::TypeSchemas::default(),
        init_parameters: Vec::new(),
        init_source_parameters: None,
        native: vec![],
        capabilities: vec![],
        supervisor: None,
        external_actors: Vec::new(),
        name: "Counter".into(),
        state: ValueType::Int,
        functions: Vec::new(),
        initializer: unit_function(),
        handlers: Vec::new(),
    }
}

fn handler(
    name: &str,
    parameters: Vec<(&str, ValueType)>,
    reply: Option<ValueType>,
    function: Function,
) -> Handler {
    let kind = match (reply, parameters.first()) {
        (Some(_), _) => HandlerKind::Request,
        (None, Some((_, ValueType::RequestId))) => HandlerKind::Reply,
        _ => HandlerKind::Message,
    };
    let completion = (kind == HandlerKind::Reply)
        .then(|| parameters.get(2).map(|(_, ty)| *ty))
        .flatten();
    let parameters = parameters
        .into_iter()
        .map(|(n, ty)| (n.into(), ty))
        .collect();
    Handler {
        name: name.into(),
        public: !kind.is_system(),
        source_line: None,
        kind,
        parameters,
        reply,
        source_parameters: None,
        context: vec![],
        completion,
        function,
    }
}

fn library_contains(directory: &Directory, symbol: &str) -> bool {
    let bytes = fs::read(directory.artifact().join(library_name())).unwrap();
    bytes.windows(symbol.len()).any(|w| w == symbol.as_bytes())
}

fn build_and_read(program: &Program, directory: &Directory) -> Manifest {
    build(program, &directory.artifact()).unwrap();
    ArtifactManifest::read(&directory.artifact())
        .unwrap()
        .actors
        .into_iter()
        .next()
        .unwrap()
}

fn pair_record() -> RecordSchema {
    RecordSchema {
        name: "Pair".into(),
        fields: vec![
            ("first".into(), ValueType::Int),
            ("second".into(), ValueType::Int),
        ],
    }
}

fn leaf_adder() -> Procedure {
    Procedure {
        name: "add".into(),
        parameters: vec![("a".into(), ValueType::Int), ("b".into(), ValueType::Int)],
        result: ValueType::Int,
        function: Function {
            instructions: vec![
                instruction(ValueType::Unit, Operation::Constant(0)),
                int(Operation::Argument(0)),
                int(Operation::Argument(1)),
                int(Operation::Binary(Operator::Add, 1, 2)),
            ],
            state: 0,
            reply: 3,
        },
        source_line: None,
    }
}

fn even_odd_procedures() -> Vec<Procedure> {
    // even(n) = if n == 0 { 1 } else { odd(n - 1) }
    // odd(n)  = if n == 0 { 0 } else { even(n - 1) }
    let make = |name: &str, base: i64, callee: usize| Procedure {
        name: name.into(),
        parameters: vec![("n".into(), ValueType::Int)],
        result: ValueType::Int,
        function: Function {
            instructions: vec![
                instruction(ValueType::Unit, Operation::Constant(0)),
                int(Operation::Argument(0)),
                int(Operation::Constant(0)),
                instruction(ValueType::Bool, Operation::Compare(Comparison::Equal, 1, 2)),
                instruction(ValueType::Unit, Operation::If(3)),
                int(Operation::Constant(base)),
                instruction(ValueType::Unit, Operation::Else(vec![5])),
                int(Operation::Constant(1)),
                int(Operation::Binary(Operator::Subtract, 1, 7)),
                int(Operation::Call {
                    function: callee,
                    arguments: vec![8],
                }),
                int(Operation::EndIf(vec![9])),
            ],
            state: 0,
            reply: 10,
        },
        source_line: None,
    };
    vec![make("even", 1, 1), make("odd", 0, 0)]
}

#[path = "programs/boundaries.rs"]
mod boundaries;
#[path = "programs/bundles.rs"]
mod bundles;
#[path = "programs/direct_entries.rs"]
mod direct_entries;
#[path = "programs/effects.rs"]
mod effects;
#[path = "programs/handlers.rs"]
mod handlers;
#[path = "programs/procedures.rs"]
mod procedures;
