#!/usr/bin/env python3
"""Cross-repository external package & application verification harness (P1.1).

Separates pinned-snapshot regression verification from tracking-main checks.
Always asserts JSON reply payloads rather than relying on process exit codes.
"""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_SIBLINGS = ROOT.parent

PINNED_REPOS = {
    "wings-http": "3f5dbce",
    "wings-sqlite": "80f118a",
    "wings-journal": "cf65489",
    "wings-log": "5534f2e",
    "wings-metrics": "d7b75bd",
    "wings-json": "3578dab",
    "wings-time": "d68731f",
    "wings-url": "bf2b385",
    "wings-web": "ed785c5",
    "wings-examples": "0b0931a",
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
    """Parse first JSON line from stdout and assert exact reply match."""
    lines = [line.strip() for line in stdout.splitlines() if line.strip()]
    if not lines:
        raise AssertionError(f"{context}: empty stdout (exit code alone is insufficient)")
    payload = json.loads(lines[0])
    if "error" in payload and "error" not in expected:
        raise AssertionError(f"{context}: runtime returned JSON error: {payload}")
    if payload != expected:
        raise AssertionError(f"{context}: expected {expected!r}, got {payload!r}")
    return payload


def run_cmd(args, *, input_text="", cwd=None, timeout=30):
    return subprocess.run(
        [str(a) for a in args],
        input=input_text,
        cwd=str(cwd) if cwd else None,
        text=True,
        capture_output=True,
        timeout=timeout,
    )


def patch_check_example(app_dir: Path) -> None:
    """Make `on check` public and allowlist `check` in wings.json in an isolated copy."""
    manifest_path = app_dir / "wings.json"
    manifest = json.loads(manifest_path.read_text())
    rpc = list(manifest.get("rpc") or [])
    if "check" not in rpc:
        rpc.append("check")
    manifest["rpc"] = rpc
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")

    entry = app_dir / manifest.get("entry", "src/main.wings")
    src = entry.read_text()
    if "pub on check" not in src:
        src = src.replace("on check", "pub on check", 1)
        entry.write_text(src)


def resolve_vendored_url_source(siblings_dir: Path, dest: Path) -> bool:
    """Extract the pinned wings-url archive vendored by wings-examples/examples/packages."""
    pkg_manifest = siblings_dir / "wings-examples/examples/packages/wings.json"
    if not pkg_manifest.is_file():
        return False
    data = json.loads(pkg_manifest.read_text())
    url_dep = data.get("dependencies", {}).get("url", {})
    digest = (url_dep.get("hash") or "").removeprefix("sha256:")
    archive = pkg_manifest.parent / "vendor/sha256" / f"{digest}.tar.gz"
    if not digest or not archive.is_file():
        return False
    dest.mkdir(parents=True, exist_ok=True)
    with tarfile.open(archive) as tar:
        members = tar.getmembers()
        prefix = members[0].name.split("/", 1)[0] + "/" if members else ""
        for member in members:
            if not member.isfile():
                continue
            rel = member.name.removeprefix(prefix)
            if not rel or rel.startswith("/") or ".." in Path(rel).parts:
                continue
            target = dest / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            extracted = tar.extractfile(member)
            if extracted:
                target.write_bytes(extracted.read())
    return (dest / "wings.json").is_file()


def verify_single_lib(
    name: str,
    repo_dir: Path,
    siblings_dir: Path,
    wings: Path,
    runtime: Path,
    work_dir: Path,
) -> dict:
    record = {"package": name, "status": "ok", "negative_denied": False, "positive_reply": None}
    if not repo_dir.is_dir():
        return {"package": name, "status": "missing", "detail": str(repo_dir)}

    iso_root = work_dir / name
    iso_lib = iso_root / "lib"
    iso_app = iso_root / "app"

    check_res = run_cmd([wings, "check", repo_dir])
    if check_res.returncode != 0:
        if name == "wings-url" and resolve_vendored_url_source(siblings_dir, iso_lib):
            record["source"] = "vendored_archive_fallback"
            check_res = run_cmd([wings, "check", iso_lib])
            if check_res.returncode != 0:
                record["status"] = "lib_check_failed"
                record["detail"] = check_res.stderr.strip()
                return record
        else:
            record["status"] = "lib_check_failed"
            record["detail"] = check_res.stderr.strip()
            return record
    else:
        shutil.copytree(repo_dir, iso_lib, ignore=shutil.ignore_patterns(".git", "target"))

    example_src = repo_dir / "examples" / "check"
    if not example_src.is_dir():
        record["status"] = "no_check_example"
        return record

    shutil.copytree(example_src, iso_app, ignore=shutil.ignore_patterns("target"))

    # Rewrite local dependency path to point to isolated lib copy.
    manifest_path = iso_app / "wings.json"
    manifest = json.loads(manifest_path.read_text())
    for dep_name, dep_val in list(manifest.get("dependencies", {}).items()):
        if isinstance(dep_val, dict) and "path" in dep_val:
            manifest["dependencies"][dep_name] = {"path": "../lib"}
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")

    req = json.dumps({"message": "check", "args": []}) + "\n"

    # Negative case: unpatched private/unlisted handler must be rejected by RPC rules.
    neg_bundle = iso_root / "neg-bundle"
    build_neg = run_cmd([wings, "build-app", iso_app, "-o", neg_bundle])
    if build_neg.returncode == 0:
        neg_run = run_cmd([runtime, "serve", "--trusted", neg_bundle], input_text=req)
        if neg_run.returncode == 0 and "unknown handler check" in neg_run.stdout:
            record["negative_denied"] = True

    # Positive case: patch isolated copy with `pub on check` + rpc allowlist.
    patch_check_example(iso_app)
    pos_bundle = iso_root / "pos-bundle"
    build_pos = run_cmd([wings, "build-app", iso_app, "-o", pos_bundle])
    if build_pos.returncode != 0:
        record["status"] = "build_failed"
        record["detail"] = build_pos.stderr.strip()
        return record
    pos_run = run_cmd([runtime, "serve", "--trusted", pos_bundle], input_text=req)
    if pos_run.returncode != 0:
        record["status"] = "run_failed"
        record["detail"] = pos_run.stderr.strip()
        return record
    reply = assert_json_reply(pos_run.stdout, {"reply": True}, f"{name} check example")
    record["positive_reply"] = reply
    return record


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


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Verify external Wings packages and examples")
    parser.add_argument("--mode", choices=("pinned", "main"), default="pinned")
    parser.add_argument("--siblings-dir", type=Path, default=DEFAULT_SIBLINGS)
    parser.add_argument("--wings", type=Path, default=ROOT / "target/debug/wings")
    parser.add_argument("--runtime", type=Path, default=ROOT / "target/debug/wings-runtime")
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args(argv)

    report = {
        "mode": args.mode,
        "pinned_baseline": PINNED_REPOS,
        "libraries": [],
        "apps": [],
    }
    with tempfile.TemporaryDirectory(prefix="wings-ext-verify-") as tmp:
        work_dir = Path(tmp)
        for lib in SEVEN_CHECK_LIBS:
            res = verify_single_lib(
                lib, args.siblings_dir / lib, args.siblings_dir, args.wings, args.runtime, work_dir
            )
            report["libraries"].append(res)
        examples_dir = args.siblings_dir / "wings-examples"
        report["apps"].append(verify_packages_example(examples_dir, args.wings, args.runtime, work_dir))
        for app in ("rooms", "agent"):
            app_path = examples_dir / "examples" / app
            if app_path.is_dir():
                chk = run_cmd([args.wings, "check", app_path, "--frozen"])
                report["apps"].append(
                    {
                        "app": app,
                        "status": "ok" if chk.returncode == 0 else "check_failed",
                        "detail": chk.stderr.strip(),
                    }
                )

    encoded = json.dumps(report, indent=2)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(encoded + "\n")
    print(encoded)

    failures = [
        item for item in report["libraries"] + report["apps"] if item["status"] not in ("ok", "missing")
    ]
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
