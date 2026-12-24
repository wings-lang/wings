use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use wings_abi::ValueType;
use wings_analysis::native::{Function as NativeFunction, Library, Parameter, Return};
use wings_ir::{Function, Program};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let id = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("wings-native-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn program(native: Vec<Library>, capabilities: Vec<(String, bool)>) -> Program {
    Program {
        source_files: Vec::new(),
        native,
        capabilities,
        name: "Native".into(),
        records: Vec::new(),
        list_schemas: Vec::new(),
        map_schemas: Vec::new(),
        external_actors: Vec::new(),
        state: ValueType::Int,
        init_parameters: Vec::new(),
        init_source_parameters: None,
        initializer: Function {
            instructions: Vec::new(),
            state: 0,
            reply: 0,
        },
        functions: Vec::new(),
        handlers: Vec::new(),
        supervisor: None,
    }
}

fn simple_library(name: &str) -> Library {
    Library {
        name: name.into(),
        link: "c".into(),
        header: "stdlib".into(),
        resources: Vec::new(),
        functions: vec![NativeFunction {
            name: "Ping".into(),
            symbol: "labs".into(),
            parameters: vec![Parameter::Int],
            result: Return::Int,
        }],
    }
}

fn emitted(function: &NativeFunction) -> String {
    let mut source = String::new();
    super::emit_function(&mut source, function);
    source
}

#[test]
fn bindings_only_include_libraries_with_a_native_capability_grant() {
    let skipped = program(vec![simple_library("Skipped")], Vec::new());
    assert!(super::bindings(&[skipped]).unwrap().is_empty());

    let granted = program(
        vec![simple_library("Granted")],
        vec![("native.Granted".into(), true)],
    );
    let granted_programs = [granted];
    let libraries = super::bindings(&granted_programs).unwrap();
    assert_eq!(libraries.len(), 1);
    assert!(libraries.contains_key("Granted"));

    let first = program(
        vec![simple_library("Granted")],
        vec![("native.Granted".into(), true)],
    );
    let second = program(
        vec![simple_library("Granted")],
        vec![("native.Granted".into(), true)],
    );
    assert_eq!(super::bindings(&[first, second]).unwrap().len(), 1);
}

#[test]
fn bindings_reject_conflicting_aliases_and_too_many_libraries() {
    let first = program(
        vec![simple_library("Clash")],
        vec![("native.Clash".into(), true)],
    );
    let mut other = simple_library("Clash");
    other.link = "m".into();
    let second = program(vec![other], vec![("native.Clash".into(), true)]);
    assert_eq!(
        super::bindings(&[first, second]).unwrap_err(),
        "conflicting declarations for native alias Clash"
    );

    let mut many = Vec::new();
    let mut grants = Vec::new();
    for index in 0..17 {
        let name = format!("lib{index}");
        many.push(simple_library(&name));
        grants.push((format!("native.{name}"), true));
    }
    assert_eq!(
        super::bindings(&[program(many, grants)]).unwrap_err(),
        "application exceeds 16 native libraries"
    );

    let invalid = Library {
        name: "bad-name".into(),
        ..simple_library("Ignored")
    };
    assert!(super::bindings(&[program(vec![invalid], Vec::new())]).is_err());
}

#[test]
fn emit_function_covers_every_parameter_kind() {
    let function = NativeFunction {
        name: "All".into(),
        symbol: "all".into(),
        parameters: vec![
            Parameter::Int,
            Parameter::Int32,
            Parameter::Float,
            Parameter::Str,
            Parameter::Bytes,
            Parameter::Length,
            Parameter::Config,
            Parameter::Null,
            Parameter::Constant("MY_CONST".into()),
            Parameter::Tail,
            Parameter::Out("res".into()),
            Parameter::Borrow("res".into()),
            Parameter::Take("res".into()),
        ],
        result: Return::Int,
    };
    let source = emitted(&function);
    assert!(source.contains("int64_t n0; if (!read_int(&data, &size, &n0)) return 0;"));
    assert!(source.contains("if (n1 < INT32_MIN || n1 > INT32_MAX) return 0;"));
    assert!(source.contains("(int32_t)n1"));
    assert!(source.contains("parse_real(p2, len2, &f2)"));
    assert!(source.contains("memchr(p3, 0, len3)"));
    assert!(source.contains("read_buffer(&data, &size, &p4, &len4)"));
    assert!(source.contains("const char *tail = NULL;"));
    assert!(source.contains("if (tail)"));
    assert!(source.contains("if (slot_res) return 0;"));
    assert!(source.contains("if (!slot_res) return 0;"));
    assert!(source.contains("slot_res = NULL;"));
    assert!(source.contains("MY_CONST"));
    assert!(source.contains("config"));
    assert!(source.contains("NULL"));
    assert!(source.contains("return integer(result);"));
}

