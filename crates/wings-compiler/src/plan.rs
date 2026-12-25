use std::collections::BTreeMap;

use wings_sema::Analysis;
use wings_sema::project::Target;

use crate::Listener;
use crate::lower::retention;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    Actor,
    Supervisor,
}

impl ItemKind {
    fn label(self) -> &'static str {
        match self {
            Self::Actor => "actor",
            Self::Supervisor => "supervisor",
        }
    }
}

fn capabilities(analysis: &Analysis) -> BTreeMap<String, Vec<(String, bool)>> {
    analysis
        .parsed
        .program
        .actors
        .iter()
        .zip(&analysis.actor_tables)
        .map(|(actor, table)| {
            (
                actor.name.text.clone(),
                table
                    .capabilities
                    .keys()
                    .map(|(name, asynchronous)| (name.clone(), *asynchronous))
                    .collect(),
            )
        })
        .collect()
}

fn format_capabilities(items: &[(String, bool)]) -> String {
    if items.is_empty() {
        return "none".to_string();
    }
    items
        .iter()
        .map(|(name, asynchronous)| {
            let mode = if *asynchronous { "async" } else { "sync" };
            format!("{mode} {name}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn kinds(analysis: &Analysis) -> BTreeMap<String, ItemKind> {
    let mut kinds = BTreeMap::new();
    for actor in &analysis.parsed.program.actors {
        kinds
            .entry(actor.name.text.clone())
            .or_insert(ItemKind::Actor);
    }
    for supervisor in &analysis.parsed.program.supervisors {
        kinds
            .entry(supervisor.name.text.clone())
            .or_insert(ItemKind::Supervisor);
    }
    kinds
}

fn format_exports(exports: &[(String, String)]) -> String {
    if exports.is_empty() {
        return "none".to_string();
    }
    exports
        .iter()
        .map(|(name, actor)| {
            if name == actor {
                name.clone()
            } else {
                format!("{name} ({actor})")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn render(
    analysis: &Analysis,
    action: &str,
    listener: Option<Listener>,
) -> Result<String, String> {
    let configured_start = match &analysis.target {
        Some(Target::App(start)) => Some(start.as_str()),
        Some(Target::Lib) => {
            return Err("cannot build a library as an application; use wings check".into());
        }
        Some(Target::Internal) => {
            return Err("build requires the package entry from wings.json".into());
        }
        None => None,
    };
    let retention = retention(analysis);
    let live_names: Vec<&str> = analysis
        .parsed
        .program
        .actors
        .iter()
        .map(|actor| actor.name.text.as_str())
        .chain(
            analysis
                .parsed
                .program
                .supervisors
                .iter()
                .map(|supervisor| supervisor.name.text.as_str()),
        )
        .filter(|name| retention.live.contains(*name))
        .collect();
    let entry = configured_start.or_else(|| wings_codegen::resolve_bundle_entry(live_names, None));
    let capabilities = capabilities(analysis);
    let kinds = kinds(analysis);
    let exports = wings_codegen::resolve_bundle_exports(&analysis.actor_exports, entry);
    let mut output = String::new();
    output.push_str(&format!("entry: {}\n", entry.unwrap_or("(none)")));
    output.push_str(&format!("exports: {}\n", format_exports(&exports)));
    if retention.all_retained {
        output.push_str(&format!("note: {}\n", retention.all_reason));
    }
    output.push_str("retained:\n");
    if retention.live.is_empty() {
        output.push_str("  none\n");
    }
    for name in &retention.live {
        let kind = kinds.get(name).copied().unwrap_or(ItemKind::Actor);
        output.push_str(&format!("  {} {name}\n", kind.label()));
        output.push_str(&format!("    reason: {}\n", retention.reason(name)));
        output.push_str(&format!(
            "    capabilities: {}\n",
            format_capabilities(capabilities.get(name).map_or(&[], Vec::as_slice))
        ));
    }
    let trimmed: Vec<_> = retention
        .declared
        .difference(&retention.live)
        .cloned()
        .collect();
    output.push_str("trimmed:\n");
    if trimmed.is_empty() {
        output.push_str("  none\n");
    }
    for name in &trimmed {
        let kind = kinds.get(name).copied().unwrap_or(ItemKind::Actor);
        output.push_str(&format!("  {} {name}\n", kind.label()));
        output.push_str("    reason: not reachable from the entry or exports\n");
        output.push_str(&format!(
            "    capabilities: {}\n",
            format_capabilities(capabilities.get(name).map_or(&[], Vec::as_slice))
        ));
    }
    output.push_str(&format!(
        "rpc: {}\n",
        match analysis.rpc.as_deref() {
            Some(names) if !names.is_empty() => names.join(", "),
            _ => "(none)".to_string(),
        }
    ));
    output.push_str(&format!(
        "http_route: {}\n",
        analysis.http_route.as_deref().unwrap_or("(none)")
    ));
    if action == "build-exe" {
        let live_capabilities = analysis
            .parsed
            .program
            .actors
            .iter()
            .zip(&analysis.actor_tables)
            .filter(|(actor, _)| retention.live.contains(&actor.name.text))
            .flat_map(|(_, table)| {
                table
                    .capabilities
                    .keys()
                    .map(|(name, asynchronous)| (name.as_str(), *asynchronous))
            });
        let drivers = wings_codegen::linked_drivers(live_capabilities, listener);
        let drivers = if drivers.is_empty() {
            "none".to_string()
        } else {
            drivers.into_iter().collect::<Vec<_>>().join(", ")
        };
        output.push_str(&format!("linked drivers: {drivers}\n"));
    }
    Ok(output)
}
