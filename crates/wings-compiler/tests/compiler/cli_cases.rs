use super::*;

#[test]
fn cli_help_succeeds_without_reading_source() {
    for option in ["--help", "-h"] {
        let output = cli(&[OsStr::new(option)]);
        assert_exit(&output, 0);
        assert!(String::from_utf8_lossy(&output.stdout).contains("Usage: wings"));
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn cli_rejects_invalid_argument_shapes_with_exit_code_two() {
    for arguments in [
        &[][..],
        &[OsStr::new("check"), OsStr::new("--unknown")],
        &[OsStr::new("check"), OsStr::new("a"), OsStr::new("b")],
        &[OsStr::new("build"), OsStr::new("-o")],
        &[
            OsStr::new("build"),
            OsStr::new("a"),
            OsStr::new("--out"),
            OsStr::new("b"),
        ],
        &[OsStr::new("--help"), OsStr::new("extra")],
    ] {
        let output = cli(arguments);
        assert_exit(&output, 2);
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Usage: wings"));
    }
}

#[test]
fn cli_check_accepts_valid_source_and_reports_diagnostics_with_exit_code_one() {
    let directory = Directory::new();
    let valid = directory.source(SOURCE);
    let output = cli(&[OsStr::new("check"), valid.as_os_str()]);
    assert_exit(&output, 0);
    assert!(String::from_utf8_lossy(&output.stdout).contains("check passed"));
    assert!(output.stderr.is_empty());

    let invalid = directory.source("actor P { state count: int = false }");
    let output = cli(&[OsStr::new("check"), invalid.as_os_str()]);
    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("error[T005]"));
}

#[test]
fn cli_reports_missing_and_non_utf8_files_with_exit_code_two() {
    let directory = Directory::new();
    let missing = directory.0.join("missing.wings");
    let output = cli(&[OsStr::new("check"), missing.as_os_str()]);
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty());

    let invalid_utf8 = directory.0.join("invalid.wings");
    fs::write(&invalid_utf8, [0xff]).unwrap();
    assert_exit(&cli(&[OsStr::new("check"), invalid_utf8.as_os_str()]), 2);
}

#[cfg(unix)]
#[test]
fn cli_accepts_non_utf8_argv_without_panicking() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let path = OsString::from_vec(b"missing-\xff.wings".to_vec());
    let output = cli(&[OsStr::new("check"), &path]);
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("missing-"));
}

#[test]
fn cli_rejects_sources_above_the_frontend_size_limit() {
    let directory = Directory::new();
    let source = directory.source(&" ".repeat(1024 * 1024 + 1));
    let output = cli(&[OsStr::new("check"), source.as_os_str()]);
    assert_exit(&output, 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("1 MiB frontend limit"));
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]
#[test]
fn cli_build_emits_a_complete_artifact_and_refuses_to_replace_it() {
    let directory = Directory::new();
    let source = directory.source(SOURCE);
    let artifact = directory.artifact();
    let arguments = [
        OsStr::new("build"),
        source.as_os_str(),
        OsStr::new("-o"),
        artifact.as_os_str(),
    ];
    let output = cli(&arguments);
    assert_exit(&output, 0);
    assert!(String::from_utf8_lossy(&output.stdout).contains("native module built"));
    let manifest = fs::read(artifact.join("manifest.json")).unwrap();
    assert!(!manifest.is_empty());
    assert!(artifact.join("program.o").is_file());
    let output = cli(&arguments);
    assert_exit(&output, 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("create new artifact directory"));
    assert_eq!(fs::read(artifact.join("manifest.json")).unwrap(), manifest);
}

#[test]
fn cli_build_reports_lowering_errors_without_creating_output() {
    let directory = Directory::new();
    let source = directory.source("actor A { state count = 0 } actor B { state count = 0 }");
    let artifact = directory.artifact();
    let output = cli(&[
        OsStr::new("build"),
        source.as_os_str(),
        OsStr::new("-o"),
        artifact.as_os_str(),
    ]);
    assert_exit(&output, 1);
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("build failed: single-actor build requires exactly one actor")
    );
    assert!(!artifact.exists());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]
