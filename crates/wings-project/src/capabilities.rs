use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use wings_syntax::MAX_SOURCE_BYTES;
use wings_syntax::ast::{Block, Expr, ExprKind, InterpolatedPart, Program, Statement, TestCase};

use super::{MANIFEST, Package, read_source_bounded, valid_capability};

const MAX_SCAN_FILES: usize = 4096;
const MAX_SCAN_BYTES: usize = 32 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageCapabilities {
    pub label: String,
    pub capabilities: BTreeSet<(String, bool)>,
}

pub(super) fn scan_package(
    package: &Package,
    root: &Path,
) -> Result<BTreeSet<(String, bool)>, String> {
    let mut capabilities = BTreeSet::new();
    if let Some(archive) = &package.archive {
        let nested_roots: Vec<&Path> = archive
            .files
            .keys()
            .filter(|path| path.file_name().is_some_and(|name| name == MANIFEST))
            .filter_map(|path| {
                path.parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
            })
            .collect();
        let mut file_count = 0usize;
        let mut total_bytes = 0usize;
        for (path, data) in &archive.files {
            if path.extension().is_none_or(|ext| ext != "wings") {
                continue;
            }
            if path.parent().is_some_and(|parent| {
                parent.components().any(|component| {
                    matches!(
                        component.as_os_str().to_str(),
                        Some("vendor" | "target" | ".git")
                    )
                })
            }) {
                continue;
            }
            if nested_roots.iter().any(|nested| path.starts_with(nested)) {
                continue;
            }
            file_count += 1;
            if file_count > MAX_SCAN_FILES {
                return Err(format!("package exceeds {MAX_SCAN_FILES} source files"));
            }
            if data.len() > MAX_SOURCE_BYTES {
                return Err(format!("{}: source exceeds size limit", path.display()));
            }
            total_bytes = total_bytes.saturating_add(data.len());
            if total_bytes > MAX_SCAN_BYTES {
                return Err(format!("package sources exceed {MAX_SCAN_BYTES} bytes"));
            }
            let text =
                std::str::from_utf8(data).map_err(|err| format!("{}: {err}", path.display()))?;
            scan_text(text, &mut capabilities)
                .map_err(|err| format!("{}: {err}", path.display()))?;
        }
        return Ok(capabilities);
    }
    for (path, text) in local_sources(root)? {
        scan_text(&text, &mut capabilities).map_err(|err| format!("{}: {err}", path.display()))?;
    }
    Ok(capabilities)
}

pub(super) fn local_sources(root: &Path) -> Result<Vec<(PathBuf, String)>, String> {
    let mut stack = vec![root.to_path_buf()];
    let mut paths = Vec::new();
    while let Some(directory) = stack.pop() {
        let mut entries = Vec::new();
        for entry in fs::read_dir(&directory).map_err(|err| err.to_string())? {
            entries.push(entry.map_err(|err| err.to_string())?);
        }
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let kind = entry.file_type().map_err(|err| err.to_string())?;
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                let name = entry.file_name();
                if matches!(name.to_str(), Some("vendor" | "target" | ".git")) {
                    continue;
                }
                if path != root
                    && path
                        .join(MANIFEST)
                        .try_exists()
                        .map_err(|err| err.to_string())?
                {
                    continue;
                }
                stack.push(path);
            } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "wings") {
                paths.push(path);
            }
        }
    }
    paths.sort();
    if paths.len() > MAX_SCAN_FILES {
        return Err(format!("package exceeds {MAX_SCAN_FILES} source files"));
    }
    let mut total = 0usize;
    let mut sources = Vec::with_capacity(paths.len());
    for path in paths {
        let metadata = fs::symlink_metadata(&path).map_err(|err| err.to_string())?;
        if !metadata.is_file() {
            continue;
        }
        if metadata.len() > MAX_SOURCE_BYTES as u64 {
            return Err(format!("{}: source exceeds size limit", path.display()));
        }
        total += metadata.len() as usize;
        if total > MAX_SCAN_BYTES {
            return Err(format!("package sources exceed {MAX_SCAN_BYTES} bytes"));
        }
        let text = read_source_bounded(&path)?;
        sources.push((path, text));
    }
    Ok(sources)
}

fn scan_text(text: &str, capabilities: &mut BTreeSet<(String, bool)>) -> Result<(), String> {
    let (parsed, _) = wings_syntax::parse_module(text);
    if let Some(diagnostic) = parsed.diagnostics.first() {
        return Err(format!(
            "cannot scan capabilities: {}: {}",
            diagnostic.code, diagnostic.message
        ));
    }
    scan_program(&parsed.program, capabilities);
    Ok(())
}

