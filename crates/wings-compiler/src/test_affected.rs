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
    has_host_override: bool,
) -> SelectionPlan {
    let env_override = std::env::var("WINGS_AFFECTED_FILES").ok();
    select_affected_with_override(root, inputs, has_host_override, env_override.as_deref())
}

fn select_affected_with_override(
    root: &Path,
    inputs: &[(PathBuf, String)],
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

    // Build reverse import graph: dependency -> Vec<importer>
    let known: BTreeSet<PathBuf> = all_paths.iter().cloned().collect();
    let mut reverse: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    let mut parse_incomplete = false;
    for (path, text) in inputs {
        let norm_path = wings_sema::project::normalize_path(path);
        let base_dir = norm_path.parent().unwrap_or(Path::new("."));
        let (parsed, _) = wings_syntax::parse_module(text);
        if !parsed.diagnostics.is_empty() {
            parse_incomplete = true;
        }
        for import in &parsed.program.imports {
            if let Some(dep) = normalize_rel(base_dir, &import.path) {
                if known.contains(&dep) {
                    reverse.entry(dep).or_default().push(norm_path.clone());
                } else {
                    parse_incomplete = true;
                }
            }
        }
    }
    if parse_incomplete {
        return select_all("conservative full run (incomplete local dependency graph)".into());
    }

    let mut selected: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    for ch in changed {
        if known.contains(&ch) {
            let label = ch
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| ch.display().to_string());
            if selected
                .insert(ch.clone(), format!("modified directly ({label})"))
                .is_none()
            {
                queue.push_back(ch);
            }
        }
    }
    while let Some(node) = queue.pop_front() {
        let node_label = node
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| node.display().to_string());
        if let Some(importers) = reverse.get(&node) {
            for imp in importers {
                if !selected.contains_key(imp) {
                    selected.insert(
                        imp.clone(),
                        format!("transitively depends on modified '{node_label}'"),
                    );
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
        let plan = select_affected_with_override(root, &inputs, false, Some(&leaf_arg));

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

        let override_plan = select_affected_with_override(root, &inputs, true, None);
        assert!(override_plan.fallback_reason.is_some());
        assert_eq!(override_plan.selected.len(), 1);

        let missing = root.join("deleted.wings");
        let missing_arg = missing.display().to_string();
        let del_plan = select_affected_with_override(root, &inputs, false, Some(&missing_arg));
        assert!(del_plan.fallback_reason.is_some());
        assert_eq!(del_plan.selected.len(), 1);
    }
}
