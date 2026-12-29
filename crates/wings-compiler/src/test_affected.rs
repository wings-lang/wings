//! Application-level affected test selection for `wings test --affected` (P1.8).
//!
//! Builds a reverse local-import dependency graph over package inputs, collects
//! changed files (from `WINGS_AFFECTED_FILES` or git status), and selects all
//! transitively affected test files with human-readable reasons. When dependency
//! information is incomplete (e.g. manifest/deleted/unknown changes or git
//! failure), conservatively expands to run all tests.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;

use wings_project::{Project, ProjectView};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SelectionPlan {
    pub(crate) selected: BTreeMap<PathBuf, String>,
    pub(crate) omitted: Vec<PathBuf>,
    pub(crate) fallback_reason: Option<String>,
}

fn normalize_rel(base_dir: &Path, spec: &str) -> Option<PathBuf> {
    if !spec.starts_with("./") && !spec.starts_with("../") {
        return None;
    }
    let mut target = base_dir.join(spec);
    if target.extension().is_none() {
        target.set_extension("wings");
    }
    Some(wings_sema::project::normalize_path(&target))
}

fn resolve_import(project: Option<&Project>, from: &Path, spec: &str) -> Result<PathBuf, String> {
    if let Some(project) = project {
        return project
            .resolve(from, spec)
            .map(|p| wings_sema::project::normalize_path(&p));
    }
    let base_dir = from.parent().unwrap_or(Path::new("."));
    normalize_rel(base_dir, spec)
        .ok_or_else(|| format!("cannot resolve import '{spec}' without project manifest"))
}

fn detect_changed_files(
    root: &Path,
    override_list: Option<&str>,
) -> Result<(Vec<PathBuf>, bool), String> {
    if let Some(override_list) = override_list {
        let mut changed = Vec::new();
        let mut force_all = false;
        for raw in override_list
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let p = PathBuf::from(raw);
            let abs = if p.is_absolute() {
                p
            } else {
                wings_sema::project::normalize_path(&root.join(p))
            };
            if abs.extension().and_then(|e| e.to_str()) != Some("wings") || !abs.exists() {
                force_all = true;
            }
            changed.push(abs);
        }
        return Ok((changed, force_all));
    }

    let search_dir = if root.is_file() {
        root.parent().unwrap_or(Path::new("."))
    } else {
        root
    };
    let top = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(search_dir)
        .output()
        .map_err(|e| format!("git rev-parse failed: {e}"))?;
    if !top.status.success() {
        return Err("not inside a git repository".into());
    }
    let repo_root = PathBuf::from(String::from_utf8_lossy(&top.stdout).trim());
    let status = Command::new("git")
        .args(["status", "--porcelain", "-uall"])
        .current_dir(&repo_root)
        .output()
        .map_err(|e| format!("git status failed: {e}"))?;
    if !status.status.success() {
        return Err("git status returned non-zero".into());
    }
    let mut changed = Vec::new();
    let mut force_all = false;
    for line in String::from_utf8_lossy(&status.stdout).lines() {
        if line.len() < 4 {
            continue;
        }
        let code = &line[..2];
        let rest = line[3..].trim();
        let rel = rest.rsplit(" -> ").next().unwrap_or(rest);
        let abs = wings_sema::project::normalize_path(&repo_root.join(rel));
        if code.contains('D') || code.contains('R') || rel.ends_with("wings.json") {
            force_all = true;
        }
        changed.push(abs);
    }
    Ok((changed, force_all))
}

pub(crate) fn select_affected(
    root: &Path,
    inputs: &[(PathBuf, String)],
    frozen: bool,
    has_host_override: bool,
) -> SelectionPlan {
    let env_override = std::env::var("WINGS_AFFECTED_FILES").ok();
    select_affected_with_override(
        root,
        inputs,
        frozen,
        has_host_override,
        env_override.as_deref(),
    )
}

