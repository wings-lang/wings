import argparse
from contextlib import contextmanager
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import resource
import shlex
import shutil
import signal
import subprocess
import sys
import time

import verify_workspace as workspace


ROOT = Path(__file__).resolve().parent.parent
GLOBAL_INPUTS = ("Cargo.toml", "Cargo.lock", ".cargo/", "rust-toolchain", "rust-toolchain.toml",
                 "rustfmt.toml", ".rustfmt.toml", "clippy.toml", ".clippy.toml",
                 "scripts/", ".github/", "AGENTS.md")
SMOKE_PACKAGES = {"wings-abi", "wings-ir", "wings-codegen", "wings-artifact", "wings-compiler", "wings-runtime", "wings-stdlib"}
DOC_INPUTS = ("docs/", "README.md", "README.zh-CN.md")
INSTALL_INPUTS = ("scripts/install_toolchain.sh", "scripts/verify_toolchain.py",
                  "docs/getting-started/install.md", "docs/zh/getting-started/install.md")
ROOT_CHECK_SELECTORS = (
    "crates/wings-ir/src/root_plan.rs",
    "crates/wings-ir/src/validate.rs",
    "crates/wings-ir/src/validate/",
    "crates/wings-ir/tests/validation/",
    "crates/wings-runtime/src/heap.rs",
    "crates/wings-runtime/src/heap/",
    "crates/wings-runtime/src/aot_heap.rs",
    "crates/wings-runtime/src/aot_heap/",
    "examples/request-roots.wings",
    "examples/loops.wings",
)
CONTROL_CHECK_SELECTORS = (
    "crates/wings-abi/",
    "crates/wings-codegen/src/llvm.rs",
    "crates/wings-codegen/src/llvm/",
    "crates/wings-codegen/src/emit.rs",
    "crates/wings-codegen/src/emit/",
    "crates/wings-codegen/src/direct.rs",
    "crates/wings-compiler/src/native.rs",
    "crates/wings-compiler/src/native/",
    "crates/wings-runtime/src/execution.rs",
    "crates/wings-runtime/src/execution/",
    "crates/wings-runtime/src/control_flag.rs",
    "crates/wings-runtime/src/preemption.rs",
    "examples/counter.wings",
)
SCHEDULER_ASYNC_SELECTORS = (
    "crates/wings-runtime/src/scheduler.rs",
    "crates/wings-runtime/src/scheduler/",
    "crates/wings-runtime/src/cli/driver.rs",
    "crates/wings-runtime/src/cli/drivers.rs",
    "crates/wings-runtime/src/host/async_driver.rs",
    "crates/wings-runtime/src/host/drivers.rs",
    "crates/wings-runtime/src/ingress_requests.rs",
    "crates/wings-runtime/src/ingress_requests/",
    "crates/wings-runtime/src/timer.rs",
    "crates/wings-runtime/src/timer/",
    "crates/wings-runtime/src/tests/async_io.rs",
    "examples/deferred-lifetime.wings",
    "examples/try-submit.wings",
    "examples/deferred-reply.wings",
    "examples/cancellable-handles.wings",
)


def git(root, *arguments):
    return subprocess.check_output(["git", *arguments], cwd=root)


def tracked_inputs(root):
    return sorted(set(os.fsdecode(name) for name in git(
        root, "ls-files", "--cached", "--others", "--exclude-standard", "-z"
    ).split(b"\0") if name))


def changed_files(root, base):
    changes = set()
    if base:
        ancestor = git(root, "merge-base", base, "HEAD").decode().strip()
        changes.update(git(root, "diff", "--name-only", "--no-renames", "-z", ancestor, "HEAD").split(b"\0"))
    for arguments in (("diff", "--cached"), ("diff",), ("ls-files", "--others", "--exclude-standard")):
        options = ("-z",) if arguments[0] == "ls-files" else ("--name-only", "--no-renames", "-z")
        changes.update(git(root, *arguments, *options).split(b"\0"))
    return sorted(os.fsdecode(name) for name in changes if name)


