//! Extended IR-lowering tests: each test lowers a small actor through the full
//! frontend pipeline and inspects the resulting `wings-ir` instruction stream.

use super::*;
use crate::check;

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

mod actors;
mod control_flow;
mod expressions;
mod messaging;
mod robustness;
mod values;
