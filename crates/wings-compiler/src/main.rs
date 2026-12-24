mod cache;
mod explain;
mod fetch;
mod format;
mod package;
mod test_runner;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const USAGE: &str = "Usage: wings init [directory] [--lib | --template app|lib|<local-directory>]
       wings add <alias> <relative-library-directory>
       wings fetch [directory] [--add <alias> <url> | --update <alias> <url> | --vendor]
       wings check [input] [--frozen] [--deny-warnings] [--capabilities]
       wings explain <code>
       wings test [input] [--frozen]
       wings fmt [input] [--check]
       wings api
       wings run [input] [--frozen] [-- <serve-options>...]
       wings build [input] [--frozen] [-o <new-directory>]
       wings build-app [input] [--frozen] [--explain] [-o <new-directory>]
       wings build-exe [input] [--frozen] [--explain] [--listen http|tcp] [-o <new-file>]
       wings --version

Input defaults to . and accepts a source file, wings.json or project directory.
Build targets: single actor (target/actor), application bundle (target/app),
standalone executable (target/service, requires cc and libwings_runtime.a).
Run compiles trusted source and serves it with the adjacent wings-runtime.";

fn runtime_archive() -> Result<PathBuf, String> {
    if let Some(path) = env::var_os("WINGS_RUNTIME_LIB") {
        return Ok(path.into());
    }
    let compiler = env::current_exe().map_err(|error| error.to_string())?;
    let directory = compiler
        .parent()
        .ok_or("cannot locate compiler directory")?;
    for name in ["libwings_runtime.a", "examples/libwings_runtime.a"] {
        let path = directory.join(name);
        if path.is_file() {
            return Ok(path);
        }
    }
    Err("missing libwings_runtime.a; build with `cargo build -p wings-runtime --example wings_runtime` or set WINGS_RUNTIME_LIB".into())
}

