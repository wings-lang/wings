#!/usr/bin/env python3
"""Cross-repository external package & application verification harness (P1.1).

Enforces strict commit/archive verification in `pinned` mode and resolves live
HEAD commits in `main` mode. Never silently falls back to local copies or
patches positive examples.
"""

import argparse
from contextlib import closing
import hashlib
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_SIBLINGS = ROOT.parent

PINNED_REPOS = {
    "wings-http": "f236765",
    "wings-sqlite": "5d8e48d",
    "wings-journal": "3d19347",
    "wings-log": "992a5d6",
    "wings-metrics": "6d9daaf",
    "wings-json": "2cf63e9",
    "wings-time": "faa1c6b",
    "wings-url": "3f7d8d7",
    "wings-web": "9019705",
    "wings-live": "0521597",
    "wings-examples": "af357db",
    "wings-redis": "922452e",
    "wings-pg": "e2b62d8",
    "wings-vscode": "e3577be",
}

SEVEN_CHECK_LIBS = [
    "wings-journal",
    "wings-json",
    "wings-log",
    "wings-metrics",
    "wings-time",
    "wings-url",
    "wings-web",
]


def assert_json_reply(stdout: str, expected: dict, context: str) -> dict:
    lines = [line.strip() for line in stdout.splitlines() if line.strip()]
    if not lines:
        raise AssertionError(f"{context}: empty stdout (exit code alone is insufficient)")
    payload = json.loads(lines[0])
    if "error" in payload and "error" not in expected:
        raise AssertionError(f"{context}: runtime returned JSON error: {payload}")
    if payload != expected:
        raise AssertionError(f"{context}: expected {expected!r}, got {payload!r}")
    return payload


def run_cmd(args, *, input_text="", cwd=None, env=None, timeout=60):
    return subprocess.run(
        [str(a) for a in args],
        input=input_text,
        cwd=str(cwd) if cwd else None,
        env=env,
        text=True,
        capture_output=True,
        timeout=timeout,
    )


def resolve_repo_commit(repo_dir: Path) -> tuple[str | None, bool, str | None]:
    if not repo_dir.is_dir():
        return None, False, f"missing repository directory: {repo_dir}"
    rev = run_cmd(["git", "-C", repo_dir, "rev-parse", "HEAD"])
    if rev.returncode != 0:
        return None, False, f"git rev-parse failed: {rev.stderr.strip()}"
    commit = rev.stdout.strip()
    st = run_cmd(["git", "-C", repo_dir, "status", "--porcelain"])
    dirty = bool(st.stdout.strip()) if st.returncode == 0 else True
    return commit, dirty, None


def verify_repo_pin(name: str, repo_dir: Path, mode: str) -> dict:
    commit, dirty, err = resolve_repo_commit(repo_dir)
    expected = PINNED_REPOS.get(name)
    entry = {
        "repo": name,
        "expected": expected,
        "actual": commit[:7] if commit else None,
        "full_commit": commit,
        "dirty": dirty,
        "status": "ok",
    }
    if err:
        entry["status"] = "missing"
        entry["detail"] = err
        return entry
    if mode == "pinned":
        if not expected or not commit.startswith(expected):
            entry["status"] = "commit_mismatch"
            entry["detail"] = f"expected pinned commit {expected}, got {commit}"
        elif dirty:
            entry["status"] = "dirty_worktree"
            entry["detail"] = "pinned verification requires clean git worktree"
    return entry


def verify_vendored_archives(examples_dir: Path) -> dict:
    """Verify sha256 digests for all vendored archives referenced by wings.json."""
    checked = []
    errors = []
    for manifest_path in sorted((examples_dir / "examples").glob("*/wings.json")):
        data = json.loads(manifest_path.read_text())
        vendor_dir = manifest_path.parent / "vendor" / "sha256"
        for dep_name, dep in data.get("dependencies", {}).items():
            if not isinstance(dep, dict):
                continue
            h = dep.get("hash") or dep.get("vendor")
            if not h:
                continue
            digest = h.removeprefix("sha256:")
            archive = vendor_dir / f"{digest}.tar.gz"
            if not archive.is_file():
                errors.append(f"{manifest_path.parent.name}:{dep_name} missing archive {archive.name}")
                continue
            actual = hashlib.sha256(archive.read_bytes()).hexdigest()
            if actual != digest:
                errors.append(
                    f"{manifest_path.parent.name}:{dep_name} digest mismatch: expected {digest}, got {actual}"
                )
            else:
                checked.append(f"{manifest_path.parent.name}:{dep_name}")
    return {
        "check": "vendored_archives",
        "status": "ok" if not errors else "archive_mismatch",
        "verified": len(checked),
        "errors": errors,
    }