def package_graph(root):
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--locked", "--format-version=1"], cwd=root
    ))
    members = set(metadata["workspace_members"])
    packages = {package["name"]: package for package in metadata["packages"] if package["id"] in members}
    graph = {name: {dependency["name"] for dependency in package["dependencies"] if dependency["name"] in packages}
             for name, package in packages.items()}
    directories = {name: str(Path(package["manifest_path"]).parent.relative_to(root)) + "/"
                   for name, package in packages.items()}
    examples = {name: sorted(
        target["name"] for target in package["targets"] if "example" in target["kind"]
    ) for name, package in packages.items()}
    return graph, directories, examples


def example_targets(changes, directories, examples):
    """Maps changed example sources to Cargo example targets. Files at the
    package's `examples/` root are auto-discovered targets and select only
    themselves; nested files (e.g. `examples/support/*.rs` pulled in through
    `#[path]` modules) are not targets, so the owning package's full example
    set is selected instead of a stem that does not exist."""
    selected = set()
    for filename in changes:
        if not (ROOT / filename).is_file():
            continue
        for package, directory in directories.items():
            prefix = directory + "examples/"
            if not (filename.startswith(prefix) and filename.endswith(".rs")):
                continue
            rest = filename[len(prefix):]
            names = examples.get(package, [])
            if "/" not in rest:
                stem = Path(rest).stem
                if stem in names:
                    selected.add(stem)
            else:
                selected.update(names)
    return sorted(selected)


def closure(seeds, graph, reverse=False):
    selected = set(seeds)
    while True:
        added = {name for name, dependencies in graph.items() if dependencies & selected} if reverse else {
            dependency for name in selected for dependency in graph[name]
        }
        if added <= selected:
            return selected
        selected.update(added)


def is_root_note(filename):
    return ("/" not in filename and filename.lower().endswith(".md")
            and filename not in DOC_INPUTS and filename != "AGENTS.md")


