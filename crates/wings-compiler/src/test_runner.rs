use std::io::{Read, Seek, Write};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use wings_source::{SourceFile, SourceId};

use crate::{test_affected, test_replay};

const DEFAULT_TRACE_CAPACITY: &str = "4096";

fn run_case(
    runtime: &Path,
    bundle: &Path,
    message: &str,
    hash_seed: u64,
    seed: Option<i64>,
    replay_input: Option<&str>,
    trace_path: &Path,
) -> Result<(), String> {
    let mut output = tempfile::tempfile().map_err(|error| error.to_string())?;
    let trace_capacity = std::env::var("WINGS_TEST_TRACE_CAPACITY")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_TRACE_CAPACITY.to_owned());
    let hash_seed_arg = hash_seed.to_string();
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
            "--hash-seed",
            &hash_seed_arg,
            "--trace-capacity",
            &trace_capacity,
            "--trace-out",
        ])
        .arg(trace_path)
        .stdin(Stdio::piped())
        .stdout(output.try_clone().map_err(|error| error.to_string())?)
        .spawn()
        .map_err(|error| format!("launch wings-runtime: {error}"))?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut arg_values = Vec::new();
    if let Some(value) = seed {
        arg_values.push(serde_json::json!(value));
    }
    if let Some(input) = replay_input {
        arg_values.push(serde_json::json!(input));
    }
    let request = serde_json::json!({"message": message, "args": arg_values});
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
    let response: Value =
        serde_json::from_reader(output.take(512 << 10)).map_err(|error| error.to_string())?;
    if let Some(detail) = response.pointer("/reply/string").and_then(Value::as_str) {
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

pub(super) struct TestRunOptions<'a> {
    pub(super) frozen: bool,
    pub(super) filter: Option<&'a str>,
    pub(super) mock_host: Option<&'a str>,
    pub(super) reject_host: Option<&'a str>,
    pub(super) seed: i64,
    pub(super) affected: bool,
}