#[test]
fn emit_function_covers_every_return_kind() {
    let make = |result| NativeFunction {
        name: "M".into(),
        symbol: "m".into(),
        parameters: Vec::new(),
        result,
    };
    assert!(emitted(&make(Return::Float)).contains("return real(result);"));
    assert!(emitted(&make(Return::Str)).contains("return string_reply(result);"));
    assert!(emitted(&make(Return::Bytes("len0".into()))).contains("reply(result, len0())"));
    assert!(emitted(&make(Return::Void)).contains("return reply(NULL, 0);"));
}

#[test]
fn link_port_writes_a_dispatch_source_for_granted_libraries() {
    let directory = Directory::new();
    let mut library = simple_library("NativeMath");
    library.resources = vec!["res".into()];
    let program = program(vec![library], vec![("native.NativeMath".into(), true)]);
    let mut command = Command::new("cc");
    super::link_port(&[program], &directory.0, &mut command).unwrap();
    let source = std::fs::read_to_string(directory.0.join("port.c")).unwrap();
    assert!(source.contains("#include <stdlib.h>"));
    assert!(source.contains("static res *slot_res;"));
    assert!(source.contains("strcmp(alias, \"NativeMath\")"));
    assert!(source.contains("strcmp(method, \"Ping\")"));
    let args: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert!(args.contains(&"-DWINGS_NATIVE".to_string()));
    assert!(args.contains(&"-lc".to_string()));
}

#[test]
fn link_port_skips_configuration_without_granted_native_libraries() {
    let directory = Directory::new();
    let program = program(vec![simple_library("Skipped")], Vec::new());
    let mut command = Command::new("cc");
    super::link_port(&[program], &directory.0, &mut command).unwrap();
    assert!(!directory.0.join("port.c").exists());
    assert_eq!(command.get_args().count(), 0);
}

#[test]
fn link_port_reports_a_port_source_write_failure() {
    let directory = Directory::new();
    let missing = directory.0.join("missing");
    let program = program(
        vec![simple_library("NativeMath")],
        vec![("native.NativeMath".into(), true)],
    );
    let mut command = Command::new("cc");
    let error = super::link_port(&[program], &missing, &mut command).unwrap_err();
    assert!(error.starts_with("write native port:"));
}

#[test]
fn build_port_is_a_noop_without_granted_native_libraries() {
    let directory = Directory::new();
    let program = program(vec![simple_library("Skipped")], Vec::new());
    super::build_port(&[program], &directory.0).unwrap();
    assert!(!directory.0.join("native-port").exists());
    assert!(!directory.0.join("port.c").exists());
}

#[test]
fn build_port_compiles_a_native_dispatch_binary() {
    let directory = Directory::new();
    let program = program(
        vec![Library {
            name: "NativeMath".into(),
            link: "c".into(),
            header: "stdlib".into(),
            resources: Vec::new(),
            functions: vec![NativeFunction {
                name: "Labs".into(),
                symbol: "labs".into(),
                parameters: vec![Parameter::Int],
                result: Return::Int,
            }],
        }],
        vec![("native.NativeMath".into(), true)],
    );
    super::build_port(&[program], &directory.0).unwrap();
    assert!(directory.0.join("native-port").exists());
    assert!(!directory.0.join("port.c").exists());
}

#[test]
fn build_port_reports_a_link_failure() {
    let directory = Directory::new();
    let program = program(
        vec![Library {
            name: "Broken".into(),
            link: "c".into(),
            header: "stdlib".into(),
            resources: Vec::new(),
            functions: vec![NativeFunction {
                name: "Missing".into(),
                symbol: "wings_missing_native_symbol".into(),
                parameters: Vec::new(),
                result: Return::Void,
            }],
        }],
        vec![("native.Broken".into(), true)],
    );
    let error = super::build_port(&[program], &directory.0).unwrap_err();
    assert!(error.starts_with("native port link failed:"));
}
