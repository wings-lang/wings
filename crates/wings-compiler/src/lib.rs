//! Wings compiler frontend orchestration: type-checked AST lowering to
//! `wings-ir`, reachability pruning, and native module/application plans.

mod executable;
mod lower;
mod native;
mod plan;

pub use executable::{Listener, driver_for, linked_drivers};
pub use lower::{lower, lower_app};

use std::path::Path;

use wings_project::analyze_file;
use wings_sema::project::Target;
use wings_sema::{Analysis, ModuleAnalysis, Type, analyze};
use wings_source::{SourceFile, SourceId};

pub fn check(text: &str) -> Analysis {
    analyze(text)
}

pub fn check_file(path: &Path) -> ModuleAnalysis {
    analyze_file(path)
}

pub fn requirements(analysis: &Analysis) -> impl Iterator<Item = (&str, &str, bool)> {
    let live = lower::retained(analysis);
    analysis
        .parsed
        .program
        .actors
        .iter()
        .zip(&analysis.actor_tables)
        .filter(move |(actor, _)| live.contains(actor.name.text.as_str()))
        .flat_map(|(actor, table)| {
            table.capabilities.keys().map(move |(name, asynchronous)| {
                (actor.name.text.as_str(), name.as_str(), *asynchronous)
            })
        })
}

/// Builds from an already-completed [`Analysis`] so callers that ran [`check`]
/// never pay for a second lex+parse+sema pass. Dirty analyses are rejected by
/// the lowering layer instead of being silently re-checked.
pub fn build(analysis: &Analysis, directory: &Path) -> Result<(), String> {
    build_with_frame_limit(analysis, directory, wings_codegen::MAX_SCALAR_FRAME_BYTES)
}

fn app_start(analysis: &Analysis) -> Result<Option<&str>, String> {
    match &analysis.target {
        Some(Target::Lib) => {
            Err("cannot build a library as an application; use wings check".into())
        }
        Some(Target::App(start)) => Ok(Some(start)),
        Some(Target::Internal) => Err("build requires the package entry from wings.json".into()),
        None => Ok(None),
    }
}

pub fn build_app(analysis: &Analysis, directory: &Path) -> Result<(), String> {
    let options = bundle_options(analysis)?;
    let programs = lower::lower_app(analysis)?;
    let artifact = wings_codegen::compile_app(&programs, options)?;
    executable::write_artifact_dir(
        &programs,
        &artifact,
        directory,
        "create new bundle directory",
    )
}

fn bundle_options(analysis: &Analysis) -> Result<wings_codegen::BundleOptions<'_>, String> {
    let mut pid_replies = Vec::new();
    for (actor, tables) in analysis
        .parsed
        .program
        .actors
        .iter()
        .zip(&analysis.actor_tables)
    {
        for (handler, signature) in actor.handlers.iter().zip(&tables.handlers) {
            let Some(ty) = &signature.reply else { continue };
            let ty = if let Type::Optional(inner) = ty {
                inner.as_ref()
            } else {
                ty
            };
            if let Type::ActorPid(target) = ty {
                pid_replies.push((
                    actor.name.text.as_str(),
                    handler.name.text.as_str(),
                    target.as_str(),
                ));
            }
        }
    }
    Ok(wings_codegen::BundleOptions {
        http_route: analysis.http_route.as_deref(),
        rpc: analysis.rpc.as_deref(),
        start: app_start(analysis)?,
        exports: &analysis.actor_exports,
        pid_replies,
    })
}

/// Renders the reachability, capability and driver explanation for
/// `build-app --explain` or `build-exe --explain` without lowering.
pub fn explain_build(
    analysis: &Analysis,
    action: &str,
    listener: Option<Listener>,
) -> Result<String, String> {
    plan::render(analysis, action, listener)
}

pub fn build_exe(
    analysis: &Analysis,
    output: &Path,
    runtime: &Path,
    listener: Option<Listener>,
) -> Result<(), String> {
    let options = bundle_options(analysis)?;
    executable::build_exe(
        &lower::lower_app(analysis)?,
        output,
        runtime,
        options,
        listener,
    )
}

pub fn build_with_frame_limit(
    analysis: &Analysis,
    directory: &Path,
    max_frame_bytes: u32,
) -> Result<(), String> {
    app_start(analysis)?;
    let program = lower::lower(analysis)?;
    let artifact = wings_codegen::compile_single(&program, max_frame_bytes)?;
    executable::write_artifact_dir(
        std::slice::from_ref(&program),
        &artifact,
        directory,
        "create new artifact directory",
    )
}

pub fn render_diagnostics(path: &str, text: &str, analysis: &Analysis) -> String {
    let source = SourceFile::new(SourceId(0), text);
    let mut output = String::new();
    for diagnostic in &analysis.diagnostics {
        let position = source.position(diagnostic.span.start).unwrap_or_default();
        let level = if diagnostic.is_warning() {
            "warning"
        } else {
            "error"
        };
        output.push_str(&format!(
            "{}:{}:{}: {level}[{}]: {}\n",
            path,
            position.line + 1,
            position.character + 1,
            diagnostic.code,
            diagnostic.message,
        ));
        if let Some(related) = diagnostic.related_span {
            let rel_pos = source.position(related.start).unwrap_or_default();
            output.push_str(&format!(
                "{}:{}:{}: note: side effect occurs here\n",
                path,
                rel_pos.line + 1,
                rel_pos.character + 1,
            ));
        }
    }
    output
}

pub fn render_module_diagnostics(result: &ModuleAnalysis) -> String {
    let mut output = String::new();
    for entry in &result.diagnostics {
        let text = result
            .sources
            .get(&entry.path)
            .map(String::as_str)
            .unwrap_or("");
        let source = SourceFile::new(SourceId(0), text);
        let position = source
            .position(entry.diagnostic.span.start)
            .unwrap_or_default();
        let level = if entry.diagnostic.is_warning() {
            "warning"
        } else {
            "error"
        };
        output.push_str(&format!(
            "{}:{}:{}: {level}[{}]: {}\n",
            entry.path.display(),
            position.line + 1,
            position.character + 1,
            entry.diagnostic.code,
            entry.diagnostic.message,
        ));
        if let Some(related) = entry.diagnostic.related_span {
            let rel_pos = source.position(related.start).unwrap_or_default();
            output.push_str(&format!(
                "{}:{}:{}: note: side effect occurs here\n",
                entry.path.display(),
                rel_pos.line + 1,
                rel_pos.character + 1,
            ));
        }
    }
    output
}