def make_plan(changes, graph, directories, all_tasks=False, examples=None):
    seeds = set(graph) if all_tasks else set()
    python = site = all_tasks
    file_sizes = all_tasks
    smoke = all_tasks
    reasons = []
    documentation = False
    for filename in changes:
        owners = {name for name, directory in directories.items() if filename.startswith(directory)}
        if owners:
            seeds.update(owners)
        elif filename in {"Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml"} or filename.startswith(".cargo/"):
            seeds.update(graph)
        elif filename.startswith("examples/"):
            seeds.update({"wings-compiler", "wings-runtime"} & graph.keys())
            smoke = True
        elif filename.startswith("fuzz/"):
            fuzz_map = {
                "syntax": "wings-syntax",
                "sema": "wings-sema",
                "lsp": "wings-lsp",
                "artifact": "wings-artifact",
            }
            matched_pkg = next(
                (pkg for key, pkg in fuzz_map.items()
                 if filename == f"fuzz/fuzz_targets/{key}.rs" or filename.startswith(f"fuzz/seeds/{key}/")),
                None,
            )
            if matched_pkg:
                seeds.update({matched_pkg} & graph.keys())
            else:
                seeds.update(set(fuzz_map.values()) & graph.keys())
        elif filename.startswith(("scripts/", ".github/workflows/", ".githooks/")) or filename == "AGENTS.md":
            python = True
            if filename == "scripts/verify_file_sizes.py":
                file_sizes = True
            if filename in {"scripts/verify_smoke.py", "scripts/verify_http.py", "scripts/aot_support.py",
                            "scripts/verify_scalar_aot.py", "scripts/verify_allocation_failures.py",
                            "scripts/verify_reliability_p0.py"}:
                seeds.update({"wings-compiler", "wings-runtime"} & graph.keys())
                smoke = True
        elif filename.startswith(("docs/", "site/")) or filename in {"README.md", "README.zh-CN.md"}:
            site = True
            documentation = True
            if filename.startswith("site/src/"):
                file_sizes = True
        elif filename not in {"LICENSE", ".gitignore"} and not is_root_note(filename):
            seeds.update(graph)
            python = site = smoke = True
            reasons.append(f"unmapped path: {filename}; expanded to all incremental checks")
    root_hits = sorted(f for f in changes if matches(f, ROOT_CHECK_SELECTORS))
    control_hits = sorted(f for f in changes if matches(f, CONTROL_CHECK_SELECTORS))
    scheduler_hits = sorted(f for f in changes if matches(f, SCHEDULER_ASYNC_SELECTORS))
    check_roots = all_tasks or bool(root_hits)
    check_control = all_tasks or bool(control_hits)
    if root_hits:
        reasons.append(f"targeted aot-roots (request/loop roots) selected for: {', '.join(root_hits)}")
    if control_hits:
        reasons.append(f"targeted aot-control (managed ABI) selected for: {', '.join(control_hits)}")
    if scheduler_hits:
        seeds.update({"wings-runtime"} & graph.keys())
        smoke = True
        reasons.append(
            "targeted scheduler/async-driver coverage via wings-runtime rust-tests "
            "and aot-smoke (--check-regressions) for: "
            + ", ".join(scheduler_hits)
        )
    packages = sorted(closure(seeds, graph, reverse=True))
    smoke = smoke or check_roots or check_control or bool(SMOKE_PACKAGES & set(packages))
    sources = [directories[name] for name in sorted(closure(set(packages), graph))]
    tasks = []

    def add(name, kind, inputs, commands=(), dependencies=()):
        tasks.append({"name": name, "kind": kind, "inputs": sorted(set((*GLOBAL_INPUTS, *inputs))),
                      "commands": commands, "dependencies": list(dependencies)})

    if python or packages or documentation:
        add("python", "command", ["examples/", *DOC_INPUTS], [[sys.executable, "-m", "unittest", "discover", "-s", "scripts/tests", "-t", "scripts", "-p", "*_tests.py"]])
    if file_sizes or packages:
        add("file-sizes", "command", [*directories.values(), "site/src/", "scripts/verify_file_sizes.py"],
            [[sys.executable, "scripts/verify_file_sizes.py"]])
    if packages:
        options = [option for package in packages for option in ("-p", package)]
        add("format", "command", list(directories.values()), [["cargo", "fmt", "--all", "--", "--check"]])
        add("isolation", "isolation", list(directories.values()))
        add("lint", "command", [*sources, "examples/"],
            [["cargo", "clippy", "--all-targets", "--locked", "--no-deps", *options, "--", "-D", "warnings"]], ["format"])
        add("rust-tests", "rust-tests", [*sources, "examples/"], dependencies=["lint", "isolation"])
        examples = examples if examples is not None else {}
        targets = example_targets(changes, directories, examples)
        tasks[-1]["targets"] = ["--lib", "--bins", "--tests", *[
            option for example in targets for option in ("--example", example)
        ]]
    if smoke:
        add("aot-smoke", "command", [*directories.values(), "examples/"], [
            ["cargo", "build", "--locked", "--target-dir", "target", "-p", "wings-compiler", "-p", "wings-runtime",
             "--bins", "--example", "mvp_runtime", "--example", "wings_runtime", "--example", "build_aot_records",
             "--example", "aot_records", "--example", "allocation_failures"],
            [sys.executable, "scripts/verify_scalar_aot.py", "--check-regressions"],
            [sys.executable, "scripts/verify_smoke.py", "--target-dir", "target"],
        ], ["rust-tests"] if packages else [])
    compiler_bin = str(Path("target") / "debug" / ("wings.exe" if os.name == "nt" else "wings"))
    if check_roots:
        request_roots = "target/incremental-validation/targeted-request-roots"
        loops_artifact = "target/incremental-validation/targeted-loops"
        add("aot-roots", "command", [*directories.values(), "examples/request-roots.wings", "examples/loops.wings"], [
            [compiler_bin, "build", "examples/request-roots.wings", "-o", request_roots],
            [sys.executable, "scripts/verify_scalar_aot.py", "--check-request-roots", request_roots],
            [compiler_bin, "build", "examples/loops.wings", "-o", loops_artifact],
            [sys.executable, "scripts/verify_scalar_aot.py", "--check-loop-roots", loops_artifact],
            [sys.executable, "scripts/verify_scalar_aot.py", "--check-nested-loop-roots", loops_artifact],
        ], ["aot-smoke"])
        tasks[-1]["clean_paths"] = [request_roots, loops_artifact]
    if check_control:
        counter_artifact = "target/incremental-validation/targeted-counter"
        add("aot-control", "command", [*directories.values(), "examples/counter.wings"], [
            [compiler_bin, "build", "examples/counter.wings", "-o", counter_artifact],
            [sys.executable, "scripts/verify_scalar_aot.py", "--check-control", counter_artifact],
        ], ["aot-smoke"])
        tasks[-1]["clean_paths"] = [counter_artifact]
    if all_tasks or set(changes).intersection(INSTALL_INPUTS):
        add("toolchain", "command", [*directories.values(), *INSTALL_INPUTS],
            [[sys.executable, "scripts/verify_toolchain.py"]], ["aot-smoke"] if smoke else [])
    if site:
        add("site", "command", ["site/", *DOC_INPUTS],
            [["npm", "--prefix", "site", "ci"], ["npm", "--prefix", "site", "run", "build"]])
    return {"level": "incremental", "changed_files": changes, "packages": packages, "reasons": reasons,
            "tasks": tasks, "release_gate_run": False, "performance_acceptance_run": False}


