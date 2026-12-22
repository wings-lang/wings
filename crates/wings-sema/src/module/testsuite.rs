use super::{ModuleAnalysis, Project, analyze_project, read_source_bounded};
use crate::project::Target;
use std::path::Path;
use wings_source::Span;
use wings_syntax::ast::*;

const SUITE: &str = "WingsTestSuite";

pub fn analyze_tests(path: &Path, frozen: bool) -> Result<(ModuleAnalysis, Vec<Name>), String> {
    let (entry, project) = Project::input(path, frozen)?;
    let mut cases = Vec::new();
    let mut result = analyze_project(
        &entry,
        &project,
        read_source_bounded,
        None,
        Some(&mut cases),
    );
    if let Some(analysis) = &mut result.analysis {
        analysis.target = Some(Target::App(SUITE.into()));
        analysis.http_route = None;
        analysis.rpc = Some(
            (0..cases.len())
                .map(|index| format!("case_{index}"))
                .collect(),
        );
        analysis.actor_exports.clear();
    }
    Ok((result, cases))
}

pub(super) fn install(program: &mut Program, names: &mut Vec<Name>) {
    if program.tests.is_empty() {
        return;
    }
    let mut handlers = Vec::new();
    for (index, case) in program.tests.drain(..).enumerate() {
        let span = case.name.span;
        names.push(Name {
            text: case.name.text,
            span: case.body.tail.as_ref().map_or(span, |tail| tail.span),
        });
        program.functions.extend(case.functions);
        handlers.push(Handler {
            is_pub: true,
            kind: HandlerKind::Request,
            name: Name {
                text: format!("case_{index}"),
                span,
            },
            parameters: Vec::new(),
            reply_type: Some(TypeExpr {
                kind: TypeKind::Named(Name {
                    text: "bool".into(),
                    span,
                }),
                span,
            }),
            span: Span::new(span.start, case.body.span.end),
            body: case.body,
        });
    }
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
        structs: Vec::new(),
        enums: Vec::new(),
        states: Vec::new(),
        handlers,
        functions: Vec::new(),
        span,
    });
}
