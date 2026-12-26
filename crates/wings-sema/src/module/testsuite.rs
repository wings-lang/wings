use super::{ModuleAnalysis, Project, analyze_project, read_source_bounded};
use crate::Type;
use std::path::Path;
use wings_source::Span;
use wings_syntax::ast::*;

const SUITE: &str = "WingsTestSuite";

pub struct TestCaseInfo {
    pub name: Name,
    pub scenario: Option<String>,
    pub takes_seed: bool,
}

impl TestCaseInfo {
    pub fn target(&self) -> &str {
        self.scenario.as_deref().unwrap_or(SUITE)
    }
}

pub(super) struct TestOptions<'test> {
    cases: &'test mut Vec<TestCaseInfo>,
}

pub fn analyze_tests(
    path: &Path,
    frozen: bool,
    mock_host: Option<&str>,
    reject_host: Option<&str>,
) -> Result<(ModuleAnalysis, Vec<TestCaseInfo>), String> {
    let (entry, project) = Project::input(path, frozen)?;
    let mut cases = Vec::new();
    let mut result = analyze_project(
        &entry,
        &project,
        read_source_bounded,
        None,
        Some(TestOptions { cases: &mut cases }),
        None,
    );
    if let Some(analysis) = &mut result.analysis {
        analysis.http_route = None;
        analysis.actor_exports.clear();
        if let Some(name) = reject_host {
            for table in &mut analysis.actor_tables {
                if table.capabilities.remove(&(name.into(), true)).is_some() {
                    table.reject_host = Some(name.into());
                    if let Some(library) = name.strip_prefix("native.") {
                        table.native.retain(|item| item.name != library);
                    }
                }
            }
        }
        if let Some(mock) = mock_host.filter(|_| !cases.is_empty())
            && let Err(message) = install_mock(analysis, mock)
        {
            result.diagnostics.push(super::ModuleDiagnostic {
                path: result.entry.clone(),
                diagnostic: wings_source::Diagnostic::error("T006", message, cases[0].name.span),
            });
        }
        for case in &mut cases {
            let Some(target) = case.scenario.as_deref() else {
                continue;
            };
            let matched =
                analysis
                    .parsed
                    .program
                    .actors
                    .iter()
                    .enumerate()
                    .find_map(|(index, actor)| {
                        if actor.name.text != target
                            || !actor.parameters.is_empty()
                            || analysis.sources.actors[index] != wings_source::SourceId(0)
                        {
                            return None;
                        }
                        actor
                            .handlers
                            .iter()
                            .zip(&analysis.actor_tables[index].handlers)
                            .find_map(|(handler, signature)| {
                                if handler.name.text != "run"
                                    || !handler.is_pub
                                    || signature.reply != Some(Type::Bool)
                                {
                                    return None;
                                }
                                match signature.parameters.as_slice() {
                                    [] => Some(false),
                                    [(_, Type::Int)] => Some(true),
                                    _ => None,
                                }
                            })
                    });
            match matched {
                Some(takes_seed) => case.takes_seed = takes_seed,
                None => {
                    result.diagnostics.push(super::ModuleDiagnostic {
                        path: result.entry.clone(),
                        diagnostic: wings_source::Diagnostic::error(
                            "T005",
                            format!(
                                "run_actor requires a local parameterless actor '{target}' with pub on run -> bool or pub on run(seed: int) -> bool"
                            ),
                            case.name.span,
                        ),
                    });
                }
            }
        }
    }
    Ok((result, cases))
}