def matches(filename, selectors):
    return any(filename.startswith(selector) if selector.endswith("/") else filename == selector for selector in selectors)


def fingerprint(root, task, context):
    checksum = hashlib.sha256(json.dumps([task, context], sort_keys=True).encode())
    for filename in tracked_inputs(root):
        if not matches(filename, task["inputs"]):
            continue
        source = root / filename
        checksum.update(os.fsencode(filename) + b"\0")
        if source.is_symlink():
            checksum.update(b"symlink\0" + os.fsencode(os.readlink(source)))
        elif source.is_file():
            checksum.update(str(source.stat().st_mode & 0o777).encode() + b"\0")
            checksum.update(source.read_bytes())
        else:
            checksum.update(b"deleted\0")
        checksum.update(b"\0")
    return checksum.hexdigest()


def source_snapshot(root):
    return fingerprint(root, {"inputs": tracked_inputs(root)}, {})


def llvm_config_path():
    prefix = os.environ.get("LLVM_SYS_231_PREFIX")
    if prefix:
        candidate = Path(prefix) / "bin/llvm-config"
        if candidate.is_file():
            return candidate
    for executable in ("llvm-config", "llvm-config-23", "llvm-config-23.1"):
        resolved = shutil.which(executable)
        if resolved:
            return Path(resolved)
    return None


def execution_context(plan):
    aot_smoke = any(task["name"] == "aot-smoke" for task in plan["tasks"])
    tools = [["rustc", "-vV"], ["cargo", "--version"]] if plan["packages"] or aot_smoke else []
    if "wings-codegen" in plan["packages"] or "wings-compiler" in plan["packages"] or aot_smoke:
        config = llvm_config_path()
        if config is None:
            raise ValueError("LLVM 23.1 is required for codegen verification; set LLVM_SYS_231_PREFIX")
        tools.extend([
            [str(config), "--version"],
            [str(config), "--prefix"],
            [str(config), "--build-mode"],
            [str(config), "--cxxflags"],
        ])
        tools.append([*shlex.split(os.environ.get("CXX", "c++")), "--version"])
    if aot_smoke:
        tools.append([os.environ.get("CC", "cc"), "--version"])
    site = any(task["name"] == "site" for task in plan["tasks"])
    if aot_smoke or site:
        tools.append(["node", "--version"])
    if site:
        tools.append(["npm", "--version"])
    configuration = []
    for folder in (ROOT, *ROOT.parents, Path.home() / ".cargo"):
        for filename in ("config", "config.toml"):
            source = folder / filename if folder.name == ".cargo" else folder / ".cargo" / filename
            if source.is_file():
                configuration.append([str(source), workspace.digest(source)])
    environment = {name: value for name, value in os.environ.items() if name not in {"_", "SHLVL", "CODEX_TOOL_CALL_ID"}}
    return {"platform": platform.platform(), "machine": platform.machine(), "python": sys.version,
            "python_executable": sys.executable, "configuration": configuration,
            "environment_sha256": hashlib.sha256(json.dumps(environment, sort_keys=True).encode()).hexdigest(),
            "tools": [subprocess.check_output(command, cwd=ROOT, text=True).strip() for command in tools]}


