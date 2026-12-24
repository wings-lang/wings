use std::io::Write;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use wings_source::{SourceFile, SourceId};

fn run_case(runtime: &Path, bundle: &Path, index: usize) -> Result<(), String> {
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
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| format!("launch wings-runtime: {error}"))?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let request = serde_json::json!({"message": format!("case_{index}"), "args": []});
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
    let output = child
        .wait_with_output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!("runtime exited with {}", output.status));
    }
    let response: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())?;
    match response["reply"].as_bool() {
        Some(true) => Ok(()),
        Some(false) => Err("expected true, got false".to_owned()),
        None => Err(response["error"]
            .as_str()
            .unwrap_or("invalid test response")
            .to_owned()),
    }
}

pub(super) fn run(path: &Path, frozen: bool) -> Result<ExitCode, String> {
    let (result, cases) = wings_sema::module::analyze_tests(path, frozen)?;
    let Some(analysis) = result.analysis.as_ref().filter(|_| result.is_ok()) else {
        return Err(wings_compiler::render_module_diagnostics(&result));
    };
    if cases.is_empty() {
        return Err(format!("{}: no tests found", result.entry.display()));
    }
    let runtime = std::env::current_exe()
        .map_err(|error| error.to_string())?
        .with_file_name("wings-runtime");
    if !runtime.is_file() {
        return Err(format!(
            "wings test requires the matching runtime at {}",
            runtime.display()
        ));
    }
    let root = tempfile::tempdir().map_err(|error| error.to_string())?;
    let bundle = root.path().join("tests");
    crate::cache::build(&result, analysis, "build-app", &bundle, None, None, frozen)?;
    let file = SourceFile::new(SourceId(0), result.sources[&result.entry].as_str());
    let mut failed = 0;
    for (index, case) in cases.iter().enumerate() {
        match run_case(&runtime, &bundle, index) {
            Ok(()) => println!("ok: {}", case.text),
            Err(error) => {
                failed += 1;
                let location = file.position(case.span.start).unwrap_or_default();
                eprintln!(
                    "{}:{}:{}: test {:?} failed: {error}",
                    result.entry.display(),
                    location.line + 1,
                    location.character + 1,
                    case.text
                );
            }
        }
    }
    println!("{} passed; {failed} failed", cases.len() - failed);
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
