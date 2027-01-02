use std::env;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use wings_artifact::{
    ArtifactManifest, LinkedObjectPlan, MANIFEST_FILE, MAX_LIBRARY_BYTES, direct_handler_symbol,
    direct_meta_symbol, handler_symbol, initializer_symbol, inspect_object_for_linking,
    library_name,
};
use wings_codegen::{BundleOptions, CompiledArtifact};
use wings_ir::Program;

struct Staging(PathBuf);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listener {
    Http,
    Tcp,
}

/// Maps one capability requirement to the runtime driver linked for it.
pub fn driver_for(capability: &str, asynchronous: bool) -> Option<&'static str> {
    match (capability, asynchronous) {
        ("io.tcp", true) => Some("outbound"),
        ("io.tcp.listen", true) => Some("inbound"),
        ("io.store", true) => Some("store"),
        ("clock.now_ms" | "clock.monotonic_ms", false) => Some("clock"),
        ("rand.bytes", false) => Some("random"),
        ("config.get", false) => Some("config"),
        ("log.json", true) => Some("log"),
        (name, true) if name.starts_with("port.") || name.starts_with("native.") => Some("ports"),
        _ => None,
    }
}

/// Selects the drivers linked into an executable from capability requirements
/// and the optional build-time listener. Shared by code generation and
/// `--explain` so both report the same result.
pub fn linked_drivers<'a>(
    capabilities: impl IntoIterator<Item = (&'a str, bool)>,
    listener: Option<Listener>,
) -> std::collections::BTreeSet<&'static str> {
    let mut drivers = std::collections::BTreeSet::new();
    for (name, asynchronous) in capabilities {
        if let Some(driver) = driver_for(name, asynchronous) {
            drivers.insert(driver);
        }
    }
    if let Some(listener) = listener {
        drivers.insert(match listener {
            Listener::Http => "http",
            Listener::Tcp => "tcp",
        });
    }
    drivers
}