#[test]
fn cli_build_does_not_invoke_external_cc_linker() {
    let directory = Directory::new();
    let source = directory.source(SOURCE);
    let artifact = directory.artifact();
    let output = Command::new(env!("CARGO_BIN_EXE_wings"))
        .args([
            OsStr::new("build"),
            source.as_os_str(),
            OsStr::new("-o"),
            artifact.as_os_str(),
        ])
        .env("CC", directory.0.join("missing-linker"))
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(artifact.join("manifest.json").is_file());
    assert!(artifact.join("program.o").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]
#[test]
fn cli_reuses_cached_artifacts_for_unchanged_sources() {
    let directory = Directory::new();
    let source = directory.source(SOURCE);
    let cache = directory.0.join("cache");
    let build = |action: &str, output: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_wings"))
            .args([
                OsStr::new(action),
                source.as_os_str(),
                OsStr::new("-o"),
                output.as_os_str(),
            ])
            .env("WINGS_CACHE_DIR", &cache)
            .output()
            .unwrap()
    };
    let first = directory.0.join("first");
    let second = directory.0.join("second");
    assert_exit(&build("build", &first), 0);
    assert_exit(&build("build", &second), 0);
    assert_eq!(
        fs::read(first.join("manifest.json")).unwrap(),
        fs::read(second.join("manifest.json")).unwrap()
    );
    assert_eq!(
        fs::read(first.join("program.o")).unwrap(),
        fs::read(second.join("program.o")).unwrap()
    );
    assert!(fs::read_dir(cache.join("builds")).unwrap().next().is_some());
    // A changed source misses the cache and produces fresh object code.
    fs::write(
        &source,
        "actor Counter { state count = 0; on inc(by: int) -> int { count += by; count + 1 } }",
    )
    .unwrap();
    let third = directory.0.join("third");
    assert_exit(&build("build", &third), 0);
    assert_ne!(
        fs::read(first.join("program.o")).unwrap(),
        fs::read(third.join("program.o")).unwrap()
    );
}

#[test]
fn cli_check_deny_warnings_fails_only_on_warnings_with_same_diagnostics() {
    let directory = Directory::new();
    let warning_source =
        "actor P {\n  on ping -> int {\n    Result::<int, str>::Ok(1)\n    0\n  }\n}\n";
    let source = directory.source(warning_source);
    let normal = cli(&[OsStr::new("check"), source.as_os_str()]);
    assert_exit(&normal, 0);
    assert!(String::from_utf8_lossy(&normal.stdout).contains("check passed"));
    let warning = String::from_utf8_lossy(&normal.stderr).into_owned();
    assert!(warning.contains("warning[W002]"), "{warning}");
    assert!(warning.contains(":3:5:"), "{warning}");

    let strict = cli(&[
        OsStr::new("check"),
        source.as_os_str(),
        OsStr::new("--deny-warnings"),
    ]);
    assert_exit(&strict, 1);
    assert!(strict.stdout.is_empty());
    let strict_stderr = String::from_utf8_lossy(&strict.stderr);
    assert!(strict_stderr.starts_with(&warning), "{strict_stderr}");
    assert!(strict_stderr.contains("warnings treated as errors"));

    let clean = directory.source(SOURCE);
    for arguments in [
        vec![OsStr::new("check"), clean.as_os_str()],
        vec![
            OsStr::new("check"),
            clean.as_os_str(),
            OsStr::new("--deny-warnings"),
        ],
    ] {
        let output = cli(&arguments);
        assert_exit(&output, 0);
        assert!(String::from_utf8_lossy(&output.stdout).contains("check passed"));
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn cli_explain_documents_warning_rules() {
    for code in ["W001", "W002"] {
        let output = cli(&[OsStr::new("explain"), OsStr::new(code)]);
        assert_exit(&output, 0);
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.starts_with(code), "{text}");
        for section in ["Trigger:", "Example:", "Fix:"] {
            assert!(text.contains(section), "{text}");
        }
        assert!(output.stderr.is_empty());
    }
    let unknown = cli(&[OsStr::new("explain"), OsStr::new("W999")]);
    assert_exit(&unknown, 1);
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("supported: W001, W002"));
    assert_exit(&cli(&[OsStr::new("explain")]), 2);
}
