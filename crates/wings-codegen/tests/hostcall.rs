#![cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use wings_abi::{HandlerKind, ValueType};
use wings_artifact::{ArtifactManifest, Manifest, direct_handler_symbol, library_name};
use wings_codegen::build;
use wings_ir::*;

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let id = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("wings-cg-hc-{}-{id}", std::process::id()));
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
    let instructions = vec![
        int(Operation::Constant(0)),
        instruction(ValueType::Unit, Operation::Constant(0)),
    ];
    Function {
        instructions,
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

#[test]
fn builds_hostcall_effect_handler() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Invoke",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Constant(1000)),
                instruction(
                    ValueType::StringRef,
                    Operation::StringLiteral("echo".into()),
                ),
                instruction(ValueType::BytesRef, Operation::BytesLiteral(vec![1, 2, 3])),
                instruction(
                    ValueType::BytesRef,
                    Operation::Hostcall {
                        timeout: 1,
                        arguments: vec![2, 3],
                    },
                ),
                int(Operation::BytesLen(4)),
            ],
            state: 5,
            reply: 5,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
    assert!(!library_contains(&directory, &direct_handler_symbol(0, 0)));
}

#[test]
fn builds_async_hostcall_effect_handler() {
    let directory = Directory::new();
    let mut program = program();
    // `req` cannot be a handler reply, so the program compares the fresh
    // capability against null and replies with the boolean.
    program.handlers.push(handler(
        "Submit",
        vec![],
        Some(ValueType::Bool),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Constant(1000)),
                instruction(
                    ValueType::StringRef,
                    Operation::StringLiteral("io.echo".into()),
                ),
                instruction(ValueType::BytesRef, Operation::BytesLiteral(vec![1, 2, 3])),
                instruction(
                    ValueType::RequestId,
                    Operation::AsyncHostcall {
                        callback: 1,
                        timeout: 1,
                        arguments: vec![2, 3],
                        context: vec![0],
                    },
                ),
                instruction(ValueType::RequestId, Operation::NullRequestId),
                instruction(
                    ValueType::Bool,
                    Operation::Compare(Comparison::NotEqual, 4, 5),
                ),
            ],
            state: 0,
            reply: 6,
        },
    ));
    program.handlers.push(Handler {
        public: false,
        source_line: None,
        name: "IoDone".into(),
        kind: HandlerKind::Reply,
        parameters: vec![
            ("id".into(), ValueType::RequestId),
            ("status".into(), ValueType::Int),
            ("value".into(), ValueType::BytesRef),
            ("ctx".into(), ValueType::Int),
        ],
        reply: None,
        source_parameters: None,
        context: vec![ValueType::Int],
        completion: Some(ValueType::BytesRef),
        function: unit_function(),
    });
    program.validate().unwrap();
    build_and_read(&program, &directory);
    assert!(!library_contains(&directory, &direct_handler_symbol(0, 0)));
}