fn registrations(programs: &[Program], listener: Option<Listener>) -> String {
    linked_drivers(
        programs
            .iter()
            .flat_map(|program| &program.capabilities)
            .map(|(name, asynchronous)| (name.as_str(), *asynchronous)),
        listener,
    )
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

pub(crate) fn write_artifact_dir(
    programs: &[Program],
    artifact: &CompiledArtifact,
    directory: &Path,
    create_error: &str,
) -> Result<(), String> {
    fs::create_dir(directory).map_err(|error| format!("{create_error}: {error}"))?;
    let write_inner = (|| -> Result<(), String> {
        fs::write(directory.join(library_name()), artifact.object())
            .map_err(|error| error.to_string())?;
        fs::write(directory.join(MANIFEST_FILE), artifact.manifest())
            .map_err(|error| error.to_string())?;
        crate::native::build_port(programs, directory)?;
        Ok(())
    })();
    if write_inner.is_err() {
        let _ = fs::remove_dir_all(directory);
    }
    write_inner
}

fn generate_entries_header(plan: &LinkedObjectPlan) -> String {
    let mut out = String::new();
    for (actor_idx, actor) in plan.actors.iter().enumerate() {
        let init_sym = initializer_symbol(actor_idx);
        let _ = writeln!(
            out,
            "extern uint32_t {init_sym}(int64_t, int64_t, int64_t, int64_t, const int64_t *, void *);"
        );
        for (handler_idx, &has_direct) in actor.direct_present.iter().enumerate() {
            let h_sym = handler_symbol(actor_idx, handler_idx);
            let _ = writeln!(
                out,
                "extern uint32_t {h_sym}(int64_t, int64_t, int64_t, int64_t, const int64_t *, void *);"
            );
            if has_direct {
                let d_sym = direct_handler_symbol(actor_idx, handler_idx);
                let _ = writeln!(
                    out,
                    "extern uint32_t {d_sym}(int64_t, int64_t, int64_t, int64_t, const uint32_t *, void *);"
                );
            }
        }
        if actor.direct_meta_bytes > 0 {
            let meta_sym = direct_meta_symbol(actor_idx);
            let _ = writeln!(out, "extern const uint64_t {meta_sym}[];");
        }
    }
    for (actor_idx, actor) in plan.actors.iter().enumerate() {
        if actor.handler_count == 0 {
            continue;
        }
        let _ = writeln!(
            out,
            "static const WingsScalarEntry wings_actor_{actor_idx}_handlers[] = {{"
        );
        for handler_idx in 0..actor.handler_count {
            let h_sym = handler_symbol(actor_idx, handler_idx);
            let _ = writeln!(out, "    {h_sym},");
        }
        let _ = writeln!(out, "}};");

        let _ = writeln!(
            out,
            "static const WingsDirectEntry wings_actor_{actor_idx}_directs[] = {{"
        );
        for (handler_idx, &has_direct) in actor.direct_present.iter().enumerate() {
            if has_direct {
                let d_sym = direct_handler_symbol(actor_idx, handler_idx);
                let _ = writeln!(out, "    {d_sym},");
            } else {
                let _ = writeln!(out, "    NULL,");
            }
        }
        let _ = writeln!(out, "}};");
    }
    let _ = writeln!(
        out,
        "static const WingsLinkedActor wings_linked_actors[] = {{"
    );
    for (actor_idx, actor) in plan.actors.iter().enumerate() {
        let init_sym = initializer_symbol(actor_idx);
        let handlers_expr = if actor.handler_count == 0 {
            "NULL".to_owned()
        } else {
            format!("wings_actor_{actor_idx}_handlers")
        };
        let directs_expr = if actor.handler_count == 0 {
            "NULL".to_owned()
        } else {
            format!("wings_actor_{actor_idx}_directs")
        };
        let meta_expr = if actor.direct_meta_bytes > 0 {
            direct_meta_symbol(actor_idx)
        } else {
            "NULL".to_owned()
        };
        let _ = writeln!(
            out,
            "    {{ {init_sym}, {handlers_expr}, {}, {directs_expr}, {meta_expr}, {} }},",
            actor.handler_count, actor.direct_meta_bytes
        );
    }
    let _ = writeln!(out, "}};");
    out
}

fn keep_debug_symbols() -> bool {
    cfg!(debug_assertions)
        || env::var_os("WINGS_KEEP_SYMBOLS").is_some_and(|v| !v.is_empty() && v != "0")
}

pub(crate) fn build_exe(
    programs: &[Program],
    output: &Path,
    runtime: &Path,
    options: BundleOptions<'_>,
    listener: Option<Listener>,
) -> Result<(), String> {
    if output.symlink_metadata().is_ok() {
        return Err(format!("output already exists: {}", output.display()));
    }
    let runtime = runtime
        .canonicalize()
        .map_err(|error| format!("open runtime archive {}: {error}", runtime.display()))?;
    let artifact = wings_codegen::compile_app(programs, options)?;
    let object = artifact.object();
    let manifest = artifact.manifest();
    if object.len() as u64 > MAX_LIBRARY_BYTES {
        return Err("module object exceeds 64 MiB".into());
    }
    let bundle = ArtifactManifest::decode(manifest)?;
    let plan = inspect_object_for_linking(object, &bundle)?;
    let entries_header = generate_entries_header(&plan);
    let parent = output.parent().ok_or("missing output filename")?;
    let staging = Staging::new(parent).map_err(|error| format!("stage executable: {error}"))?;
    let directory = &staging.0;
    fs::write(directory.join(MANIFEST_FILE), manifest)
        .and_then(|_| {
            fs::write(
                directory.join("drivers.h"),
                registrations(programs, listener),
            )
        })
        .and_then(|_| fs::write(directory.join("entries.h"), entries_header))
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
        .arg(format!("-DIMAGE_BYTES={}ULL", plan.image_bytes))
        .args(["-o", "application", "main.c", "app.S", "program.o"])
        .arg(runtime);
    crate::native::link_port(programs, directory, &mut link)?;
    let keep_symbols = keep_debug_symbols();
    #[cfg(target_os = "macos")]
    link.arg("-Wl,-dead_strip");
    #[cfg(target_os = "macos")]
    if !keep_symbols {
        link.arg("-Wl,-x");
    }
    #[cfg(target_os = "linux")]
    if !keep_symbols {
        link.arg("-Wl,--strip-all");
    }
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

pub(crate) fn host_cc() -> Result<Command, String> {
    let mut cc = PathBuf::from(env::var_os("CC").unwrap_or_else(|| "cc".into()));
    if cc.is_relative() && cc.components().count() > 1 {
        cc = std::path::absolute(cc).map_err(|error| format!("resolve CC: {error}"))?;
    }
    Ok(Command::new(cc))
}
