use std::env;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use wings_artifact::MAX_LIBRARY_BYTES;
use wings_ir::Program;

struct Staging(PathBuf);

#[derive(Clone, Copy)]
pub enum Listener {
    Http,
    Tcp,
}

fn registrations(programs: &[Program], listener: Option<Listener>) -> String {
    let mut drivers = std::collections::BTreeSet::new();
    for (name, asynchronous) in programs.iter().flat_map(|program| &program.capabilities) {
        let driver = match (name.as_str(), *asynchronous) {
            ("io.tcp", true) => "outbound",
            ("io.tcp.listen", true) => "inbound",
            ("io.journal", true) => "journal",
            ("clock.now_ms" | "clock.monotonic_ms", false) => "clock",
            ("log.json", true) => "log",
            (name, true) if name.starts_with("port.") || name.starts_with("native.") => "ports",
            _ => continue,
        };
        drivers.insert(driver);
    }
    if let Some(listener) = listener {
        drivers.insert(match listener {
            Listener::Http => "http",
            Listener::Tcp => "tcp",
        });
    }
    drivers
        .into_iter()
        .map(|name| format!("LINK({name});\n"))
        .collect()
}

impl Staging {
    fn new(parent: &Path) -> std::io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..64 {
            let index = NEXT.fetch_add(1, Ordering::Relaxed);
            let directory = parent.join(format!(".wings-link-{}-{index}", std::process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&directory) {
                Ok(()) => return Ok(Self(directory)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(std::io::Error::other("no free Wings staging directory"))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn build_exe(
    programs: &[Program],
    output: &Path,
    runtime: &Path,
    options: super::BundleOptions<'_>,
    listener: Option<Listener>,
) -> Result<(), String> {
    if output.symlink_metadata().is_ok() {
        return Err(format!("output already exists: {}", output.display()));
    }
    let runtime = runtime
        .canonicalize()
        .map_err(|error| format!("open runtime archive {}: {error}", runtime.display()))?;
    let (object, manifest) = super::compile_app(programs, options)?;
    let object = object.as_ref();
    if object.len() as u64 > MAX_LIBRARY_BYTES {
        return Err("module object exceeds 64 MiB".into());
    }
    let parent = output.parent().ok_or("missing output filename")?;
    let staging = Staging::new(parent).map_err(|error| format!("stage executable: {error}"))?;
    let directory = &staging.0;
    fs::write(directory.join("bundle.json"), &manifest)
        .and_then(|_| {
            fs::write(
                directory.join("drivers.h"),
                registrations(programs, listener),
            )
        })
        .and_then(|_| fs::write(directory.join("program.o"), object))
        .and_then(|_| fs::write(directory.join("app.S"), include_bytes!("executable/app.S")))
        .and_then(|_| {
            fs::write(
                directory.join("main.c"),
                include_bytes!("executable/main.c"),
            )
        })
        .map_err(|error| format!("write link inputs: {error}"))?;
    let mut link = host_cc()?;
    link.current_dir(directory)
        .arg(format!("-DMANIFEST_LENGTH={}", manifest.len()))
        .arg(format!("-DOBJECT_LENGTH={}", object.len()))
        .args(["-o", "application", "main.c", "app.S"])
        .arg(runtime);
    super::native::link_port(programs, directory, &mut link)?;
    #[cfg(target_os = "macos")]
    link.arg("-Wl,-dead_strip");
    #[cfg(all(target_os = "macos", not(debug_assertions)))]
    link.arg("-Wl,-x");
    #[cfg(all(target_os = "linux", not(debug_assertions)))]
    link.arg("-Wl,--strip-all");
    #[cfg(target_os = "linux")]
    link.args([
        "-Wl,--gc-sections",
        "-ldl",
        "-lpthread",
        "-lm",
        "-lrt",
        "-lutil",
    ]);
    let result = link
        .output()
        .map_err(|error| format!("run host C linker: {error}"))?;
    if !result.status.success() {
        return Err(format!(
            "host link failed ({}): {}",
            result.status,
            String::from_utf8_lossy(&result.stderr).trim()
        ));
    }
    fs::hard_link(directory.join("application"), output)
        .map_err(|error| format!("create executable {}: {error}", output.display()))
}

pub(super) fn host_cc() -> Result<Command, String> {
    let mut cc = PathBuf::from(env::var_os("CC").unwrap_or_else(|| "cc".into()));
    if cc.is_relative() && cc.components().count() > 1 {
        cc = std::path::absolute(cc).map_err(|error| format!("resolve CC: {error}"))?;
    }
    Ok(Command::new(cc))
}
