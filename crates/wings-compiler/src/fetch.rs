use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use rustix::fs::{CWD, RenameFlags, renameat_with};
use wings_sema::project::{Dependency, MANIFEST, Manifest, PackageCapabilities, Project, archive};

use crate::{USAGE, input, package};

type Archives = BTreeMap<String, Arc<[u8]>>;

#[cfg(test)]
mod tests;

pub fn command(args: &[OsString]) -> Result<(), String> {
    let (paths, vendor, change) = match args {
        [paths @ .., flag, alias, url] if flag == "--add" || flag == "--update" => (
            paths,
            false,
            Some((
                flag == "--update",
                alias.to_str().ok_or(USAGE)?,
                url.to_str().ok_or(USAGE)?,
            )),
        ),
        [paths @ .., flag] if flag == "--vendor" => (paths, true, None),
        _ => (args, false, None),
    };
    fetch(input(paths)?, vendor, change, download)
}

fn fetch(
    root: &Path,
    vendor: bool,
    change: Option<(bool, &str, &str)>,
    mut get: impl FnMut(&str) -> Result<Vec<u8>, String>,
) -> Result<(), String> {
    let path = root.join(MANIFEST);
    let (mut manifest, original) = Manifest::snapshot(&path)?;
    let mut archives = Archives::new();
    let mut pending = BTreeSet::new();
    let mut previous: Option<Result<Project, String>> = None;
    if let Some((update, alias, url)) = change {
        if manifest.dependencies.contains_key(alias) != update {
            return Err(format!(
                "@{alias} {}",
                if update {
                    "does not exist"
                } else {
                    "already exists"
                }
            ));
        }
        previous = Some(Project::from_manifest(&path, manifest.clone()));
        let endpoint = archive::endpoint(url)?;
        let old = manifest.dependencies.insert(
            alias.into(),
            Dependency::Remote {
                url: url.into(),
                hash: archive::hash(&[]),
            },
        );
        manifest.encode()?;
        let data = get(&endpoint)?;
        let hash = archive::hash(&data);
        if archive::cached(root, &hash, false)?.is_none() {
            pending.insert(hash.clone());
        }
        archives.insert(hash.clone(), Arc::from(data));
        println!("@{alias}: {old:?} -> {url} {hash}");
        manifest.dependencies.insert(
            alias.into(),
            Dependency::Remote {
                url: url.into(),
                hash,
            },
        );
    }
    let encoded = manifest.encode()?;
    let project = Project::resolve_with(&path, manifest, vendor, &mut |url, hash| {
        let Some(url) = url else {
            let bytes = archive::cached(root, hash, true)?
                .ok_or_else(|| format!("missing vendored archive {hash}"))?;
            let bytes: Arc<[u8]> = bytes.into();
            archives.insert(hash.to_owned(), bytes.clone());
            return Ok(bytes);
        };
        if let Some(bytes) = archives.get(hash) {
            return Ok(bytes.clone());
        }
        let data = match archive::cached(root, hash, false)? {
            Some(data) => data,
            None => {
                pending.insert(hash.to_owned());
                get(&archive::endpoint(url)?)?
            }
        };
        let bytes: Arc<[u8]> = data.into();
        archives.insert(hash.to_owned(), bytes.clone());
        Ok(bytes)
    })?;
    for hash in pending {
        publish(&archive::cache()?, &hash, &archives[&hash])?;
    }
    if vendor {
        vendor_all(root, &archives, &original)?;
    } else if change.is_some() {
        let previous_project = match &previous {
            Some(Ok(project)) => Some(project),
            Some(Err(err)) => {
                println!("Previous graph could not be loaded: {err}; showing all resolved inputs");
                None
            }
            None => {
                println!("Previous graph unavailable; showing all resolved inputs");
                None
            }
        };
        let old_hashes: BTreeSet<_> = previous_project.iter().flat_map(|p| p.hashes()).collect();
        let new_hashes: BTreeSet<_> = project.hashes().collect();
        for hash in new_hashes.difference(&old_hashes) {
            println!("+ {hash}");
        }
        for hash in old_hashes.difference(&new_hashes) {
            println!("- {hash}");
        }
        let current = project.package_capabilities()?;
        let old = match &previous {
            Some(Ok(project)) => match project.package_capabilities() {
                Ok(caps) => Ok(caps),
                Err(err) => Err(format!("Previous capabilities could not be scanned: {err}")),
            },
            Some(Err(err)) => Err(format!("Previous graph could not be loaded: {err}")),
            None => Err("Previous version unavailable".to_string()),
        };
        for line in capability_report(old.as_deref().map_err(String::as_str), &current) {
            println!("{line}");
        }
        package::replace(root, &original, &encoded)?;
    }
    println!(
        "{} {} verified archives",
        if vendor { "Vendored" } else { "Resolved" },
        archives.len()
    );
    Ok(())
}