def verify_single_lib(name: str, repo_dir: Path, wings: Path, runtime: Path, work_dir: Path) -> dict:
    record = {
        "package": name,
        "status": "ok",
        "positive_reply": None,
        "negative_private_denied": False,
        "negative_unallowlisted_denied": False,
    }
    if not repo_dir.is_dir():
        return {"package": name, "status": "missing", "detail": str(repo_dir)}

    check_res = run_cmd([wings, "check", repo_dir])
    if check_res.returncode != 0:
        record["status"] = "lib_check_failed"
        record["detail"] = check_res.stderr.strip()
        return record

    example_dir = repo_dir / "examples" / "check"
    if not example_dir.is_dir():
        record["status"] = "missing_example"
        return record

    req = json.dumps({"message": "check", "args": []}) + "\n"

    # Positive case: build and run original example untouched.
    pos_bundle = work_dir / f"{name}-pos-bundle"
    build_pos = run_cmd([wings, "build-app", example_dir, "-o", pos_bundle])
    if build_pos.returncode != 0:
        record["status"] = "positive_build_failed"
        record["detail"] = build_pos.stderr.strip()
        return record
    pos_run = run_cmd([runtime, "serve", "--trusted", pos_bundle], input_text=req)
    if pos_run.returncode != 0:
        record["status"] = "positive_run_failed"
        record["detail"] = pos_run.stderr.strip()
        return record
    record["positive_reply"] = assert_json_reply(pos_run.stdout, {"reply": True}, f"{name} positive")

    # Negative cases in isolated copies: (1) private handler, (2) unallowlisted handler.
    iso_root = work_dir / f"{name}-neg"
    iso_lib = iso_root / "lib"
    shutil.copytree(repo_dir, iso_lib, ignore=shutil.ignore_patterns(".git", "target"))

    for kind in ("private", "unallowlisted"):
        iso_app = iso_root / kind
        shutil.copytree(example_dir, iso_app, ignore=shutil.ignore_patterns("target"))
        manifest_path = iso_app / "wings.json"
        manifest = json.loads(manifest_path.read_text())
        for dep_name, dep_val in list(manifest.get("dependencies", {}).items()):
            if isinstance(dep_val, dict) and "path" in dep_val:
                manifest["dependencies"][dep_name] = {"path": "../lib"}
        if kind == "unallowlisted":
            manifest["rpc"] = []
        manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")

        entry = iso_app / manifest.get("entry", "main.wings")
        if kind == "private":
            src = entry.read_text()
            if "pub on check" not in src:
                record["status"] = "negative_setup_failed"
                record["detail"] = f"{entry} does not contain 'pub on check'"
                return record
            entry.write_text(src.replace("pub on check", "on check", 1))

        neg_bundle = iso_root / f"{kind}-bundle"
        b = run_cmd([wings, "build-app", iso_app, "-o", neg_bundle])
        if b.returncode != 0:
            # Compile/manifest rejection of private handler in rpc allowlist is also a valid denial.
            denied = kind == "private" and ("private" in b.stderr or "pub" in b.stderr or "rpc" in b.stderr)
        else:
            r = run_cmd([runtime, "serve", "--trusted", neg_bundle], input_text=req)
            denied = r.returncode == 0 and "error" in r.stdout and "unknown handler check" in r.stdout
        record[f"negative_{kind}_denied"] = denied
        if not denied:
            record["status"] = f"negative_{kind}_not_denied"
            return record

    return record