fn record(expr: &Expr, asynchronous: bool, capabilities: &mut BTreeSet<(String, bool)>) {
    match &expr.kind {
        ExprKind::String(name) if valid_capability(name) => {
            capabilities.insert((name.clone(), asynchronous));
        }
        ExprKind::String(_) => {
            capabilities.insert(("<invalid>".to_string(), asynchronous));
        }
        _ => {
            capabilities.insert(("<unknown>".to_string(), asynchronous));
        }
    }
}

fn scan_program(program: &Program, capabilities: &mut BTreeSet<(String, bool)>) {
    for constant in &program.consts {
        scan_expr(&constant.value, capabilities);
    }
    for function in &program.functions {
        scan_parameters(&function.parameters, capabilities);
        scan_block(&function.body, capabilities);
    }
    for actor in &program.actors {
        scan_parameters(&actor.parameters, capabilities);
        for state in &actor.states {
            scan_expr(&state.default, capabilities);
        }
        for handler in &actor.handlers {
            scan_parameters(&handler.parameters, capabilities);
            scan_block(&handler.body, capabilities);
        }
        for function in &actor.functions {
            scan_parameters(&function.parameters, capabilities);
            scan_block(&function.body, capabilities);
        }
    }
    for supervisor in &program.supervisors {
        scan_parameters(&supervisor.parameters, capabilities);
        if let Some((_, expr)) = &supervisor.max_restarts {
            scan_expr(expr, capabilities);
        }
        if let Some((_, expr)) = &supervisor.within {
            scan_expr(expr, capabilities);
        }
        for child in &supervisor.children {
            for argument in &child.arguments {
                scan_expr(argument, capabilities);
            }
        }
    }
    for test in &program.tests {
        scan_test(test, capabilities);
    }
}

fn scan_test(test: &TestCase, capabilities: &mut BTreeSet<(String, bool)>) {
    scan_block(&test.body, capabilities);
    for function in &test.functions {
        scan_parameters(&function.parameters, capabilities);
        scan_block(&function.body, capabilities);
    }
}

fn scan_parameters(
    parameters: &[wings_syntax::ast::Parameter],
    capabilities: &mut BTreeSet<(String, bool)>,
) {
    for parameter in parameters {
        if let Some(default) = &parameter.default {
            scan_expr(default, capabilities);
        }
    }
}

fn scan_block(block: &Block, capabilities: &mut BTreeSet<(String, bool)>) {
    for statement in &block.statements {
        scan_statement(statement, capabilities);
    }
    if let Some(tail) = &block.tail {
        scan_expr(tail, capabilities);
    }
}

fn scan_statement(statement: &Statement, capabilities: &mut BTreeSet<(String, bool)>) {
    match statement {
        Statement::Let { value, .. } => scan_expr(value, capabilities),
        Statement::LetElse {
            value,
            guards,
            else_branch,
            ..
        } => {
            scan_expr(value, capabilities);
            for (_, guard) in guards {
                scan_expr(guard, capabilities);
            }
            scan_block(else_branch, capabilities);
        }
        Statement::Assign { value, .. } => scan_expr(value, capabilities),
        Statement::MapAssign { key, value, .. } => {
            scan_expr(key, capabilities);
            scan_expr(value, capabilities);
        }
        Statement::While {
            condition, body, ..
        } => {
            scan_expr(condition, capabilities);
            scan_block(body, capabilities);
        }
        Statement::ForRange {
            start, end, body, ..
        } => {
            scan_expr(start, capabilities);
            scan_expr(end, capabilities);
            scan_block(body, capabilities);
        }
        Statement::ForList { list, body, .. } => {
            scan_expr(list, capabilities);
            scan_block(body, capabilities);
        }
        Statement::ForMap { map, body, .. } => {
            scan_expr(map, capabilities);
            scan_block(body, capabilities);
        }
        Statement::Expr(expr) => scan_expr(expr, capabilities),
    }
}

fn scan_exprs(exprs: &[Expr], capabilities: &mut BTreeSet<(String, bool)>) {
    for expr in exprs {
        scan_expr(expr, capabilities);
    }
}

