use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "Usage: wings-compile check <input>\n       wings-compile build <input> -o <new-directory>\n       wings-compile build-app <input> -o <new-directory>\n       wings-compile build-exe <input> -o <new-file>";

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
    Err("missing libwings_runtime.a; build with `cargo build -p wings-vm --example wings_runtime` or set WINGS_RUNTIME_LIB".into())
}

fn main() -> ExitCode {
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    if arguments.len() == 1 && (arguments[0] == "--help" || arguments[0] == "-h") {
        println!(
            "{USAGE}\n\nInput: file.wings, wings.json or a project directory.\ncheck only analyzes source; build emits a single-actor scalar AOT artifact; build-app emits a multi-actor application bundle; build-exe links a standalone host executable using cc and libwings_runtime.a."
        );
        return ExitCode::SUCCESS;
    }
    let action = match arguments.first().and_then(|value| value.to_str()) {
        Some("check") if arguments.len() == 2 => "check",
        Some(action @ ("build" | "build-app" | "build-exe"))
            if arguments.len() == 4 && arguments[2] == "-o" =>
        {
            action
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let path = Path::new(&arguments[1]);
    let result = wings_compile::check_file(path);
    if !result.sources.contains_key(&result.entry) {
        if let Some(diag) = result.diagnostics.first() {
            eprintln!("{}: {}", path.display(), diag.diagnostic.message);
        } else {
            eprintln!("{}: failed to read source", path.display());
        }
        return ExitCode::from(2);
    }
    if let Some(analysis) = result
        .analysis
        .as_ref()
        .filter(|_| result.diagnostics.is_empty())
    {
        if action == "check" {
            println!("{}: check passed", path.display());
            return ExitCode::SUCCESS;
        }
        let output = Path::new(&arguments[3]);
        let built = match action {
            "build" => wings_compile::build(analysis, output).map(|()| "scalar AOT artifact"),
            "build-app" => {
                wings_compile::build_app(analysis, output).map(|()| "multi-actor bundle")
            }
            "build-exe" => runtime_archive()
                .and_then(|runtime| wings_compile::build_exe(analysis, output, &runtime))
                .map(|()| "standalone executable"),
            _ => unreachable!(),
        };
        match built {
            Ok(kind) => println!("{}: {kind} built", output.display()),
            Err(error) => {
                eprintln!("{}: {action} failed: {error}", path.display());
                return ExitCode::FAILURE;
            }
        }
        ExitCode::SUCCESS
    } else {
        eprint!("{}", wings_compile::render_module_diagnostics(&result));
        ExitCode::FAILURE
    }
}
