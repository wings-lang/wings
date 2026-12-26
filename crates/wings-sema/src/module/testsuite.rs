use super::testsuite_rewrite::rewrite_test_intrinsics_block;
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
    pub takes_replay_input: bool,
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
                                if handler.name.text != "run" || !handler.is_pub {
                                    return None;
                                }
                                match (signature.parameters.as_slice(), &signature.reply) {
                                    ([], Some(Type::Bool)) => Some((false, false)),
                                    ([(_, Type::Int)], Some(Type::Bool | Type::String)) => {
                                        Some((true, false))
                                    }
                                    (
                                        [(_, Type::Int), (_, Type::String)],
                                        Some(Type::Bool | Type::String),
                                    ) => Some((true, true)),
                                    _ => None,
                                }
                            })
                    });
            match matched {
                Some((takes_seed, takes_replay_input)) => {
                    case.takes_seed = takes_seed;
                    case.takes_replay_input = takes_replay_input;
                }
                None => {
                    result.diagnostics.push(super::ModuleDiagnostic {
                        path: result.entry.clone(),
                        diagnostic: wings_source::Diagnostic::error(
                            "T005",
                            format!(
                                "run_actor requires a local parameterless actor '{target}' with pub on run -> bool, pub on run(seed: int) -> bool|str, or pub on run(seed: int, replay_input: str) -> bool|str"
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
        let (takes_seed, takes_replay_input) = if is_scenario {
            (false, false)
        } else {
            rewrite_test_intrinsics_block(&mut case.body)
        };
        let reply = assertion(&mut case.body);
        let span = case.name.span;
        names.push(TestCaseInfo {
            scenario,
            takes_seed,
            takes_replay_input,
            name: Name {
                text: case.name.text,
                span: case.body.tail.as_ref().map_or(span, |tail| tail.span),
            },
        });
        if is_scenario {
            continue;
        }
        program.functions.extend(case.functions);
        let mut parameters = Vec::new();
        if takes_seed {
            parameters.push(Parameter {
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
            });
        }
        if takes_replay_input {
            parameters.push(Parameter {
                name: Name {
                    text: "__wings_test_replay_input".into(),
                    span,
                },
                ty: TypeExpr {
                    kind: TypeKind::Named(Name {
                        text: "str".into(),
                        span,
                    }),
                    span,
                },
                default: None,
            });
        }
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