pub(super) fn install(program: &mut Program, options: TestOptions<'_>) {
    if program.tests.is_empty() {
        return;
    }
    let mut handlers = Vec::new();
    let names = options.cases;
    for (index, mut case) in program.tests.drain(..).enumerate() {
        let scenario = scenario(&case.body);
        let is_scenario = scenario.is_some();
        let takes_seed = !is_scenario && rewrite_test_seed_block(&mut case.body);
        let reply = assertion(&mut case.body);
        let span = case.name.span;
        names.push(TestCaseInfo {
            scenario,
            takes_seed,
            name: Name {
                text: case.name.text,
                span: case.body.tail.as_ref().map_or(span, |tail| tail.span),
            },
        });
        if is_scenario {
            continue;
        }
        program.functions.extend(case.functions);
        let parameters = if takes_seed {
            vec![Parameter {
                name: Name {
                    text: "__wings_test_seed".into(),
                    span,
                },
                ty: TypeExpr {
                    kind: TypeKind::Named(Name {
                        text: "int".into(),
                        span,
                    }),
                    span,
                },
                default: None,
            }]
        } else {
            Vec::new()
        };
        handlers.push(Handler {
            is_pub: true,
            kind: HandlerKind::Request,
            name: Name {
                text: format!("case_{index}"),
                span,
            },
            parameters,
            reply_type: Some(TypeExpr {
                kind: TypeKind::Named(Name {
                    text: reply.into(),
                    span,
                }),
                span,
            }),
            span: Span::new(span.start, case.body.span.end),
            body: case.body,
        });
    }
    if !handlers.is_empty() {
        let span = Span::new(
            handlers[0].span.start,
            handlers[handlers.len() - 1].span.end,
        );
        program.actors.push(Actor {
            name: Name {
                text: SUITE.into(),
                span,
            },
            is_pub: false,
            native: Vec::new(),
            parameters: Vec::new(),
            implements: Vec::new(),
            structs: Vec::new(),
            enums: Vec::new(),
            states: Vec::new(),
            handlers,
            functions: Vec::new(),
            span,
        });
    }
}

fn assertion(body: &mut Block) -> &'static str {
    let Some(tail) = body.tail.as_mut() else {
        return "bool";
    };
    let ExprKind::Call { callee, arguments } = &mut tail.kind else {
        return "bool";
    };
    if callee.text != "assert_eq" || arguments.len() != 2 {
        return "bool";
    }
    let span = tail.span;
    let mut capture = |text: &str, value: Expr| {
        let name = Name {
            text: text.into(),
            span: value.span,
        };
        body.statements.push(Statement::Let {
            mutable: false,
            name: name.clone(),
            ty: None,
            value,
        });
        Expr {
            span: name.span,
            kind: ExprKind::Name(name),
        }
    };
    let actual = capture("$actual", arguments.remove(0));
    let expected = capture("$expected", arguments.remove(0));
    let branch = |kind| Block {
        statements: Vec::new(),
        tail: Some(Box::new(Expr { kind, span })),
        span,
    };
    tail.kind = ExprKind::If {
        condition: Box::new(Expr {
            kind: ExprKind::Binary {
                operator: BinaryOperator::Equal,
                left: Box::new(actual.clone()),
                right: Box::new(expected.clone()),
            },
            span,
        }),
        then_branch: branch(ExprKind::String(String::new())),
        else_branch: Some(branch(ExprKind::InterpolatedString(vec![
            InterpolatedPart::Literal("expected ".into()),
            InterpolatedPart::Expr(expected),
            InterpolatedPart::Literal(", got ".into()),
            InterpolatedPart::Expr(actual),
        ]))),
    };
    "str"
}

fn scenario(body: &Block) -> Option<String> {
    if !body.statements.is_empty() {
        return None;
    }
    let tail = body.tail.as_ref()?;
    let ExprKind::Call { callee, arguments } = &tail.kind else {
        return None;
    };
    let [
        Expr {
            kind: ExprKind::Name(actor),
            ..
        },
    ] = arguments.as_slice()
    else {
        return None;
    };
    if callee.text != "run_actor" {
        return None;
    }
    Some(actor.text.clone())
}

