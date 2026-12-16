use std::fs;
use std::io::{self, Write};
use std::path::Path;

use wings_sema::project::{Dependency, MANIFEST, Manifest, PackageKind, Project, normalize_path};

pub fn init(directory: &Path, template: &str) -> Result<(), String> {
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
        "api" => (
            PackageKind::App,
            include_bytes!("../templates/api/main.wings").as_slice(),
            include_bytes!("../templates/api/README.md").as_slice(),
        ),
        _ => {
            return Err(format!(
                "unknown template '{template}'; choose app, lib or api"
            ));
        }
    };
    let root = normalize_path(&std::path::absolute(directory).map_err(|err| err.to_string())?);
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("expected a UTF-8 project name")?;
    let manifest = Manifest::new(name.to_owned(), kind);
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
    let mut manifest = Manifest::read(file)?;
    if manifest.dependencies.contains_key(alias) {
        return Err(format!("dependency '@{alias}' already exists"));
    }
    manifest.dependencies.insert(
        alias.into(),
        Dependency {
            path: path.to_owned(),
        },
    );
    let bytes = manifest.encode()?;
    Project::from_manifest(file, manifest)?;
    let temporary = format!(".wings.json-{}", std::process::id());
    let mut output = fs::File::create_new(&temporary).map_err(|err| err.to_string())?;
    if let Err(error) = output
        .write_all(&bytes)
        .and_then(|()| fs::rename(&temporary, file))
    {
        let _ = fs::remove_file(temporary);
        return Err(format!("update {MANIFEST}: {error}"));
    }
    println!("Added @{alias} from {}", path.display());
    Ok(())
}