def verify_web_template(wings_web_dir: Path, wings: Path, runtime: Path, work_dir: Path) -> dict:
    tpl = wings_web_dir / "templates" / "api"
    if not tpl.is_dir():
        return {"check": "web_template", "status": "missing"}
    app_dir = work_dir / "web-api"
    init_res = run_cmd([wings, "init", app_dir, "--template", tpl])
    if init_res.returncode != 0:
        return {"check": "web_template", "status": "init_failed", "detail": init_res.stderr.strip()}
    bundle = work_dir / "web-api-bundle"
    b = run_cmd([wings, "build-app", app_dir, "-o", bundle])
    if b.returncode != 0:
        return {"check": "web_template", "status": "build_failed", "detail": b.stderr.strip()}
    req = json.dumps({"message": "add", "args": [20, 22]}) + "\n"
    denied = run_cmd([runtime, "serve", "--trusted", bundle], input_text=req)
    if "unknown handler add" not in denied.stdout:
        return {"check": "web_template", "status": "default_not_denied", "detail": denied.stdout}
    allowed = run_cmd([runtime, "serve", "--trusted", bundle, "--rpc", "add"], input_text=req)
    if allowed.returncode != 0:
        return {"check": "web_template", "status": "run_failed", "detail": allowed.stderr.strip()}
    reply = assert_json_reply(allowed.stdout, {"reply": 42}, "web template add")
    return {"check": "web_template", "status": "ok", "default_denied": True, "reply": reply}


def verify_log_json_single_line(wings_log_dir: Path, wings: Path, runtime: Path, work_dir: Path) -> dict:
    if not wings_log_dir.is_dir():
        return {"check": "log_json_single_line", "status": "missing"}
    iso_lib = work_dir / "log-json-lib"
    shutil.copytree(wings_log_dir, iso_lib, ignore=shutil.ignore_patterns(".git", "target"))
    app_dir = work_dir / "log-json-app"
    app_dir.mkdir(parents=True)
    (app_dir / "wings.json").write_text(
        json.dumps(
            {
                "name": "log_json_probe",
                "kind": "app",
                "wings": "0.0.7",
                "entry": "main.wings",
                "start": "Main",
                "dependencies": {"log": {"path": "../log-json-lib"}},
                "rpc": ["emit"],
            }
        )
        + "\n"
    )
    (app_dir / "main.wings").write_text(
        'import "@log" { object, Level }\n'
        "actor Main {\n"
        "  state pending: ReplyTo<bool>? = null\n"
        "  pub on emit -> bool {\n"
        '    let encoded = object(Level::Info, Level::Warn, 123, "line1\\nline2", json::object()) else { return false }\n'
        "    let handle = defer_reply()\n"
        "    pending = handle\n"
        '    let _ = hostcall_async("log.json", encoded.bytes(), 1s, then: written)\n'
        "    handle\n"
        "  }\n"
        "  on reply written(_id: req, res: Reply<bytes>) {\n"
        "    let handle = pending else { return }\n"
        "    pending = null\n"
        "    let ok = match res { Reply::Ok(_) => true, _ => false }\n"
        "    let _ = handle.reply(ok)\n"
        "  }\n"
        "}\n"
    )
    bundle = work_dir / "log-json-bundle"
    b = run_cmd([wings, "build-app", app_dir, "-o", bundle])
    if b.returncode != 0:
        return {"check": "log_json_single_line", "status": "build_failed", "detail": b.stderr.strip()}
    req = json.dumps({"message": "emit", "args": []}) + "\n"
    r = run_cmd([runtime, "serve", "--trusted", bundle, "--host-io", "log.json"], input_text=req)
    if r.returncode != 0:
        return {"check": "log_json_single_line", "status": "run_failed", "detail": r.stderr.strip()}
    assert_json_reply(r.stdout, {"reply": True}, "log.json emit")
    log_lines = [ln for ln in r.stderr.splitlines() if ln.strip()]
    if len(log_lines) != 1:
        return {
            "check": "log_json_single_line",
            "status": "line_count_mismatch",
            "lines": log_lines,
        }
    parsed = json.loads(log_lines[0])
    if parsed.get("message") != "line1\nline2":
        return {"check": "log_json_single_line", "status": "payload_mismatch", "parsed": parsed}
    return {"check": "log_json_single_line", "status": "ok", "log_lines": 1}