fn install_mock(analysis: &mut crate::Analysis, mock: &str) -> Result<(), String> {
    if !analysis.actor_tables.iter().any(|table| {
        table
            .capabilities
            .keys()
            .any(|(_, asynchronous)| *asynchronous)
    }) {
        return Ok(());
    }
    let actors = &analysis.parsed.program.actors;
    let valid = actors.iter().enumerate().any(|(index, actor)| {
        actor.name.text == mock
            && actor.parameters.is_empty()
            && analysis.sources.actors[index] == wings_source::SourceId(0)
            && actor
                .handlers
                .iter()
                .zip(&analysis.actor_tables[index].handlers)
                .any(|(handler, signature)| {
                    handler.name.text == "request"
                        && signature.is_pub
                        && signature.kind == HandlerKind::Request
                        && matches!(
                            signature.parameters.as_slice(),
                            [(_, Type::String), (_, Type::Bytes)]
                        )
                        && signature.reply == Some(Type::Bytes)
                })
    });
    if !valid {
        return Err(format!(
            "--mock-host requires a local parameterless actor '{mock}' with pub on request(name: str, payload: bytes) -> bytes"
        ));
    }
    for (actor, table) in actors.iter().zip(&mut analysis.actor_tables) {
        if table
            .capabilities
            .keys()
            .any(|(_, asynchronous)| *asynchronous)
        {
            if actor.name.text == mock {
                return Err(format!(
                    "--mock-host actor '{mock}' cannot issue async host calls"
                ));
            }
            table
                .capabilities
                .retain(|(_, asynchronous), _| !asynchronous);
            table.native.clear();
            table.targets.insert(mock.into());
            table.mock_host = Some(mock.into());
        }
    }
    Ok(())
}

fn rewrite_test_seed_block(block: &mut Block) -> bool {
    let mut used = false;
    for stmt in &mut block.statements {
        used |= rewrite_test_seed_stmt(stmt);
    }
    if let Some(tail) = &mut block.tail {
        used |= rewrite_test_seed_expr(tail);
    }
    used
}

fn rewrite_test_seed_stmt(stmt: &mut Statement) -> bool {
    match stmt {
        Statement::Let { value, .. } | Statement::Assign { value, .. } | Statement::Expr(value) => {
            rewrite_test_seed_expr(value)
        }
        Statement::LetElse {
            value,
            guards,
            else_branch,
            ..
        } => {
            let mut used = rewrite_test_seed_expr(value);
            for (_, g) in guards {
                used |= rewrite_test_seed_expr(g);
            }
            used |= rewrite_test_seed_block(else_branch);
            used
        }
        Statement::MapAssign { key, value, .. } => {
            rewrite_test_seed_expr(key) | rewrite_test_seed_expr(value)
        }
        Statement::While {
            condition, body, ..
        } => rewrite_test_seed_expr(condition) | rewrite_test_seed_block(body),
        Statement::ForRange {
            start, end, body, ..
        } => {
            rewrite_test_seed_expr(start)
                | rewrite_test_seed_expr(end)
                | rewrite_test_seed_block(body)
        }
        Statement::ForList { list, body, .. } => {
            rewrite_test_seed_expr(list) | rewrite_test_seed_block(body)
        }
        Statement::ForMap { map, body, .. } => {
            rewrite_test_seed_expr(map) | rewrite_test_seed_block(body)
        }
    }
}

