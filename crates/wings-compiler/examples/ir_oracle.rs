//! Standalone CLI bridge for `wings_ir::eval::ActorInstance` so Python AOT
//! differential scripts can compare the pure Safe Rust IR reference interpreter
//! directly against compiled LLVM `O0` and `O3` native modules.

use std::env;
use std::fs;
use std::io::Read;

use serde_json::{Value as Json, json};
use wings_abi::ValueType;
use wings_ir::eval::{ActorInstance, EvalLimits, Value};

fn parse_arg(raw: &Json, ty: ValueType) -> Result<Value, String> {
    match ty {
        ValueType::Int => raw
            .as_i64()
            .map(Value::Int)
            .ok_or_else(|| format!("expected int argument, got {raw}")),
        ValueType::Float => raw
            .as_f64()
            .map(Value::Float)
            .ok_or_else(|| format!("expected float argument, got {raw}")),
        ValueType::Bool => raw
            .as_bool()
            .map(Value::Bool)
            .ok_or_else(|| format!("expected bool argument, got {raw}")),
        ValueType::StringRef => raw
            .as_str()
            .map(|s| Value::Str(s.to_owned()))
            .ok_or_else(|| format!("expected str argument, got {raw}")),
        ValueType::BytesRef => {
            let arr = raw
                .as_array()
                .ok_or_else(|| format!("expected byte array argument, got {raw}"))?;
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let b = item
                    .as_u64()
                    .and_then(|v| u8::try_from(v).ok())
                    .ok_or_else(|| format!("invalid byte value {item}"))?;
                out.push(b);
            }
            Ok(Value::Bytes(out))
        }
        ValueType::Unit => Ok(Value::Unit),
        other => Err(format!("unsupported CLI oracle argument type {other:?}")),
    }
}

fn value_to_json(val: &Value) -> Json {
    match val {
        Value::Int(v) => json!(v),
        Value::Float(v) => {
            if v.is_finite() {
                json!(v)
            } else {
                json!(v.to_string())
            }
        }
        Value::Bool(v) => json!(v),
        Value::Unit => Json::Null,
        Value::Pid(v) | Value::RequestId(v) => json!(v),
        Value::Str(s) => json!(s),
        Value::Bytes(b) => json!(b),
        Value::Json(j) => json!(j.render()),
        Value::List(items) => Json::Array(items.iter().map(value_to_json).collect()),
        Value::Record { fields, .. } => Json::Array(fields.iter().map(value_to_json).collect()),
        Value::Map { entries, .. } => json!(entries.len()),
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() != 2 {
        eprintln!("usage: ir_oracle <source.wings> < calls.json");
        std::process::exit(2);
    }
    let source = fs::read_to_string(&args[1]).unwrap_or_else(|e| {
        eprintln!("failed to read {}: {e}", args[1]);
        std::process::exit(2);
    });
    let mut stdin_buf = String::new();
    std::io::stdin().read_to_string(&mut stdin_buf).unwrap();
    let calls: Vec<Json> = serde_json::from_str(&stdin_buf).unwrap_or_else(|e| {
        eprintln!("invalid calls JSON: {e}");
        std::process::exit(2);
    });

    let analysis = wings_compiler::check(&source);
    if !analysis.diagnostics.is_empty() {
        eprintln!(
            "semantic diagnostics:\n{}",
            wings_compiler::render_diagnostics(&args[1], &source, &analysis)
        );
        std::process::exit(1);
    }
    let program = wings_compiler::lower(&analysis).unwrap_or_else(|e| {
        eprintln!("lowering failed: {e}");
        std::process::exit(1);
    });
    let handlers = program.handlers.clone();
    let mut actor = ActorInstance::new(program, &[], EvalLimits::default()).unwrap_or_else(|e| {
        eprintln!("oracle init failed: {e}");
        std::process::exit(1);
    });

    let mut results = Vec::with_capacity(calls.len());
    for call in &calls {
        let name = call["handler"].as_str().expect("call.handler");
        let raw_args = call["args"].as_array().expect("call.args");
        let (idx, handler) = handlers
            .iter()
            .enumerate()
            .find(|(_, h)| h.name == name)
            .unwrap_or_else(|| panic!("unknown handler {name}"));
        assert_eq!(
            raw_args.len(),
            handler.parameters.len(),
            "arity mismatch for {name}"
        );
        let parsed_args: Vec<Value> = raw_args
            .iter()
            .zip(&handler.parameters)
            .map(|(v, (_, ty))| parse_arg(v, *ty).expect("parse arg"))
            .collect();
        match actor.call_handler(idx, &parsed_args) {
            Ok(reply) => results.push(json!({
                "ok": true,
                "reply": value_to_json(&reply),
            })),
            Err(fault) => results.push(json!({
                "ok": false,
                "fault": format!("{fault:?}"),
                "status": fault.abi_status(),
            })),
        }
    }
    println!("{}", serde_json::to_string(&results).unwrap());
}
