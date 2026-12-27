//! Extended IR-lowering tests: each test lowers a small actor through the full
//! frontend pipeline and inspects the resulting `wings-ir` instruction stream.

use crate::check;
use crate::lower::*;

fn handler<'a>(program: &'a Program, name: &str) -> &'a Handler {
    program
        .handlers
        .iter()
        .find(|handler| handler.name == name)
        .unwrap_or_else(|| panic!("missing handler '{name}'"))
}

fn procedure<'a>(program: &'a Program, name: &str) -> &'a Procedure {
    program
        .functions
        .iter()
        .find(|function| function.name == name)
        .unwrap_or_else(|| panic!("missing function '{name}'"))
}

fn positions(function: &Function, predicate: impl Fn(&Operation) -> bool) -> Vec<usize> {
    function
        .instructions
        .iter()
        .enumerate()
        .filter(|(_, instruction)| predicate(&instruction.operation))
        .map(|(index, _)| index)
        .collect()
}

fn count(function: &Function, predicate: impl Fn(&Operation) -> bool) -> usize {
    positions(function, predicate).len()
}

fn op_at(function: &Function, index: usize) -> &Operation {
    &function.instructions[index].operation
}

fn lower_ok(source: &str) -> Program {
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}\nsource:\n{source}",
        analysis.diagnostics
    );
    lower(&analysis).expect("lowering failed")
}

#[test]
fn handlers_record_their_declaration_source_line() {
    let program = lower_ok("actor P {\n  on first -> int { 1 }\n\n  on second -> int { 2 }\n}\n");
    assert_eq!(handler(&program, "first").source_line, Some(2));
    assert_eq!(handler(&program, "second").source_line, Some(4));
}

#[test]
fn procedures_record_their_declaration_source_line() {
    let program = lower_ok(
        "actor P {\n  fn double(v: int) -> int { v * 2 }\n  fn quad(v: int) -> int => double(double(v))\n  on go -> int { quad(2) }\n}\n",
    );
    assert_eq!(procedure(&program, "double").source_line, Some(2));
    assert_eq!(procedure(&program, "quad").source_line, Some(3));
}

#[test]
fn lowering_records_source_files_and_instruction_lines() {
    let directory = std::env::temp_dir().join(format!("wings-source-lines-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("lines.wings");
    std::fs::write(
        &path,
        "actor P {\n  on go -> int {\n    let a = 1\n    return a\n  }\n}\n",
    )
    .unwrap();
    let module = crate::check_file(&path);
    let _ = std::fs::remove_dir_all(&directory);
    let analysis = module.analysis.expect("analysis");
    let program = lower(&analysis).expect("lowering failed");
    assert_eq!(program.source_files.len(), 1);
    assert!(program.source_files[0].ends_with("lines.wings"));
    let function = &handler(&program, "go").function;
    let lines: Vec<(u32, u32)> = function
        .instructions
        .iter()
        .filter_map(|instruction| instruction.source)
        .map(|source| (source.file, source.line))
        .collect();
    assert!(lines.contains(&(0, 3)), "missing let line: {lines:?}");
    assert!(lines.contains(&(0, 4)), "missing return line: {lines:?}");
}

mod actors;
mod control_flow;
mod expressions;
mod messaging;
mod robustness;
mod values;