fn rewrite_test_seed_expr(expr: &mut Expr) -> bool {
    let span = expr.span;
    match &mut expr.kind {
        ExprKind::Call { callee, arguments }
            if callee.text == "test_seed" && arguments.is_empty() =>
        {
            expr.kind = ExprKind::Name(Name {
                text: "__wings_test_seed".into(),
                span,
            });
            true
        }
        ExprKind::Call { arguments, .. }
        | ExprKind::Spawn { arguments, .. }
        | ExprKind::StaticCall { arguments, .. } => arguments
            .iter_mut()
            .fold(false, |acc, arg| acc | rewrite_test_seed_expr(arg)),
        ExprKind::NamedStaticCall { fields, .. } => fields
            .iter_mut()
            .fold(false, |acc, (_, arg)| acc | rewrite_test_seed_expr(arg)),
        ExprKind::MethodCall {
            receiver,
            arguments,
            ..
        } => {
            let mut used = rewrite_test_seed_expr(receiver);
            for arg in arguments {
                used |= rewrite_test_seed_expr(arg);
            }
            used
        }
        ExprKind::InterpolatedString(parts) => {
            parts.iter_mut().fold(false, |acc, part| match part {
                InterpolatedPart::Literal(_) => acc,
                InterpolatedPart::Expr(inner) => acc | rewrite_test_seed_expr(inner),
            })
        }
        ExprKind::List { elements, tail } => {
            let mut used = elements
                .iter_mut()
                .fold(false, |acc, elem| acc | rewrite_test_seed_expr(elem));
            if let Some(tail) = tail {
                used |= rewrite_test_seed_expr(tail);
            }
            used
        }
        ExprKind::ListComprehension {
            list,
            conditions,
            body,
            ..
        } => {
            let mut used = rewrite_test_seed_expr(list);
            for (_, cond) in conditions {
                used |= rewrite_test_seed_expr(cond);
            }
            used |= rewrite_test_seed_expr(body);
            used
        }
        ExprKind::Map(entries) => entries.iter_mut().fold(false, |acc, (k, v)| {
            acc | rewrite_test_seed_expr(k) | rewrite_test_seed_expr(v)
        }),
        ExprKind::StructInit { base, fields, .. } => {
            let mut used = base.as_mut().is_some_and(|b| rewrite_test_seed_expr(b));
            for (_, value) in fields {
                used |= rewrite_test_seed_expr(value);
            }
            used
        }
        ExprKind::Field { value, .. }
        | ExprKind::Argument { value, .. }
        | ExprKind::Propagate(value)
        | ExprKind::Negate(value)
        | ExprKind::Not(value) => rewrite_test_seed_expr(value),
        ExprKind::Slice {
            receiver,
            start,
            end,
        } => {
            let mut used = rewrite_test_seed_expr(receiver);
            if let Some(s) = start {
                used |= rewrite_test_seed_expr(s);
            }
            if let Some(e) = end {
                used |= rewrite_test_seed_expr(e);
            }
            used
        }
        ExprKind::Send {
            target, arguments, ..
        } => {
            let mut used = rewrite_test_seed_expr(target);
            for arg in arguments {
                used |= rewrite_test_seed_expr(arg);
            }
            used
        }
        ExprKind::SendAfter {
            target,
            delay,
            arguments,
            ..
        } => {
            let mut used = rewrite_test_seed_expr(target) | rewrite_test_seed_expr(delay);
            for arg in arguments {
                used |= rewrite_test_seed_expr(arg);
            }
            used
        }
        ExprKind::Monitor { target, .. } => rewrite_test_seed_expr(target),
        ExprKind::Ask {
            target,
            arguments,
            timeout,
            then_args,
            ..
        } => {
            let mut used = rewrite_test_seed_expr(target) | rewrite_test_seed_expr(timeout);
            for arg in arguments.iter_mut().chain(then_args.iter_mut()) {
                used |= rewrite_test_seed_expr(arg);
            }
            used
        }
        ExprKind::HostcallAsync {
            capability,
            payload,
            timeout,
            then_args,
            ..
        } => {
            let mut used = rewrite_test_seed_expr(capability)
                | rewrite_test_seed_expr(payload)
                | rewrite_test_seed_expr(timeout);
            for arg in then_args {
                used |= rewrite_test_seed_expr(arg);
            }
            used
        }
        ExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            let mut used = rewrite_test_seed_expr(condition) | rewrite_test_seed_block(then_branch);
            if let Some(branch) = else_branch {
                used |= rewrite_test_seed_block(branch);
            }
            used
        }
        ExprKind::IfLet {
            value,
            guards,
            then_branch,
            else_branch,
            ..
        } => {
            let mut used = rewrite_test_seed_expr(value);
            for (_, g) in guards {
                used |= rewrite_test_seed_expr(g);
            }
            used |= rewrite_test_seed_block(then_branch);
            if let Some(branch) = else_branch {
                used |= rewrite_test_seed_block(branch);
            }
            used
        }
        ExprKind::Match { scrutinee, arms } => {
            let mut used = rewrite_test_seed_expr(scrutinee);
            for arm in arms {
                if let Some(g) = &mut arm.guard {
                    used |= rewrite_test_seed_expr(g);
                }
                used |= rewrite_test_seed_block(&mut arm.body);
            }
            used
        }
        ExprKind::Closure { body, .. } => rewrite_test_seed_expr(body),
        ExprKind::Return(Some(value)) => rewrite_test_seed_expr(value),
        ExprKind::Binary { left, right, .. } => {
            rewrite_test_seed_expr(left) | rewrite_test_seed_expr(right)
        }
        _ => false,
    }
}