fn scan_expr(expr: &Expr, capabilities: &mut BTreeSet<(String, bool)>) {
    match &expr.kind {
        ExprKind::Call { callee, arguments } => {
            if callee.text == "hostcall" {
                match arguments.first() {
                    Some(capability) => record(capability, false, capabilities),
                    None => {
                        capabilities.insert(("<unknown>".to_string(), false));
                    }
                }
            }
            scan_exprs(arguments, capabilities);
        }
        ExprKind::HostcallAsync {
            capability,
            payload,
            timeout,
            then_args,
            ..
        } => {
            record(capability, true, capabilities);
            scan_expr(payload, capabilities);
            scan_expr(timeout, capabilities);
            scan_exprs(then_args, capabilities);
        }
        ExprKind::Spawn { arguments, .. } => scan_exprs(arguments, capabilities),
        ExprKind::List { elements, tail } => {
            scan_exprs(elements, capabilities);
            if let Some(tail) = tail {
                scan_expr(tail, capabilities);
            }
        }
        ExprKind::ListComprehension {
            list,
            conditions,
            body,
            ..
        } => {
            scan_expr(list, capabilities);
            for (_, condition) in conditions {
                scan_expr(condition, capabilities);
            }
            scan_expr(body, capabilities);
        }
        ExprKind::Map(entries) => {
            for (key, value) in entries {
                scan_expr(key, capabilities);
                scan_expr(value, capabilities);
            }
        }
        ExprKind::StructInit { base, fields, .. } => {
            if let Some(base) = base {
                scan_expr(base, capabilities);
            }
            for (_, value) in fields {
                scan_expr(value, capabilities);
            }
        }
        ExprKind::Field { value, .. } => scan_expr(value, capabilities),
        ExprKind::Slice {
            receiver,
            start,
            end,
        } => {
            scan_expr(receiver, capabilities);
            if let Some(start) = start {
                scan_expr(start, capabilities);
            }
            if let Some(end) = end {
                scan_expr(end, capabilities);
            }
        }
        ExprKind::MethodCall {
            receiver,
            arguments,
            ..
        } => {
            scan_expr(receiver, capabilities);
            scan_exprs(arguments, capabilities);
        }
        ExprKind::StaticCall { arguments, .. } => scan_exprs(arguments, capabilities),
        ExprKind::NamedStaticCall { fields, .. } => {
            for (_, value) in fields {
                scan_expr(value, capabilities);
            }
        }
        ExprKind::Argument { value, .. } => scan_expr(value, capabilities),
        ExprKind::Send {
            target, arguments, ..
        } => {
            scan_expr(target, capabilities);
            scan_exprs(arguments, capabilities);
        }
        ExprKind::SendAfter {
            target,
            delay,
            arguments,
            ..
        } => {
            scan_expr(target, capabilities);
            scan_expr(delay, capabilities);
            scan_exprs(arguments, capabilities);
        }
        ExprKind::Monitor { target, .. } => scan_expr(target, capabilities),
        ExprKind::Ask {
            target,
            arguments,
            timeout,
            then_args,
            ..
        } => {
            scan_expr(target, capabilities);
            scan_exprs(arguments, capabilities);
            scan_expr(timeout, capabilities);
            scan_exprs(then_args, capabilities);
        }
        ExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            scan_expr(condition, capabilities);
            scan_block(then_branch, capabilities);
            if let Some(else_branch) = else_branch {
                scan_block(else_branch, capabilities);
            }
        }
        ExprKind::IfLet {
            value,
            guards,
            then_branch,
            else_branch,
            ..
        } => {
            scan_expr(value, capabilities);
            for (_, guard) in guards {
                scan_expr(guard, capabilities);
            }
            scan_block(then_branch, capabilities);
            if let Some(else_branch) = else_branch {
                scan_block(else_branch, capabilities);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            scan_expr(scrutinee, capabilities);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    scan_expr(guard, capabilities);
                }
                scan_block(&arm.body, capabilities);
            }
        }
        ExprKind::Closure { body, .. } => scan_expr(body, capabilities),
        ExprKind::Propagate(inner) | ExprKind::Negate(inner) | ExprKind::Not(inner) => {
            scan_expr(inner, capabilities)
        }
        ExprKind::Return(value) => {
            if let Some(value) = value {
                scan_expr(value, capabilities);
            }
        }
        ExprKind::Binary { left, right, .. } => {
            scan_expr(left, capabilities);
            scan_expr(right, capabilities);
        }
        ExprKind::InterpolatedString(parts) => {
            for part in parts {
                if let InterpolatedPart::Expr(inner) = part {
                    scan_expr(inner, capabilities);
                }
            }
        }
        ExprKind::Integer(_)
        | ExprKind::Duration(_)
        | ExprKind::Size(_)
        | ExprKind::Float(_)
        | ExprKind::String(_)
        | ExprKind::Bytes(_)
        | ExprKind::Boolean(_)
        | ExprKind::Unit
        | ExprKind::Null
        | ExprKind::SelfPid
        | ExprKind::Name(_)
        | ExprKind::Path { .. }
        | ExprKind::FunctionValue { .. }
        | ExprKind::Break(_)
        | ExprKind::Continue(_)
        | ExprKind::Error => {}
    }
}