pub(super) fn run(path: &Path, options: TestRunOptions<'_>) -> Result<ExitCode, String> {
    let TestRunOptions {
        frozen,
        filter,
        mock_host,
        reject_host,
        seed,
        affected,
    } = options;
    let inputs = wings_project::Project::local_inputs(path, frozen)?;
    let affected_plan = affected.then(|| {
        let plan = test_affected::select_affected(
            path,
            &inputs,
            frozen,
            mock_host.is_some() || reject_host.is_some(),
        );
        if let Some(reason) = &plan.fallback_reason {
            println!("affected: {reason}");
        } else {
            for (selected_path, reason) in &plan.selected {
                println!("affected: {} ({reason})", selected_path.display());
            }
            if !plan.omitted.is_empty() {
                println!("affected: omitted {} unchanged file(s)", plan.omitted.len());
            }
        }
        plan
    });
    if let Some(plan) = &affected_plan
        && plan.selected.is_empty()
    {
        println!("0 affected tests; 0 passed; 0 failed");
        return Ok(ExitCode::SUCCESS);
    }
    let mut total = 0;
    let mut failed = 0;
    let mut runtime = None;
    for (index, (source_path, text)) in inputs.into_iter().enumerate() {
        if let Some(plan) = &affected_plan {
            let norm = wings_sema::project::normalize_path(&source_path);
            if !plan.selected.contains_key(&norm) {
                continue;
            }
        }
        if index != 0 {
            let (parsed, _) = wings_syntax::parse_module(&text);
            if parsed.program.tests.is_empty() && parsed.diagnostics.is_empty() {
                continue;
            }
        }
        let (mut result, cases) =
            wings_project::analyze_tests(&source_path, frozen, mock_host, reject_host)?;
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
            let trace_path = root.path().join(format!("trace_{index}.json"));
            let call_seed = case.takes_seed.then_some(seed);
            let call_replay = case.takes_replay_input.then_some("");
            match run_case(
                runtime.as_deref().ok_or("missing runtime")?,
                &bundle,
                &message,
                seed as u64,
                call_seed,
                call_replay,
                &trace_path,
            ) {
                Ok(()) => println!("ok: {} ({})", case.name.text, result.entry.display()),
                Err(error) => {
                    failed += 1;
                    let location = file.position(case.name.span.start).unwrap_or_default();
                    eprintln!(
                        "{}:{}:{}: test {:?} failed (seed={seed}): {error}",
                        result.entry.display(),
                        location.line + 1,
                        location.character + 1,
                        case.name.text
                    );
                    if let Ok(trace) = test_replay::read_trace_file(&trace_path) {
                        let details = test_replay::extract_failure_details(&error);
                        let record = test_replay::ReplayRecord {
                            input: result.entry.clone(),
                            case: case.name.text.clone(),
                            seed,
                            mock_host: mock_host.map(str::to_owned),
                            reject_host: reject_host.map(str::to_owned),
                            frozen,
                            error: error.clone(),
                            invariant: details.invariant,
                            shrunk_events: details.shrunk_events,
                            host_results: details.host_results,
                            trace,
                        };
                        match test_replay::save_replay(&record) {
                            Ok(saved) => {
                                eprintln!("replay saved: {}", saved.display());
                                eprintln!("re-run with: wings test --replay {}", saved.display());
                            }
                            Err(save_err) => eprintln!("warning: {save_err}"),
                        }
                    }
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

pub(super) fn replay(replay_path: &Path) -> Result<ExitCode, String> {
    let record = test_replay::load_replay(replay_path)?;
    test_replay::check_trace_complete("expected", &record.trace)?;
    let (mut result, cases) = wings_project::analyze_tests(
        &record.input,
        record.frozen,
        record.mock_host.as_deref(),
        record.reject_host.as_deref(),
    )?;
    let Some(mut analysis) = result.analysis.take().filter(|_| !result.has_errors()) else {
        return Err(wings_compiler::render_module_diagnostics(&result));
    };
    let Some((index, case)) = cases
        .iter()
        .enumerate()
        .find(|(_, c)| c.name.text == record.case)
    else {
        return Err(format!(
            "replay case {:?} not found in {}",
            record.case,
            record.input.display()
        ));
    };
    let runtime = crate::matching_runtime()?;
    let root = tempfile::tempdir().map_err(|error| error.to_string())?;
    let target = case.target();
    let message = if case.scenario.is_some() {
        "run".to_owned()
    } else {
        format!("case_{index}")
    };
    let bundle = root.path().join(target);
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
        record.frozen || record.mock_host.is_some() || record.reject_host.is_some(),
    )?;
    let trace_path = root.path().join("replay_trace.json");
    let call_seed = case.takes_seed.then_some(record.seed);
    let serialized_replay = if case.takes_replay_input {
        let payload = serde_json::json!({
            "shrunk_events": record.shrunk_events,
            "host_results": record.host_results,
            "invariant": record.invariant,
        });
        Some(serde_json::to_string(&payload).map_err(|e| format!("encode replay input: {e}"))?)
    } else {
        None
    };
    let outcome = run_case(
        &runtime,
        &bundle,
        &message,
        record.seed as u64,
        call_seed,
        serialized_replay.as_deref(),
        &trace_path,
    );
    let actual_trace = test_replay::read_trace_file(&trace_path)?;
    test_replay::check_trace_complete("replay", &actual_trace)?;
    match outcome {
        Ok(()) => {
            println!(
                "ok (fixed): {} (seed={}, replay={})",
                record.case,
                record.seed,
                replay_path.display()
            );
            Ok(ExitCode::SUCCESS)
        }
        Err(actual_error) => {
            if let Err(inv_err) =
                test_replay::verify_invariant_match(record.invariant.as_deref(), &actual_error)
            {
                return Err(format!(
                    "replay diverged for {:?} (seed={}): {inv_err}\nactual failure: {actual_error}",
                    record.case, record.seed
                ));
            }
            let used_saved_events = case.takes_replay_input && record.shrunk_events.is_some();
            if !used_saved_events
                && let Err(trace_err) =
                    test_replay::verify_trace_replay(&record.trace, &actual_trace)
            {
                return Err(format!(
                    "replay diverged for {:?} (seed={}): {trace_err}\nactual failure: {actual_error}",
                    record.case, record.seed
                ));
            }
            if let Some(inv) = &record.invariant {
                eprintln!(
                    "replay reproduced {:?} (seed={}, invariant={inv}): {actual_error}",
                    record.case, record.seed
                );
            } else {
                eprintln!(
                    "replay reproduced {:?} (seed={}): {actual_error}",
                    record.case, record.seed
                );
            }
            if !record.error.is_empty() && record.error != actual_error {
                eprintln!("note: recorded failure was: {}", record.error);
            }
            Ok(ExitCode::FAILURE)
        }
    }
}
