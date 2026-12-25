import json
import os
from pathlib import Path
import subprocess
import tempfile

from aot_support import ROOT


def run(directory, *args, env, request="", errors=()):
    result = subprocess.run(args, cwd=directory, env=env, input=request, text=True,
                            capture_output=True, timeout=60)
    if errors:
        if result.returncode == 0 or not all(str(part) in result.stderr for part in errors):
            raise AssertionError(result)
    elif result.returncode:
        raise AssertionError(result)
    return result.stdout


def exercise(directory, binaries, release=None):
    env = {"HOME": str(directory), "PATH": f"{binaries}:/usr/bin:/bin"}
    if release:
        env["WINGS_RUNTIME_LIB"] = str(release / "target/debug/examples/libwings_runtime.a")
    run(directory, "wings", "init", "demo", env=env)
    tests = release / "examples/stdlib-tests.wings" if release else "demo"
    if "passed; 0 failed" not in run(directory, "wings", "test", tests, env=env):
        raise AssertionError(f"no passing tests in {tests}")
    request = json.dumps({"message": "inc", "args": [7]}) + "\n"
    for command in [("wings", "run", "demo"), ("./service",)]:
        if command == ("./service",):
            run(directory, "wings", "build-exe", "demo", "-o", "service", env=env)
        response = run(directory, *command, env=env, request=request)
        if json.loads(response) != {"reply": 7}:
            raise AssertionError(response)
    return env


def development(directory):
    binaries = directory / "bin"
    installer = ROOT / "scripts/install_toolchain.sh"
    env = dict(os.environ, WINGS_PROFILE="debug")
    missing = directory / "missing-llvm"
    run(directory, "sh", installer, binaries, env=dict(env, LLVM_SYS_231_PREFIX=str(missing)),
        errors=(missing, "LLVM_SYS_231_PREFIX"))
    subprocess.run(["sh", installer, binaries], cwd=directory, env=env, check=True, timeout=600)
    isolated = exercise(directory, binaries)
    (binaries / "libwings_runtime.a").unlink()
    run(directory, "wings", "build-exe", "demo", "-o", "missing", env=isolated,
        errors=(binaries, "libwings_runtime.a", "WINGS_RUNTIME_LIB"))
    runtime = binaries / "wings-runtime"
    runtime.write_text("#!/bin/sh\nprintf 'wings-runtime 0.0.0\\n'\n")
    for action in ("run", "test"):
        run(directory, "wings", action, "demo", env=isolated,
            errors=(runtime, "wings-runtime 0.0.0", "same build"))
    print("Development toolchain and installation diagnostics passed")


def published(directory):
    release = directory / "wings"
    subprocess.run(["git", "clone", "--quiet", "--branch", "v0.0.6", "--single-branch",
                    "--local", ROOT, release], check=True, timeout=60)
    env = dict(os.environ, CARGO_TARGET_DIR=str(directory / "target"))
    subprocess.run(["cargo", "install", "--locked", "--version", "0.0.6", "--root", directory,
                    "wings-compiler", "wings-runtime", "wings-lsp"],
                   cwd=directory, env=env, check=True, timeout=600)
    subprocess.run(["cargo", "build", "--locked", "--target-dir", "target", "-p", "wings-runtime",
                    "--example", "wings_runtime"], cwd=release, check=True, timeout=300)
    exercise(directory, directory / "bin", release)
    print("Published 0.0.6 tools, tag examples and standalone archive passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="wings-install-") as temporary:
        development(Path(temporary).resolve())
    if os.environ.get("GITHUB_ACTIONS") == "true":
        with tempfile.TemporaryDirectory(prefix="wings-release-") as temporary:
            published(Path(temporary).resolve())
