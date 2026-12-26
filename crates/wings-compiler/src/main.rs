mod api_contract;
mod cache;
mod explain;
mod fetch;
mod format;
mod package;
mod test_affected;
mod test_replay;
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
       wings check [input] [--frozen] [--deny-warnings] [--capabilities] [--effects]
       wings explain <code>
       wings test [input] [--frozen] [--affected] [--filter <name>] [--mock-host <actor>] [--reject-host <capability>] [--seed <n>] [--replay <file>]
       wings fmt [input] [--check]
       wings api [input] [--frozen] [--format json]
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
        let archive = PathBuf::from(path);
        if !archive.is_file() {
            return Err(format!(
                "missing runtime archive at WINGS_RUNTIME_LIB={}; point it at the matching libwings_runtime.a",
                archive.display()
            ));
        }
        return Ok(archive);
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
    Err(format!(
        "missing libwings_runtime.a in {} or {}; run `sh scripts/install_toolchain.sh <new-bin-directory>` from the matching source tree or set WINGS_RUNTIME_LIB",
        directory.display(),
        directory.join("examples").display()
    ))
}

fn matching_runtime() -> Result<PathBuf, String> {
    let path = env::current_exe()
        .map_err(|error| error.to_string())?
        .with_file_name("wings-runtime");
    let expected = concat!("wings-runtime ", env!("CARGO_PKG_VERSION"));
    let error = |detail: &str| {
        format!(
            "expected {expected} at {} ({detail}); install the compiler and runtime from the same build in one directory",
            path.display()
        )
    };
    let output = Command::new(&path)
        .arg("--version")
        .output()
        .map_err(|cause| error(&cause.to_string()))?;
    let actual = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() || actual.trim() != expected {
        return Err(error(if actual.trim().is_empty() {
            "version unavailable"
        } else {
            actual.trim()
        }));
    }
    Ok(path)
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
            for operation in wings_sema::operations::OPERATIONS {
                println!("- `{operation}`");
            }
            println!("- `{}`", wings_sema::operations::DEFER_REPLY);
            for entry in wings_sema::stdlib::BUILTINS {
                println!("- `{entry}`: {}", entry.summary);
            }
        }
        "api" => {
            let mut path = None;
            let mut frozen = false;
            let mut json_format = false;
            let mut arguments = args.iter();
            while let Some(argument) = arguments.next() {
                match argument.to_str() {
                    Some("--frozen") if !frozen => frozen = true,
                    Some("--format") if !json_format => {
                        match arguments.next().and_then(|v| v.to_str()) {
                            Some("json") => json_format = true,
                            _ => return Err(USAGE.into()),
                        }
                    }
                    _ if path.is_none() => path = Some(input(std::slice::from_ref(argument))?),
                    _ => return Err(USAGE.into()),
                }
            }
            let path = path.unwrap_or(Path::new("."));
            if json_format {
                let result = wings_sema::module::analyze_input(path, frozen);
                let Some(analysis) = result.analysis.as_ref().filter(|_| result.is_ok()) else {
                    return Err(wings_compiler::render_module_diagnostics(&result));
                };
                let contract = api_contract::derive_contract(analysis, &result.entry)?;
                let pretty = serde_json::to_string_pretty(&contract)
                    .map_err(|e| format!("encode contract JSON: {e}"))?;
                println!("{pretty}");
                return Ok(ExitCode::SUCCESS);
            }
            let (result, signatures) = wings_sema::module::public_api(path)?;
            let Some(analysis) = result.analysis.as_ref().filter(|_| result.is_ok()) else {
                return Err(wings_compiler::render_module_diagnostics(&result));
            };
            println!("# Public API: {}\n", result.entry.display());
            for signature in signatures {
                println!("- `{signature}`");
            }
            print_capabilities(analysis, path);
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
        "test" => {
            let mut path = None;
            let mut frozen = false;
            let mut affected = false;
            let mut filter = None;
            let mut mock_host = None;
            let mut reject_host = None;
            let mut seed = None;
            let mut replay = None;
            let mut arguments = args.iter();
            while let Some(argument) = arguments.next() {
                match argument.to_str() {
                    Some("--frozen") if !frozen => frozen = true,
                    Some("--affected") if !affected => affected = true,
                    Some("--reject-host") if reject_host.is_none() => {
                        reject_host = Some(
                            arguments
                                .next()
                                .and_then(|value| value.to_str())
                                .filter(|name| wings_sema::project::valid_capability(name))
                                .ok_or(USAGE)?,
                        );
                    }
                    Some("--mock-host") if mock_host.is_none() => {
                        mock_host = Some(
                            arguments
                                .next()
                                .and_then(|value| value.to_str())
                                .filter(|name| wings_syntax::is_valid_identifier(name))
                                .ok_or(USAGE)?,
                        );
                    }
                    Some("--filter") if filter.is_none() => {
                        filter = Some(
                            arguments
                                .next()
                                .and_then(|value| value.to_str())
                                .filter(|name| !name.is_empty())
                                .ok_or(USAGE)?,
                        );
                    }
                    Some("--seed") if seed.is_none() => {
                        seed = Some(
                            arguments
                                .next()
                                .and_then(|value| value.to_str())
                                .and_then(|value| value.parse::<i64>().ok())
                                .ok_or(USAGE)?,
                        );
                    }
                    Some("--replay") if replay.is_none() => {
                        replay = Some(
                            arguments
                                .next()
                                .filter(|value| !value.is_empty())
                                .map(Path::new)
                                .ok_or(USAGE)?,
                        );
                    }
                    _ if path.is_none() => path = Some(input(std::slice::from_ref(argument))?),
                    _ => return Err(USAGE.into()),
                }
            }
            if let Some(replay_path) = replay {
                if path.is_some()
                    || frozen
                    || affected
                    || filter.is_some()
                    || mock_host.is_some()
                    || reject_host.is_some()
                    || seed.is_some()
                {
                    return Err(USAGE.into());
                }
                return test_runner::replay(replay_path);
            }
            return test_runner::run(
                path.unwrap_or(Path::new(".")),
                test_runner::TestRunOptions {
                    frozen,
                    filter,
                    mock_host,
                    reject_host,
                    seed: seed.unwrap_or(1),
                    affected,
                },
            );
        }
        "fmt" => {
            let (paths, enabled) = match args {
                [option, paths @ ..] | [paths @ .., option] if option == "--check" => (paths, true),
                _ => (args, false),
            };
            format::file(input(paths)?, enabled)?;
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
            let mut effects = false;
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
                    Some("--effects") if action == "check" && !effects => {
                        effects = true;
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
                    effects,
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
    effects: bool,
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
                print_capabilities(analysis, path);
            }
            if flags.effects {
                print_effects(analysis, path);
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
    let runtime = matching_runtime()?;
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

fn print_capabilities(analysis: &wings_sema::Analysis, path: &Path) {
    let mut printed = false;
    for (index, (actor, table)) in analysis
        .parsed
        .program
        .actors
        .iter()
        .zip(&analysis.actor_tables)
        .enumerate()
    {
        if let Some(root_sources) = &analysis.root_sources {
            let Some(source) = analysis.sources.actors.get(index) else {
                continue;
            };
            if !root_sources.contains(source) {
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

fn print_effects(analysis: &wings_sema::Analysis, path: &Path) {
    let summaries = wings_sema::summarize_analysis(analysis, false);
    let mut printed = false;
    for summary in summaries {
        if let Some(root_sources) = &analysis.root_sources
            && !root_sources.contains(&summary.source)
        {
            continue;
        }
        printed = true;
        let mode = if summary.has_unknown() {
            "unknown"
        } else if summary.is_read_only() {
            "read-only"
        } else {
            "effectful"
        };
        let mut eff_parts = Vec::new();
        for site in &summary.effects {
            let file = analysis
                .source_files
                .get(&site.source)
                .map(String::as_str)
                .unwrap_or("<source>");
            let line = analysis
                .line_number(site.source, site.span.start)
                .unwrap_or(0);
            let chain = if site.chain.is_empty() {
                String::new()
            } else {
                format!(" via {}", site.chain.join("->"))
            };
            eff_parts.push(format!("{}@{file}:{line}{chain}", site.kind.label()));
        }
        let mut err_parts = Vec::new();
        for site in &summary.error_paths {
            let line = analysis
                .line_number(site.source, site.span.start)
                .unwrap_or(0);
            err_parts.push(format!("{}@L{line}", site.kind.label()));
        }
        let eff_text = if eff_parts.is_empty() {
            "none".to_owned()
        } else {
            eff_parts.join(", ")
        };
        let err_text = if err_parts.is_empty() {
            "none".to_owned()
        } else {
            err_parts.join(", ")
        };
        println!(
            "{}.{} [{mode}] effects: {eff_text} | errors: {err_text}",
            summary.actor, summary.handler
        );
    }
    if !printed {
        println!("{}: no actor handlers", path.display());
    }
}
