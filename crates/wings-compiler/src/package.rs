use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

use wings_sema::project::{Dependency, MANIFEST, Manifest, PackageKind, Project, normalize_path};

fn template_file(path: &Path) -> Result<String, String> {
    let read = || -> io::Result<String> {
        if !path.symlink_metadata()?.is_file() {
            return Err(io::Error::other("expected a regular template file"));
        }
        let mut text = String::new();
        fs::File::open(path)?
            .take(65537)
            .read_to_string(&mut text)?;
        if text.len() > 65536 {
            return Err(io::Error::other("template file exceeds 64 KiB"));
        }
        Ok(text)
    };
    read().map_err(|err| format!("{}: {err}", path.display()))
}

pub fn init(directory: &Path, template: &str) -> Result<(), String> {
    let local;
    let (kind, source, readme) = match template {
        "app" => (
            PackageKind::App,
            include_bytes!("../templates/app/main.wings").as_slice(),
            include_bytes!("../templates/app/README.md").as_slice(),
        ),
        "lib" => (
            PackageKind::Lib,
            include_bytes!("../templates/lib/lib.wings").as_slice(),
            include_bytes!("../templates/lib/README.md").as_slice(),
        ),
        _ => {
            let path = Path::new(template);
            if !(path.is_absolute() || template.starts_with("./") || template.starts_with("../"))
                || !path.symlink_metadata().is_ok_and(|info| info.is_dir())
            {
                return Err("expected app, lib or an explicit local template directory".into());
            }
            local = (
                template_file(&path.join("main.wings"))?,
                template_file(&path.join("README.md"))?,
            );
            (PackageKind::App, local.0.as_bytes(), local.1.as_bytes())
        }
    };
    let root = normalize_path(&std::path::absolute(directory).map_err(|err| err.to_string())?);
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("expected a UTF-8 project name")?;
    let mut manifest = Manifest::new(name.to_owned(), kind);
    if template == "app" {
        manifest.rpc = Some(vec!["inc".into(), "get".into()]);
    }
    let bytes = manifest.encode()?;
    let files = [
        (root.join(&manifest.entry), source),
        (root.join("README.md"), readme),
        (root.join(".gitignore"), b"/target/\n".as_slice()),
        (root.join(MANIFEST), bytes.as_slice()),
    ];
    let created = match fs::create_dir(&root) {
        Ok(()) => true,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            if root.is_symlink()
                || !root.is_dir()
                || fs::read_dir(&root)
                    .map_err(|err| err.to_string())?
                    .next()
                    .is_some()
            {
                return Err(format!("{} must be an empty directory", root.display()));
            }
            false
        }
        Err(err) => return Err(format!("cannot create {}: {err}", root.display())),
    };
    let src = root.join("src");
    let mut written = Vec::new();
    if let Err(error) = fs::create_dir(&src) {
        if created {
            let _ = fs::remove_dir(&root);
        }
        return Err(format!("create {}: {error}", src.display()));
    }
    let mut write = || -> io::Result<()> {
        for (path, contents) in &files {
            let mut file = fs::File::create_new(path)?;
            written.push(path);
            file.write_all(contents)?;
        }
        Ok(())
    };
    if let Err(error) = write() {
        for path in written {
            let _ = fs::remove_file(path);
        }
        let _ = fs::remove_dir(src);
        if created {
            let _ = fs::remove_dir(&root);
        }
        return Err(format!("initialize {}: {error}", root.display()));
    }
    println!("Created {template} project at {}", root.display());
    Ok(())
}

pub fn add(alias: &str, path: &Path) -> Result<(), String> {
    let file = Path::new(MANIFEST);
    let (mut manifest, original) = Manifest::snapshot(file)?;
    if manifest.dependencies.contains_key(alias) {
        return Err(format!("dependency '@{alias}' already exists"));
    }
    manifest.dependencies.insert(
        alias.into(),
        Dependency::Local {
            path: path.to_owned(),
        },
    );
    let bytes = manifest.encode()?;
    Project::from_manifest(file, manifest)?;
    replace(Path::new("."), &original, &bytes)?;
    println!("Added @{alias} from {}", path.display());
    Ok(())
}

pub fn lock(root: &Path, original: &[u8]) -> Result<fs::File, String> {
    let directory = fs::File::open(root).map_err(|err| err.to_string())?;
    rustix::fs::flock(&directory, rustix::fs::FlockOperation::LockExclusive)
        .map_err(|err| err.to_string())?;
    if Manifest::snapshot(&root.join(MANIFEST))?.1 != original {
        return Err("wings.json changed during resolution; retry".into());
    }
    Ok(directory)
}

pub fn replace(root: &Path, original: &[u8], bytes: &[u8]) -> Result<(), String> {
    let mut output = tempfile::NamedTempFile::new_in(root).map_err(|err| err.to_string())?;
    output
        .write_all(bytes)
        .and_then(|()| output.as_file().sync_all())
        .map_err(|err| err.to_string())?;
    let _lock = lock(root, original)?;
    output
        .persist(root.join(MANIFEST))
        .map_err(|err| format!("update {MANIFEST}: {err}"))?;
    Ok(())
}