def verify_metrics_prometheus(wings_metrics_dir: Path, wings: Path, runtime: Path, work_dir: Path) -> dict:
    exporter = wings_metrics_dir / "tools" / "prometheus.py"
    if not exporter.is_file():
        return {"check": "metrics_prometheus", "status": "missing"}
    app_dir = work_dir / "metrics-probe"
    app_dir.mkdir(parents=True)
    (app_dir / "main.wings").write_text("actor Main {\n  pub on ping -> int => 1\n}\n")
    bundle = work_dir / "metrics-probe-bundle"
    b = run_cmd([wings, "build-app", app_dir / "main.wings", "-o", bundle])
    if b.returncode != 0:
        return {"check": "metrics_prometheus", "status": "build_failed", "detail": b.stderr.strip()}
    proc = subprocess.Popen(
        [str(runtime), "serve", "--trusted", str(bundle), "--http", "127.0.0.1:0", "--admin-http", "127.0.0.1:0", "--rpc", "ping"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        line = proc.stdout.readline()
        addr = json.loads(line)["admin"].removeprefix("http://")
        host, port_s = addr.rsplit(":", 1)
        with closing(HTTPConnection(host, int(port_s), timeout=5)) as conn:
            conn.request("GET", "/metrics")
            resp = conn.getresponse()
            raw = resp.read().decode()
            if resp.status != 200:
                return {"check": "metrics_prometheus", "status": "metrics_http_error", "detail": raw}
        snapshot = json.loads(raw)
        if "host_io_inflight" not in snapshot:
            return {"check": "metrics_prometheus", "status": "missing_host_io_inflight"}
        # Feed both live snapshot (0) and simulated unwinding inflight (1) into prometheus.py.
        for expected_val in (snapshot["host_io_inflight"], 1):
            snap = dict(snapshot)
            snap["host_io_inflight"] = expected_val
            conv = run_cmd([sys.executable, exporter, "--once"], input_text=json.dumps(snap))
            if conv.returncode != 0:
                # Fallback to calling convert() directly if --once is not supported.
                script = (
                    f"import io, sys; sys.path.insert(0, {str(exporter.parent)!r}); "
                    f"import prometheus; sys.stdout.buffer.write(prometheus.convert(io.BytesIO(sys.stdin.buffer.read())))"
                )
                conv = run_cmd([sys.executable, "-c", script], input_text=json.dumps(snap))
            if conv.returncode != 0:
                return {"check": "metrics_prometheus", "status": "exporter_failed", "detail": conv.stderr.strip()}
            if f"wings_vm_host_io_inflight {expected_val}" not in conv.stdout:
                return {
                    "check": "metrics_prometheus",
                    "status": "gauge_missing",
                    "detail": f"missing wings_vm_host_io_inflight {expected_val}",
                }
        return {"check": "metrics_prometheus", "status": "ok", "host_io_inflight_verified": [0, 1]}
    finally:
        proc.terminate()
        proc.wait(timeout=5)


def verify_packages_example(examples_dir: Path, wings: Path, runtime: Path, work_dir: Path) -> dict:
    app_dir = examples_dir / "examples" / "packages"
    if not app_dir.is_dir():
        return {"app": "packages", "status": "missing"}
    bundle = work_dir / "packages-bundle"
    b = run_cmd([wings, "build-app", app_dir, "--frozen", "-o", bundle])
    if b.returncode != 0:
        return {"app": "packages", "status": "build_failed", "detail": b.stderr.strip()}
    snapshot = {
        "live_actors": 5,
        "queued_messages": 2,
        "failed_messages": 0,
        "rejected_messages": 1,
        "time_ms": -1,
    }
    requests = [("/summary", snapshot), ("/log", snapshot), ("/summary", {})]
    payload = "".join(
        json.dumps({"message": "report", "args": [path, json.dumps(data)]}) + "\n"
        for path, data in requests
    )
    r = run_cmd([runtime, "serve", "--trusted", bundle], input_text=payload)
    if r.returncode != 0:
        return {"app": "packages", "status": "run_failed", "detail": r.stderr.strip()}
    replies = [json.loads(json.loads(line)["reply"]["string"]) for line in r.stdout.splitlines()]
    summary = "actors=5 queued=2 failed=0 rejected=1"
    expected = [
        {"status": 200, "data": summary},
        {"level": "info", "time_ms": -1, "message": summary, "fields": {"utc_year": 1969}},
        {"status": 422, "data": None},
    ]
    if replies != expected:
        raise AssertionError(f"packages example mismatch: expected {expected!r}, got {replies!r}")
    return {"app": "packages", "status": "ok", "replies": len(replies)}


def verify_script_suite(name: str, script: Path, env: dict, timeout: int = 120) -> dict:
    if not script.is_file():
        return {"suite": name, "status": "missing", "detail": str(script)}
    t0 = time.monotonic()
    res = run_cmd([sys.executable, script], cwd=script.parent, env=env, timeout=timeout)
    elapsed = round(time.monotonic() - t0, 2)
    return {
        "suite": name,
        "status": "ok" if res.returncode == 0 else "failed",
        "elapsed_s": elapsed,
        "stdout": res.stdout.strip().splitlines()[-3:] if res.stdout.strip() else [],
        "stderr": res.stderr.strip().splitlines()[-5:] if res.stderr.strip() else [],
    }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Verify external Wings packages and examples (P1.1)")
    parser.add_argument("--mode", choices=("pinned", "main"), default="pinned")
    parser.add_argument("--siblings-dir", type=Path, default=DEFAULT_SIBLINGS)
    parser.add_argument("--wings", type=Path, default=ROOT / "target/debug/wings")
    parser.add_argument("--runtime", type=Path, default=ROOT / "target/debug/wings-runtime")
    parser.add_argument("--skip-e2e", action="store_true", help="Skip long-running external verify_*.py scripts")
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args(argv)

    bin_dir = str(args.wings.resolve().parent)
    child_env = dict(os.environ)
    child_env["WINGS"] = str(args.wings.resolve())
    child_env["WINGS_BIN_DIR"] = bin_dir
    child_env["PATH"] = bin_dir + os.pathsep + child_env.get("PATH", "")

    report = {
        "mode": args.mode,
        "pinned_baseline": PINNED_REPOS,
        "repos": [],
        "checks": [],
        "libraries": [],
        "apps": [],
        "suites": [],
    }
    for repo_name in PINNED_REPOS:
        report["repos"].append(verify_repo_pin(repo_name, args.siblings_dir / repo_name, args.mode))

    examples_dir = args.siblings_dir / "wings-examples"
    if examples_dir.is_dir():
        report["checks"].append(verify_vendored_archives(examples_dir))
    else:
        report["checks"].append({"check": "vendored_archives", "status": "missing"})

    with tempfile.TemporaryDirectory(prefix="wings-ext-verify-") as tmp:
        work_dir = Path(tmp)
        for lib in SEVEN_CHECK_LIBS:
            report["libraries"].append(
                verify_single_lib(lib, args.siblings_dir / lib, args.wings, args.runtime, work_dir)
            )
        report["checks"].append(
            verify_web_template(args.siblings_dir / "wings-web", args.wings, args.runtime, work_dir)
        )
        report["checks"].append(
            verify_log_json_single_line(args.siblings_dir / "wings-log", args.wings, args.runtime, work_dir)
        )
        report["checks"].append(
            verify_metrics_prometheus(args.siblings_dir / "wings-metrics", args.wings, args.runtime, work_dir)
        )
        report["apps"].append(verify_packages_example(examples_dir, args.wings, args.runtime, work_dir))

    if not args.skip_e2e:
        report["suites"].append(
            verify_script_suite("wings-http", args.siblings_dir / "wings-http/verify.py", child_env)
        )
        report["suites"].append(
            verify_script_suite("wings-sqlite", args.siblings_dir / "wings-sqlite/verify.py", child_env)
        )
        report["suites"].append(
            verify_script_suite("wings-redis", args.siblings_dir / "wings-redis/verify.py", child_env)
        )
        report["suites"].append(
            verify_script_suite("wings-pg", args.siblings_dir / "wings-pg/verify.py", child_env)
        )
        report["suites"].append(
            verify_script_suite("rooms", examples_dir / "scripts/verify_rooms.py", child_env, timeout=180)
        )
        report["suites"].append(
            verify_script_suite("agent", examples_dir / "scripts/verify_agent.py", child_env, timeout=180)
        )
        report["suites"].append(
            verify_script_suite(
                "webhook-gateway",
                examples_dir / "scripts/verify_webhook_gateway.py",
                child_env,
                timeout=180,
            )
        )

    encoded = json.dumps(report, indent=2)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(encoded + "\n")
    print(encoded)

    all_items = (
        report["repos"]
        + report["checks"]
        + report["libraries"]
        + report["apps"]
        + report["suites"]
    )
    failures = [item for item in all_items if item.get("status") != "ok"]
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