@contextmanager
def exclusive_run(directory):
    directory.mkdir(parents=True, exist_ok=True)
    with (directory / "lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise ValueError("another incremental verification is running; retry after it finishes") from None
        try:
            yield
        finally:
            fcntl.flock(lock, fcntl.LOCK_UN)


def run_command(command, root, log, timeout=900):
    def limits():
        resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
        resource.setrlimit(resource.RLIMIT_CPU, (timeout, timeout))

    print("+ " + " ".join(command), flush=True)
    child = subprocess.Popen(command, cwd=root, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
                             start_new_session=True, preexec_fn=limits)
    try:
        child.wait(timeout=timeout)
        if child.returncode:
            raise ValueError(f"command exited {child.returncode}: {' '.join(command)}")
    finally:
        workspace.stop_group(child)


def verify_isolation(root, log):
    for package, forbidden in (
        ("wings-stdlib", r"^(?!wings-stdlib\s)\S"),
        (
            "wings-sema",
            r"^(?:flate2|tar|sha2|semver|serde(?:_json)?|llvm-sys|wings-(?:project|codegen|ir|runtime|compiler|abi|artifact|lsp))\s",
        ),
        ("wings-lsp", r"^(?:llvm-sys|wings-(?:codegen|ir|runtime|compiler|abi|artifact)\s)"),
        ("wings-runtime", r"^(?:llvm-sys|wings-(?:codegen|ir|compiler|source|syntax|sema|project|lsp)\s)"),
    ):
        output = subprocess.check_output(["cargo", "tree", "-p", package, "--locked", "--prefix", "none"], cwd=root, text=True)
        log.write(output)
        if re.search(forbidden, output, re.MULTILINE):
            raise ValueError(f"dependency isolation violated: {package}")
    output = subprocess.check_output(["cargo", "tree", "-p", "wings-runtime", "--locked", "-e", "features"], cwd=root, text=True)
    log.write(output)
    if re.search(r'corosensei feature "(?:default|unwind|asm-unwind)"', output):
        raise ValueError("corosensei must not enable unwinding")


def execute_task(root, task, packages, output, jobs=None):
    if task["kind"] == "rust-tests":
        if not workspace.run("debug", output / "harnesses", packages, task["targets"], jobs=jobs):
            raise ValueError(f"Rust tests failed; see {output / 'harnesses/report.json'}")
        return
    with (output / "command.log").open("w") as log:
        if task["kind"] == "isolation":
            verify_isolation(root, log)
        else:
            for relative in task.get("clean_paths", ()):
                target = root / relative
                if target.is_symlink() or target.is_file():
                    target.unlink()
                elif target.exists():
                    shutil.rmtree(target)
            for command in task["commands"]:
                run_command(command, root, log)


def run_plan(root, plan, directory, use_cache=True, jobs=None):
    with exclusive_run(directory):
        output = directory / "runs" / str(time.time_ns())
        output.mkdir(parents=True)
        report = {**plan, "status": "failed", "results": []}
        cache = directory / "cache"
        cache.mkdir(exist_ok=True)
        try:
            context = execution_context(plan)
            snapshot = source_snapshot(root)
            keys = {task["name"]: fingerprint(root, {**task, "packages": plan["packages"]}, context) for task in plan["tasks"]}
            for task in plan["tasks"]:
                name = task["name"]
                key = keys[name]
                evidence = cache / f"{key}.json"
                result = {"task": name, "fingerprint": key, "status": "failed"}
                report["results"].append(result)
                completed = {entry["task"] for entry in report["results"] if entry["status"] in {"passed", "cached"}}
                if not set(task["dependencies"]) <= completed:
                    raise ValueError(f"task dependencies were not satisfied: {name}")
                cached = None
                if use_cache and evidence.is_file():
                    try:
                        cached = json.loads(evidence.read_text())
                    except (OSError, ValueError):
                        pass
                if isinstance(cached, dict) and cached.get("fingerprint") == key and cached.get("status") == "passed":
                    result["status"] = "cached"
                    print(f"CACHED {name}", flush=True)
                    continue
                destination = output / name
                destination.mkdir()
                print(f"RUN {name}", flush=True)
                started = time.monotonic()
                try:
                    if jobs is None:
                        execute_task(root, task, plan["packages"], destination)
                    else:
                        execute_task(root, task, plan["packages"], destination, jobs)
                except BaseException:
                    evidence.unlink(missing_ok=True)
                    raise
                result["elapsed_seconds"] = time.monotonic() - started
                if fingerprint(root, {**task, "packages": plan["packages"]}, context) != key:
                    result["status"] = "inconclusive"
                    report["status"] = "inconclusive"
                    raise ValueError("inputs changed during verification; rerun before relying on the result")
                result["status"] = "passed"
                if use_cache:
                    temporary = evidence.with_suffix(".tmp")
                    temporary.write_text(json.dumps(result, indent=2) + "\n")
                    temporary.replace(evidence)
            if source_snapshot(root) != snapshot or any(
                fingerprint(root, {**task, "packages": plan["packages"]}, context) != keys[task["name"]] for task in plan["tasks"]
            ):
                report["status"] = "inconclusive"
                raise ValueError("inputs changed during verification; rerun before relying on the result")
            report["status"] = "passed"
        except (OSError, ValueError, subprocess.SubprocessError, KeyboardInterrupt) as error:
            report["error"] = str(error) or "interrupted"
            print(f"FAILED: {report['error']}", file=sys.stderr)
        finally:
            (output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
        print(f"{report['status']}: incremental checks only; report: {output / 'report.json'}", flush=True)
        return report["status"] == "passed"


def main():
    parser = argparse.ArgumentParser(description="Select and cache bounded incremental checks; never run release/performance gates")
    parser.add_argument("--base", help="include committed changes since the merge-base with this ref; default: working tree only")
    parser.add_argument("--all", action="store_true", help="select every incremental task, not the release suite")
    parser.add_argument("--plan", action="store_true", help="print selection without executing checks")
    parser.add_argument("--no-cache", action="store_true", help="execute selected checks without reusing or writing successful evidence")
    parser.add_argument("--jobs", type=int, default=None, help="max concurrent Rust test harnesses")
    arguments = parser.parse_args()
    try:
        if arguments.jobs is not None and arguments.jobs < 1:
            raise ValueError("--jobs must be at least 1")
        changes = changed_files(ROOT, arguments.base)
        if not arguments.all and changes and all(is_root_note(filename) for filename in changes):
            if arguments.plan:
                print(json.dumps(make_plan(changes, {}, {}), indent=2))
            else:
                print("No incremental checks needed for root Markdown notes.")
            return 0
        graph, directories, examples = package_graph(ROOT)
        plan = make_plan(changes, graph, directories, arguments.all, examples)
        if arguments.plan:
            print(json.dumps(plan, indent=2))
            return 0
        return 0 if run_plan(ROOT, plan, ROOT / "target/incremental-validation", not arguments.no_cache, jobs=arguments.jobs) else 1
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"incremental verification: {error}\n")


if __name__ == "__main__":
    raise SystemExit(main())
