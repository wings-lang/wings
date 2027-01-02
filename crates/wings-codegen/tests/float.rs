#![cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use wings_abi::{HandlerKind, ValueType};
use wings_artifact::ArtifactManifest;
use wings_codegen::build;
use wings_ir::*;

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let id = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("wings-cg-fl-{}-{id}", std::process::id()));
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
fn float(operation: Operation) -> Instruction {
    instruction(ValueType::Float, operation)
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

fn float_program() -> Program {
    Program {
        source_files: Vec::new(),
        schemas: wings_abi::TypeSchemas::default(),
        init_parameters: Vec::new(),
        init_source_parameters: None,
        native: vec![],
        capabilities: vec![],
        supervisor: None,
        external_actors: Vec::new(),
        name: "Floats".into(),
        state: ValueType::Int,
        functions: Vec::new(),
        initializer: unit_function(),
        handlers: Vec::new(),
    }
}

fn handler(name: &str, reply: Option<ValueType>, function: Function) -> Handler {
    Handler {
        name: name.into(),
        public: true,
        source_line: None,
        kind: if reply.is_some() {
            HandlerKind::Request
        } else {
            HandlerKind::Message
        },
        parameters: vec![],
        reply,
        source_parameters: None,
        context: vec![],
        completion: None,
        function,
    }
}

fn float_handler_function(instructions: Vec<Instruction>) -> Function {
    // state register 0, reply register is appended by the caller list
    Function {
        state: 0,
        reply: instructions.len() - 1,
        instructions,
    }
}

#[test]
fn builds_float_arithmetic_and_conversion_handlers() {
    let directory = Directory::new();
    let mut program = float_program();
    let one_five = float(Operation::Constant(1.5f64.to_bits() as i64));
    let two_five = float(Operation::Constant(2.5f64.to_bits() as i64));
    program.handlers.push(handler(
        "Arith",
        Some(ValueType::Float),
        float_handler_function(vec![
            instruction(ValueType::Int, Operation::State),
            one_five,
            two_five,
            float(Operation::Binary(Operator::Add, 1, 2)),
            float(Operation::Binary(Operator::Multiply, 3, 2)),
            float(Operation::Negate(4)),
        ]),
    ));
    program.handlers.push(handler(
        "Compare",
        Some(ValueType::Bool),
        float_handler_function(vec![
            instruction(ValueType::Int, Operation::State),
            float(Operation::Constant(1.5f64.to_bits() as i64)),
            float(Operation::Constant(2.5f64.to_bits() as i64)),
            instruction(ValueType::Bool, Operation::Compare(Comparison::Less, 1, 2)),
        ]),
    ));
    program.handlers.push(handler(
        "Convert",
        Some(ValueType::Int),
        float_handler_function(vec![
            instruction(ValueType::Int, Operation::State),
            float(Operation::Constant(7.5f64.to_bits() as i64)),
            int(Operation::FloatToInt(1)),
        ]),
    ));
    program.handlers.push(handler(
        "Widen",
        Some(ValueType::Float),
        float_handler_function(vec![
            instruction(ValueType::Int, Operation::State),
            int(Operation::Constant(3)),
            float(Operation::IntToFloat(1)),
        ]),
    ));
    program.handlers.push(handler(
        "Render",
        Some(ValueType::StringRef),
        float_handler_function(vec![
            instruction(ValueType::Int, Operation::State),
            float(Operation::Constant(0.25f64.to_bits() as i64)),
            instruction(ValueType::StringRef, Operation::FloatToString(1)),
        ]),
    ));
    build(&program, &directory.artifact()).unwrap();
    let manifest = ArtifactManifest::read(&directory.artifact()).unwrap();
    assert_eq!(manifest.actors[0].handlers.len(), 5);
}

#[test]
fn validates_float_operand_types() {
    let mut program = float_program();
    // mismatched: Float result but Int operands — the IR validator must reject
    program.handlers.push(handler(
        "Bad",
        Some(ValueType::Float),
        float_handler_function(vec![
            instruction(ValueType::Int, Operation::State),
            int(Operation::Constant(1)),
            int(Operation::Constant(2)),
            float(Operation::Binary(Operator::Add, 1, 2)),
        ]),
    ));
    assert!(program.validate().is_err());

    let mut program = float_program();
    // remainder on floats is not a valid operation pair
    program.handlers.push(handler(
        "Rem",
        Some(ValueType::Float),
        float_handler_function(vec![
            instruction(ValueType::Int, Operation::State),
            float(Operation::Constant(1.5f64.to_bits() as i64)),
            float(Operation::Constant(0.5f64.to_bits() as i64)),
            float(Operation::Binary(Operator::Remainder, 1, 2)),
        ]),
    ));
    assert!(program.validate().is_err());
}
