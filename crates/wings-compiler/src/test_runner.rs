use std::io::{Read, Seek, Write};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use wings_source::{SourceFile, SourceId};

fn run_case(runtime: &Path, bundle: &Path, message: &str) -> Result<(), String> {
    let mut output = tempfile::tempfile().map_err(|error| error.to_string())?;
    let mut child = Command::new(runtime)
        .args(["serve", "--trusted"])
        .arg(bundle)
        .args([
            "--workers",
            "1",
            "--heap-records",
            "1024",
            "--max-steps",
            "5000000",
            "--virtual-time",
            "1",
        ])
        .stdin(Stdio::piped())
        .stdout(output.try_clone().map_err(|error| error.to_string())?)
        .spawn()
        .map_err(|error| format!("launch wings-runtime: {error}"))?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let request = serde_json::json!({"message": message, "args": []});
    let result = (|| {
        let mut stdin = child.stdin.take().ok_or("missing test input")?;
        writeln!(stdin, "{request}").map_err(|error| error.to_string())?;
        drop(stdin);
        while child
            .try_wait()
            .map_err(|error| error.to_string())?
            .is_none()
        {
            if Instant::now() >= deadline {
                return Err("test exceeded 15 seconds".to_owned());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    })();
    if let Err(error) = result {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    let status = child.wait().map_err(|error| error.to_string())?;
    if !status.success() {
        return Err(format!("runtime exited with {status}"));
    }
    output.rewind().map_err(|error| error.to_string())?;
    let response: serde_json::Value =
        serde_json::from_reader(output.take(512 << 10)).map_err(|error| error.to_string())?;
    if let Some(detail) = response
        .pointer("/reply/string")
        .and_then(serde_json::Value::as_str)
    {
        return if detail.is_empty() {
            Ok(())
        } else {
            Err(detail.to_owned())
        };
    }
    match response["reply"].as_bool() {
        Some(true) => Ok(()),
        Some(false) => Err("expected true, got false".to_owned()),
        None => Err(response["error"]
            .as_str()
            .unwrap_or("invalid test response")
            .to_owned()),
    }
}

pub(super) fn run(
    path: &Path,
    frozen: bool,
    filter: Option<&str>,
    mock_host: Option<&str>,
    reject_host: Option<&str>,
) -> Result<ExitCode, String> {
    let inputs = wings_sema::project::Project::local_inputs(path, frozen)?;
    let mut total = 0;
    let mut failed = 0;
    let mut runtime = None;
    for (index, (source_path, text)) in inputs.into_iter().enumerate() {
        if index != 0 {
            let (parsed, _) = wings_syntax::parse_module(&text);
            if parsed.program.tests.is_empty() && parsed.diagnostics.is_empty() {
                continue;
            }
        }
        let (mut result, cases) =
            wings_sema::module::analyze_tests(&source_path, frozen, mock_host, reject_host)?;
        let Some(mut analysis) = result.analysis.take().filter(|_| !result.has_errors()) else {
            return Err(wings_compiler::render_module_diagnostics(&result));
        };
        let mut selected = cases
            .iter()
            .enumerate()
            .filter(|(_, case)| filter.is_none_or(|name| case.name.text == name))
            .peekable();
        if selected.peek().is_none() {
            continue;
        }
        if runtime.is_none() {
            runtime = Some(crate::matching_runtime()?);
        }
        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let file = SourceFile::new(SourceId(0), result.sources[&result.entry].as_str());
        for (index, case) in selected {
            total += 1;
            let target = case.target();
            let message = if case.scenario.is_some() {
                "run".to_owned()
            } else {
                format!("case_{index}")
            };
            let bundle = root.path().join(target);
            if !bundle.exists() {
                analysis.target = Some(wings_sema::project::Target::App(target.into()));
                analysis.rpc = Some(if case.scenario.is_some() {
                    vec!["run".into()]
                } else {
                    cases
                        .iter()
                        .enumerate()
                        .filter(|(_, item)| item.scenario.is_none())
                        .map(|(id, _)| format!("case_{id}"))
                        .collect()
                });
                crate::cache::build(
                    &result,
                    &analysis,
                    "build-app",
                    &bundle,
                    None,
                    None,
                    frozen || mock_host.is_some() || reject_host.is_some(),
                )?;
            }
            match run_case(
                runtime.as_deref().ok_or("missing runtime")?,
                &bundle,
                &message,
            ) {
                Ok(()) => println!("ok: {} ({})", case.name.text, result.entry.display()),
                Err(error) => {
                    failed += 1;
                    let location = file.position(case.name.span.start).unwrap_or_default();
                    eprintln!(
                        "{}:{}:{}: test {:?} failed: {error}",
                        result.entry.display(),
                        location.line + 1,
                        location.character + 1,
                        case.name.text
                    );
                }
            }
        }
    }
    if total == 0 {
        let selection = filter.map_or(String::new(), |name| format!(" matching {name:?}"));
        return Err(format!("{}: no tests found{selection}", path.display()));
    }
    println!("{} passed; {failed} failed", total - failed);
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