fn select_affected_with_override(
    root: &Path,
    inputs: &[(PathBuf, String)],
    frozen: bool,
    has_host_override: bool,
    affected_override: Option<&str>,
) -> SelectionPlan {
    let all_paths: Vec<PathBuf> = inputs
        .iter()
        .map(|(p, _)| wings_sema::project::normalize_path(p))
        .collect();
    let select_all = |reason: String| -> SelectionPlan {
        let mut selected = BTreeMap::new();
        for p in &all_paths {
            selected.insert(p.clone(), reason.clone());
        }
        SelectionPlan {
            selected,
            omitted: Vec::new(),
            fallback_reason: Some(reason),
        }
    };

    if has_host_override {
        return select_all("host double/rejection override (--mock-host/--reject-host)".into());
    }

    let (changed, force_all) = match detect_changed_files(root, affected_override) {
        Ok(pair) => pair,
        Err(err) => return select_all(format!("conservative full run ({err})")),
    };
    if force_all {
        return select_all(
            "conservative full run (manifest, deletion, rename, or non-source change)".into(),
        );
    }

    let project = Project::input(root, frozen).ok().map(|(_, p)| p);

    // Build reverse import graph across local inputs and any transitively
    // imported local dependency modules (`@pkg`, `@pkg/export`, relative).
    let known: BTreeSet<PathBuf> = all_paths.iter().cloned().collect();
    let mut sources: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut worklist: VecDeque<PathBuf> = VecDeque::new();
    for (path, text) in inputs {
        let norm_path = wings_sema::project::normalize_path(path);
        if sources.insert(norm_path.clone(), text.clone()).is_none() {
            worklist.push_back(norm_path);
        }
    }

    let mut reverse: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    let mut visited: BTreeSet<PathBuf> = BTreeSet::new();
    let mut incomplete_reason: Option<String> = None;
    while let Some(norm_path) = worklist.pop_front() {
        if !visited.insert(norm_path.clone()) {
            continue;
        }
        let Some(text) = sources.get(&norm_path) else {
            incomplete_reason = Some(format!(
                "unreadable dependency module '{}'",
                norm_path.display()
            ));
            break;
        };
        let (parsed, _) = wings_syntax::parse_module(text);
        if !parsed.diagnostics.is_empty() {
            incomplete_reason = Some(format!("parse error in '{}'", norm_path.display()));
            break;
        }
        for import in &parsed.program.imports {
            let dep = match resolve_import(project.as_ref(), &norm_path, &import.path) {
                Ok(dep) => dep,
                Err(err) => {
                    incomplete_reason = Some(format!("unresolved import '{}': {err}", import.path));
                    break;
                }
            };
            reverse
                .entry(dep.clone())
                .or_default()
                .push(norm_path.clone());
            if !sources.contains_key(&dep) {
                let dep_source = match project.as_ref() {
                    Some(proj) => proj.read_source(&dep),
                    None => wings_project::read_source_bounded(&dep),
                };
                match dep_source {
                    Ok(content) => {
                        sources.insert(dep.clone(), content);
                        worklist.push_back(dep);
                    }
                    Err(err) => {
                        incomplete_reason = Some(format!(
                            "cannot read imported module '{}': {err}",
                            import.path
                        ));
                        break;
                    }
                }
            }
        }
        if incomplete_reason.is_some() {
            break;
        }
    }
    if let Some(reason) = incomplete_reason {
        return select_all(format!(
            "conservative full run (incomplete local dependency graph: {reason})"
        ));
    }

    let mut selected: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    for ch in changed {
        if known.contains(&ch) {
            let label = ch
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| ch.display().to_string());
            selected.insert(ch.clone(), format!("modified directly ({label})"));
        }
        if (known.contains(&ch) || reverse.contains_key(&ch)) && seen.insert(ch.clone()) {
            queue.push_back(ch);
        }
    }
    while let Some(node) = queue.pop_front() {
        let node_label = node
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| node.display().to_string());
        if let Some(importers) = reverse.get(&node) {
            for imp in importers {
                if known.contains(imp) && !selected.contains_key(imp) {
                    selected.insert(
                        imp.clone(),
                        format!("transitively depends on modified '{node_label}'"),
                    );
                }
                if seen.insert(imp.clone()) {
                    queue.push_back(imp.clone());
                }
            }
        }
    }
    let omitted: Vec<PathBuf> = all_paths
        .into_iter()
        .filter(|p| !selected.contains_key(p))
        .collect();
    SelectionPlan {
        selected,
        omitted,
        fallback_reason: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_transitive_dependents_and_omits_unrelated_modules() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let leaf = root.join("leaf.wings");
        let mid = root.join("mid.wings");
        let app = root.join("app.wings");
        let unrelated = root.join("other.wings");
        std::fs::write(&leaf, "pub fn f() -> int => 1\n").unwrap();
        std::fs::write(&mid, "pub import \"./leaf\" { f }\n").unwrap();
        std::fs::write(&app, "import \"./mid\" { f }\ntest \"t\" { f() == 1 }\n").unwrap();
        std::fs::write(&unrelated, "test \"u\" { true }\n").unwrap();

        let inputs = vec![
            (leaf.clone(), std::fs::read_to_string(&leaf).unwrap()),
            (mid.clone(), std::fs::read_to_string(&mid).unwrap()),
            (app.clone(), std::fs::read_to_string(&app).unwrap()),
            (
                unrelated.clone(),
                std::fs::read_to_string(&unrelated).unwrap(),
            ),
        ];
        let leaf_arg = leaf.display().to_string();
        let plan = select_affected_with_override(root, &inputs, false, false, Some(&leaf_arg));

        assert!(plan.fallback_reason.is_none());
        assert!(
            plan.selected
                .contains_key(&wings_sema::project::normalize_path(&leaf))
        );
        assert!(
            plan.selected
                .contains_key(&wings_sema::project::normalize_path(&mid))
        );
        assert!(
            plan.selected
                .contains_key(&wings_sema::project::normalize_path(&app))
        );
        assert_eq!(
            plan.omitted,
            vec![wings_sema::project::normalize_path(&unrelated)]
        );
    }

    #[test]
    fn expands_conservatively_on_deleted_file_or_host_override() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let a = root.join("a.wings");
        std::fs::write(&a, "test \"a\" { true }\n").unwrap();
        let inputs = vec![(a.clone(), std::fs::read_to_string(&a).unwrap())];

        let override_plan = select_affected_with_override(root, &inputs, false, true, None);
        assert!(override_plan.fallback_reason.is_some());
        assert_eq!(override_plan.selected.len(), 1);

        let missing = root.join("deleted.wings");
        let missing_arg = missing.display().to_string();
        let del_plan =
            select_affected_with_override(root, &inputs, false, false, Some(&missing_arg));
        assert!(del_plan.fallback_reason.is_some());
        assert_eq!(del_plan.selected.len(), 1);
    }

    #[test]
    fn resolves_package_and_export_imports_and_falls_back_on_unknown_import() {
        let temp = tempfile::tempdir().unwrap();
        let dep_dir = temp.path().join("dep_lib");
        let dep_src = dep_dir.join("src");
        let app_dir = temp.path().join("app");
        let app_src = app_dir.join("src");
        std::fs::create_dir_all(&dep_src).unwrap();
        std::fs::create_dir_all(&app_src).unwrap();

        std::fs::write(
            dep_dir.join("wings.json"),
            format!(
                "{{\"name\":\"dep_lib\",\"kind\":\"lib\",\"wings\":\"{}\",\"entry\":\"src/lib.wings\",\"exports\":{{\"extra\":\"src/extra.wings\"}}}}",
                env!("CARGO_PKG_VERSION")
            ),
        )
        .unwrap();
        let dep_leaf = dep_src.join("leaf.wings");
        let dep_lib = dep_src.join("lib.wings");
        let dep_extra = dep_src.join("extra.wings");
        std::fs::write(&dep_leaf, "pub fn base() -> int => 1\n").unwrap();
        std::fs::write(&dep_lib, "pub import \"./leaf\" { base }\n").unwrap();
        std::fs::write(&dep_extra, "pub fn ext() -> int => 2\n").unwrap();

        std::fs::write(
            app_dir.join("wings.json"),
            format!(
                "{{\"name\":\"app\",\"kind\":\"lib\",\"wings\":\"{}\",\"entry\":\"src/main.wings\",\"dependencies\":{{\"dep\":{{\"path\":\"../dep_lib\"}}}}}}",
                env!("CARGO_PKG_VERSION")
            ),
        )
        .unwrap();
        let app_main = app_src.join("main.wings");
        let app_ext = app_src.join("use_ext.wings");
        let app_other = app_src.join("other.wings");
        std::fs::write(
            &app_main,
            "import \"@dep\" { base }\ntest \"a\" { base() == 1 }\n",
        )
        .unwrap();
        std::fs::write(
            &app_ext,
            "import \"@dep/extra\" { ext }\ntest \"b\" { ext() == 2 }\n",
        )
        .unwrap();
        std::fs::write(&app_other, "test \"c\" { true }\n").unwrap();

        let inputs = Project::local_inputs(&app_dir, false).unwrap();

        // 1. Transitive change in dep's leaf selects @dep importer only.
        let dep_leaf_arg = dep_leaf.display().to_string();
        let plan_leaf =
            select_affected_with_override(&app_dir, &inputs, false, false, Some(&dep_leaf_arg));
        assert!(
            plan_leaf.fallback_reason.is_none(),
            "{:?}",
            plan_leaf.fallback_reason
        );
        assert!(
            plan_leaf
                .selected
                .contains_key(&wings_sema::project::normalize_path(&app_main))
        );
        assert!(
            !plan_leaf
                .selected
                .contains_key(&wings_sema::project::normalize_path(&app_ext))
        );
        assert!(
            !plan_leaf
                .selected
                .contains_key(&wings_sema::project::normalize_path(&app_other))
        );

        // 2. Change in @dep/extra export selects only use_ext.wings.
        let dep_extra_arg = dep_extra.display().to_string();
        let plan_ext =
            select_affected_with_override(&app_dir, &inputs, false, false, Some(&dep_extra_arg));
        assert!(
            plan_ext.fallback_reason.is_none(),
            "{:?}",
            plan_ext.fallback_reason
        );
        assert!(
            plan_ext
                .selected
                .contains_key(&wings_sema::project::normalize_path(&app_ext))
        );
        assert!(
            !plan_ext
                .selected
                .contains_key(&wings_sema::project::normalize_path(&app_main))
        );
        assert!(
            !plan_ext
                .selected
                .contains_key(&wings_sema::project::normalize_path(&app_other))
        );

        // 3. Unknown import falls back conservatively with explicit reason.
        std::fs::write(
            &app_other,
            "import \"@unknown/mod\" { x }\ntest \"c\" { true }\n",
        )
        .unwrap();
        let broken_inputs = Project::local_inputs(&app_dir, false).unwrap();
        let plan_unknown = select_affected_with_override(
            &app_dir,
            &broken_inputs,
            false,
            false,
            Some(&dep_extra_arg),
        );
        let reason = plan_unknown.fallback_reason.as_deref().unwrap_or("");
        assert!(
            reason.contains("unresolved import '@unknown/mod'"),
            "got: {reason}"
        );
        assert_eq!(plan_unknown.selected.len(), broken_inputs.len());
    }
}