fn download(endpoint: &str) -> Result<Vec<u8>, String> {
    let mut child = Command::new("curl")
        .args([
            "--disable",
            "--silent",
            "--fail",
            "--proto",
            "=https",
            "--max-time",
            "45",
            "--max-filesize",
            &archive::MAX_COMPRESSED.to_string(),
            "--write-out",
            "%{response_code}",
            endpoint,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|err| format!("start curl: {err}"))?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .unwrap()
        .take(archive::MAX_COMPRESSED as u64 + 4)
        .read_to_end(&mut bytes);
    let status = child.wait().map_err(|err| err.to_string())?;
    read.map_err(|err| err.to_string())?;
    if bytes.len() > archive::MAX_COMPRESSED + 3 || status.code() == Some(63) {
        return Err(format!("{endpoint}: archive exceeds 8 MiB"));
    }
    if !status.success() || !bytes.ends_with(b"200") {
        return Err(format!(
            "{endpoint}: download failed ({status}); redirects are not accepted"
        ));
    }
    bytes.truncate(bytes.len() - 3);
    Ok(bytes)
}

fn publish(directory: &Path, hash: &str, bytes: &[u8]) -> Result<(), String> {
    let path = directory.join(format!("{}.tar.gz", archive::digest(hash)?));
    fs::create_dir_all(directory).map_err(|err| err.to_string())?;
    let mut file = tempfile::NamedTempFile::new_in(directory).map_err(|err| err.to_string())?;
    file.write_all(bytes)
        .and_then(|()| file.as_file().sync_all())
        .map_err(|err| err.to_string())?;
    match file.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
            archive::read(directory, hash)?.ok_or("concurrent archive disappeared")?;
            Ok(())
        }
        Err(err) => Err(err.to_string()),
    }
}

fn vendor_all(root: &Path, archives: &Archives, original: &[u8]) -> Result<(), String> {
    let vendor = root.join("vendor");
    let target = vendor.join("sha256");
    if vendor.is_symlink() || target.is_symlink() {
        return Err("refusing symlink in vendor path".into());
    }
    fs::create_dir_all(&vendor).map_err(|err| err.to_string())?;
    let staging = tempfile::tempdir_in(&vendor).map_err(|err| err.to_string())?;
    for (hash, data) in archives {
        publish(staging.path(), hash, data)?;
        archive::read(staging.path(), hash)?.ok_or("missing staged archive")?;
    }
    let _lock = package::lock(root, original)?;
    if !target.try_exists().map_err(|err| err.to_string())? {
        return fs::rename(staging.path(), target).map_err(|err| err.to_string());
    }
    for item in fs::read_dir(&target).map_err(|err| err.to_string())? {
        let item = item.map_err(|err| err.to_string())?;
        let name = item.file_name();
        let hash = name
            .to_str()
            .and_then(|name| name.strip_suffix(".tar.gz"))
            .ok_or("unmanaged file in vendor/sha256")?;
        if !item.file_type().map_err(|err| err.to_string())?.is_file()
            || archive::digest(&format!("sha256:{hash}")).is_err()
        {
            return Err("unmanaged file in vendor/sha256".into());
        }
    }
    renameat_with(CWD, staging.path(), CWD, target, RenameFlags::EXCHANGE)
        .map_err(|err| err.to_string())
}

fn mode(asynchronous: bool) -> &'static str {
    if asynchronous { "async" } else { "sync" }
}

fn by_label(packages: &[PackageCapabilities]) -> BTreeMap<&str, BTreeSet<(&str, bool)>> {
    packages
        .iter()
        .map(|package| {
            (
                package.label.as_str(),
                package
                    .capabilities
                    .iter()
                    .map(|(name, asynchronous)| (name.as_str(), *asynchronous))
                    .collect(),
            )
        })
        .collect()
}

fn capability_report(
    previous: Result<&[PackageCapabilities], &str>,
    current: &[PackageCapabilities],
) -> Vec<String> {
    let mut lines = Vec::new();
    let previous = match previous {
        Ok(previous) => previous,
        Err(reason) => {
            lines.push(format!(
                "{reason}; cannot compare capabilities; current requirements:"
            ));
            let current = by_label(current);
            if current.values().all(BTreeSet::is_empty) {
                lines.push("  none".to_string());
            }
            for (label, capabilities) in &current {
                for (name, asynchronous) in capabilities {
                    lines.push(format!(
                        "  requires {} {name} from {label}",
                        mode(*asynchronous)
                    ));
                }
            }
            return lines;
        }
    };
    let previous = by_label(previous);
    let current = by_label(current);
    let labels: BTreeSet<&str> = previous.keys().chain(current.keys()).copied().collect();
    for label in labels {
        let old = previous.get(label).cloned().unwrap_or_default();
        let new = current.get(label).cloned().unwrap_or_default();
        for (name, asynchronous) in new.difference(&old) {
            lines.push(format!(
                "+ requires {} {name} from {label}",
                mode(*asynchronous)
            ));
        }
        for (name, asynchronous) in old.difference(&new) {
            lines.push(format!(
                "- requires {} {name} from {label}",
                mode(*asynchronous)
            ));
        }
    }
    lines
}