fn main() -> ExitCode {
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    match dispatch(&arguments) {
        Ok(status) => status,
        Err(message) => {
            eprintln!("{message}");
            if message == USAGE {
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

fn input(arguments: &[OsString]) -> Result<&Path, String> {
    match arguments {
        [] => Ok(Path::new(".")),
        [path] if !path.is_empty() && !path.as_encoded_bytes().starts_with(b"-") => {
            Ok(Path::new(path))
        }
        _ => Err(USAGE.into()),
    }
}

fn dispatch(arguments: &[OsString]) -> Result<ExitCode, String> {
    let (command, args) = arguments.split_first().ok_or(USAGE)?;
    let action = command.to_str().ok_or(USAGE)?;
    match action {
        "--help" | "-h" if args.is_empty() => println!("{USAGE}"),
        "--version" | "-V" if args.is_empty() => println!("wings {}", env!("CARGO_PKG_VERSION")),
        "api" if args.is_empty() => {
            println!("# Wings standard library\n");
            for entry in wings_sema::stdlib::BUILTINS {
                println!("- `{entry}`: {}", entry.summary);
            }
        }
        "explain" => {
            let [code] = args else {
                return Err(USAGE.into());
            };
            let code = code.to_str().ok_or(USAGE)?;
            match explain::rule(code) {
                Some(text) => print!("{text}"),
                None => {
                    return Err(format!(
                        "unknown diagnostic code '{code}'; supported: {}",
                        explain::CODES
                    ));
                }
            }
        }
        "test" | "fmt" => {
            let flag = if action == "test" {
                "--frozen"
            } else {
                "--check"
            };
            let (paths, enabled) = match args {
                [option, paths @ ..] | [paths @ .., option] if option == flag => (paths, true),
                _ => (args, false),
            };
            let path = input(paths)?;
            if action == "test" {
                return test_runner::run(path, enabled);
            }
            format::file(path, enabled)?;
        }
        "init" => {
            let (paths, template) = match args {
                [paths @ .., flag] if flag == "--lib" => (paths, "lib"),
                [flag, paths @ ..] if flag == "--lib" => (paths, "lib"),
                [paths @ .., flag, name] if flag == "--template" => {
                    (paths, name.to_str().ok_or(USAGE)?)
                }
                [flag, name, paths @ ..] if flag == "--template" => {
                    (paths, name.to_str().ok_or(USAGE)?)
                }
                _ => (args, "app"),
            };
            package::init(input(paths)?, template)?;
        }
        "add" => {
            let [alias, path] = args else {
                return Err(USAGE.into());
            };
            package::add(alias.to_str().ok_or(USAGE)?, Path::new(path))?;
        }
        "fetch" => fetch::command(args)?,
        "check" | "run" | "build" | "build-app" | "build-exe" => {
            let mut frozen = false;
            let mut deny_warnings = false;
            let mut capabilities = false;
            let mut explain = false;
            let mut listener = None;
            let mut output = None;
            let mut path = None;
            let mut args = args.iter();
            while let Some(arg) = args.next() {
                match arg.to_str() {
                    Some("--frozen") if !frozen => frozen = true,
                    Some("--deny-warnings") if action == "check" && !deny_warnings => {
                        deny_warnings = true;
                    }
                    Some("--capabilities") if action == "check" && !capabilities => {
                        capabilities = true;
                    }
                    Some("--explain")
                        if matches!(action, "build-app" | "build-exe") && !explain =>
                    {
                        explain = true;
                    }
                    Some("--listen") if action == "build-exe" && listener.is_none() => {
                        listener = Some(match args.next().and_then(|value| value.to_str()) {
                            Some("http") => wings_compiler::Listener::Http,
                            Some("tcp") => wings_compiler::Listener::Tcp,
                            _ => return Err(USAGE.into()),
                        });
                    }
                    Some("--") if action == "run" => break,
                    Some("-o") if action.starts_with("build") && output.is_none() => {
                        output = Some(Path::new(
                            args.next().filter(|value| !value.is_empty()).ok_or(USAGE)?,
                        ));
                    }
                    _ if path.is_none() => path = Some(input(std::slice::from_ref(arg))?),
                    _ => return Err(USAGE.into()),
                }
            }
            return compile(
                action,
                path.unwrap_or(Path::new(".")),
                output,
                args.as_slice(),
                CompileOptions {
                    frozen,
                    listener,
                    deny_warnings,
                    capabilities,
                    explain,
                },
            );
        }
        _ => return Err(USAGE.into()),
    }
    Ok(ExitCode::SUCCESS)
}

struct CompileOptions {
    frozen: bool,
    listener: Option<wings_compiler::Listener>,
    deny_warnings: bool,
    capabilities: bool,
    explain: bool,
}

fn compile(
    action: &str,
    path: &Path,
    output: Option<&Path>,
    options: &[OsString],
    flags: CompileOptions,
) -> Result<ExitCode, String> {
    let result = wings_sema::module::analyze_input(path, flags.frozen);
    if !result.sources.contains_key(&result.entry) {
        if let Some(diag) = result.diagnostics.first() {
            eprintln!("{}: {}", path.display(), diag.diagnostic.message);
        } else {
            eprintln!("{}: failed to read source", path.display());
        }
        return Ok(ExitCode::from(2));
    }
    if let Some(analysis) = result.analysis.as_ref().filter(|_| result.is_ok()) {
        if !result.diagnostics.is_empty() {
            eprint!("{}", wings_compiler::render_module_diagnostics(&result));
        }
        if action == "check" {
            if flags.deny_warnings
                && result
                    .diagnostics
                    .iter()
                    .any(|entry| entry.diagnostic.is_warning())
            {
                eprintln!(
                    "{}: check failed: warnings treated as errors",
                    path.display()
                );
                return Ok(ExitCode::FAILURE);
            }
            println!("{}: check passed", path.display());
            if flags.capabilities {
                print_capabilities(analysis, package_root(path).as_deref(), path);
            }
            return Ok(ExitCode::SUCCESS);
        }
        if action == "run" {
            return run(&result, analysis, options, flags.frozen);
        }
        for (actor, name, asynchronous) in wings_compiler::requirements(analysis) {
            let mode = if asynchronous { "async" } else { "sync" };
            eprintln!("{actor} requires {mode} {name}");
        }
        let output = match output {
            Some(path) => path,
            None => {
                fs::create_dir_all("target").map_err(|err| format!("create target: {err}"))?;
                Path::new(match action {
                    "build" => "target/actor",
                    "build-app" => "target/app",
                    "build-exe" => "target/service",
                    _ => unreachable!(),
                })
            }
        };
        let runtime = if action == "build-exe" {
            match runtime_archive() {
                Ok(path) => Some(path),
                Err(error) => {
                    return Err(format!("{}: {action} failed: {error}", path.display()));
                }
            }
        } else {
            None
        };
        let kind = match action {
            "build" => "native module",
            "build-app" => "multi-actor bundle",
            "build-exe" => "standalone executable",
            _ => unreachable!(),
        };
        let explanation = if flags.explain {
            Some(wings_compiler::explain_build(
                analysis,
                action,
                flags.listener,
            )?)
        } else {
            None
        };
        let built = cache::build(
            &result,
            analysis,
            action,
            output,
            flags.listener,
            runtime.as_deref(),
            flags.frozen,
        )
        .map(|()| kind);
        let kind = built.map_err(|err| format!("{}: {action} failed: {err}", path.display()))?;
        println!("{}: {kind} built", output.display());
        if let Some(explanation) = explanation {
            print!("{explanation}");
        }
        Ok(ExitCode::SUCCESS)
    } else {
        eprint!("{}", wings_compiler::render_module_diagnostics(&result));
        Ok(ExitCode::FAILURE)
    }
}

fn run(
    result: &wings_sema::module::ModuleAnalysis,
    analysis: &wings_sema::Analysis,
    options: &[OsString],
    frozen: bool,
) -> Result<ExitCode, String> {
    let runtime = env::current_exe()
        .map_err(|err| err.to_string())?
        .with_file_name("wings-runtime");
    if !runtime.is_file() {
        return Err(format!(
            "wings run requires the matching runtime at {}",
            runtime.display()
        ));
    }
    let root = env::temp_dir().join(format!("wings-run-{}", std::process::id()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .map_err(|err| format!("create {}: {err}", root.display()))?;
    let bundle = root.join("app");
    let status =
        cache::build(result, analysis, "build-app", &bundle, None, None, frozen).and_then(|()| {
            Command::new(runtime)
                .args(["serve", "--trusted"])
                .arg(&bundle)
                .args(options)
                .status()
                .map_err(|err| format!("launch wings-runtime: {err}"))
        });
    let _ = fs::remove_dir_all(root);
    Ok(ExitCode::from(status?.code().unwrap_or(1) as u8))
}

fn package_root(path: &Path) -> Option<PathBuf> {
    let absolute = wings_sema::project::normalize_path(&std::path::absolute(path).ok()?);
    if absolute.is_dir() {
        return absolute
            .join(wings_sema::project::MANIFEST)
            .is_file()
            .then_some(absolute);
    }
    if absolute
        .file_name()
        .is_some_and(|name| name == wings_sema::project::MANIFEST)
    {
        return Some(absolute.parent()?.to_path_buf());
    }
    for directory in absolute.ancestors().skip(1) {
        if directory.join(wings_sema::project::MANIFEST).is_file() {
            return Some(directory.to_path_buf());
        }
    }
    None
}

fn print_capabilities(analysis: &wings_sema::Analysis, root: Option<&Path>, path: &Path) {
    let mut printed = false;
    for (index, (actor, table)) in analysis
        .parsed
        .program
        .actors
        .iter()
        .zip(&analysis.actor_tables)
        .enumerate()
    {
        if let Some(root) = root {
            let Some(owner) = analysis
                .sources
                .actors
                .get(index)
                .and_then(|source| analysis.source_files.get(source))
            else {
                continue;
            };
            if !Path::new(owner).starts_with(root) {
                continue;
            }
        }
        for (name, asynchronous) in table.capabilities.keys() {
            let mode = if *asynchronous { "async" } else { "sync" };
            println!("{} requires {mode} {name}", actor.name.text);
            printed = true;
        }
    }
    if !printed {
        println!("{}: no host capabilities", path.display());
    }
}
