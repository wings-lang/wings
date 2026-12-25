use std::path::Path;

use wings_source::{Diagnostic, Span};

use super::{ExportKind, LoaderState, ModuleDiagnostic, merge_and_analyze};
use crate::Analysis;
use crate::project::Target;

impl LoaderState<'_> {
    pub(super) fn analyze_target(&mut self, entry: &Path) -> Option<Analysis> {
        if self.diagnostics.iter().any(|d| d.diagnostic.is_error()) {
            return None;
        }
        let target = self
            .project
            .target
            .as_ref()
            .filter(|_| self.project.entry.as_deref() == Some(entry));
        if let Some(Target::App(start)) = target {
            let program = &self.modules.get(entry)?.parsed.program;
            if !program
                .actors
                .iter()
                .any(|actor| actor.name.text == *start && actor.parameters.is_empty())
            {
                self.diagnostics.push(ModuleDiagnostic {
                    path: entry.to_owned(),
                    diagnostic: Diagnostic::error(
                        "M010",
                        format!("wings.json start '{start}' must name an actor declared here without parameters"),
                        Span::default(),
                    ),
                });
                return None;
            }
        }
        let mut analysis = merge_and_analyze(
            entry,
            &self.order,
            &self.modules,
            &self.source_paths,
            &mut self.diagnostics,
        )?;
        analysis.target = self
            .project
            .target
            .as_ref()
            .map(|_| target.cloned().unwrap_or(Target::Internal));
        analysis.root_sources = self.project.owner_root(entry).map(|root| {
            self.modules
                .values()
                .filter(|module| self.project.owner_root(&module.path) == Some(root))
                .map(|module| module.source)
                .collect()
        });
        analysis.actor_exports = self.modules[entry]
            .bindings
            .iter()
            .filter(|(_, binding)| {
                binding.public
                    && matches!(
                        binding.id.kind,
                        ExportKind::Actor(_) | ExportKind::Supervisor(_)
                    )
            })
            .map(|(name, binding)| (name.clone(), binding.internal.clone()))
            .collect();
        analysis.actor_exports.sort();
        if matches!(target, Some(Target::App(_))) {
            analysis.http_route.clone_from(&self.project.http_route);
            analysis.rpc.clone_from(&self.project.rpc);
        }
        Some(analysis)
    }
}
