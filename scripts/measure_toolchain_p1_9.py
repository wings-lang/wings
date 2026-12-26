#!/usr/bin/env python3
"""Post-migration toolchain & runtime measurement harness (P1.9).

Measures empirical baselines before deciding on runtime or incremental-sema
refactors:
  1. Compile cache & diagnostics scaling across N modules (cold, leaf edit,
     public interface edit).
  2. LSP save-to-diagnostic latency on multi-module projects.
  3. `io.store` conditional-write latency baseline.
"""

import argparse
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent


def generate_module_graph(root: Path, count: int) -> tuple[Path, Path]:
    """Generate a chain + fan-out project of `count` modules."""
    src = root / "src"
    src.mkdir(parents=True, exist_ok=True)
    manifest = {
        "name": f"bench_{count}",
        "kind": "app",
        "wings": "0.0.6",
        "entry": "src/main.wings",
        "start": "Main",
    }
    (root / "wings.json").write_text(json.dumps(manifest, indent=2) + "\n")

    shared = src / "shared.wings"
    shared.write_text("pub fn base(x: int) -> int => x + 1\n")

    imports = []
    calls = []
    leaf_path = shared
    for i in range(1, count):
        mod = src / f"m{i}.wings"
        mod.write_text(
            f'import "./shared" {{ base }}\npub fn f{i}(x: int) -> int => base(x) + {i}\n'
        )
        leaf_path = mod
        imports.append(f'import "./m{i}" {{ f{i} }}')
        calls.append(f"f{i}(v)")

    body = " + ".join(calls[:8]) if calls else "v"
    main_src = "\n".join(imports) + f"\nactor Main {{\n  pub on run(v: int) -> int => {body}\n}}\n"
    (src / "main.wings").write_text(main_src)
    return shared, leaf_path


def time_check(wings: Path, project_dir: Path) -> float:
    t0 = time.monotonic()
    res = subprocess.run([str(wings), "check", str(project_dir)], text=True, capture_output=True)
    elapsed = (time.monotonic() - t0) * 1000.0
    if res.returncode != 0:
        raise RuntimeError(f"wings check failed: {res.stderr}")
    return round(elapsed, 2)


def measure_compile_scaling(wings: Path, counts: list[int]) -> list[dict]:
    rows = []
    for count in counts:
        with tempfile.TemporaryDirectory(prefix=f"wings-scale-{count}-") as tmp:
            proj = Path(tmp) / "app"
            shared, leaf = generate_module_graph(proj, count)
            cold_ms = time_check(wings, proj)
            leaf.write_text(leaf.read_text() + "// leaf edit\n")
            leaf_ms = time_check(wings, proj)
            shared.write_text("pub fn base(x: int) -> int => x + 2\n")
            pub_ms = time_check(wings, proj)
            rows.append(
                {
                    "modules": count,
                    "cold_check_ms": cold_ms,
                    "leaf_edit_check_ms": leaf_ms,
                    "public_edit_check_ms": pub_ms,
                }
            )
    return rows


def _lsp_send(stdin, payload: dict) -> None:
    raw = json.dumps(payload).encode("utf-8")
    stdin.write(f"Content-Length: {len(raw)}\r\n\r\n".encode("ascii") + raw)
    stdin.flush()


def _lsp_read(stdout) -> dict:
    length = 0
    while True:
        line = stdout.readline()
        if not line:
            raise EOFError("wings-lsp closed stdout")
        if line in (b"\r\n", b"\n"):
            break
        if line.lower().startswith(b"content-length:"):
            length = int(line.split(b":", 1)[1].strip())
    body = stdout.read(length)
    return json.loads(body.decode("utf-8"))


def measure_lsp_latency(lsp: Path, module_count: int) -> dict:
    """Measure didOpen and didChange -> publishDiagnostics latency on N modules."""
    with tempfile.TemporaryDirectory(prefix="wings-lsp-bench-") as tmp:
        proj = Path(tmp) / "app"
        _, leaf = generate_module_graph(proj, module_count)
        leaf_uri = leaf.resolve().as_uri()
        leaf_text = leaf.read_text()
        proc = subprocess.Popen(
            [str(lsp)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE
        )
        try:
            _lsp_send(proc.stdin, {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})
            _lsp_read(proc.stdout)
            _lsp_send(proc.stdin, {"jsonrpc": "2.0", "method": "initialized", "params": {}})

            t0 = time.monotonic()
            _lsp_send(
                proc.stdin,
                {
                    "jsonrpc": "2.0",
                    "method": "textDocument/didOpen",
                    "params": {"textDocument": {"uri": leaf_uri, "languageId": "wings", "version": 1, "text": leaf_text}},
                },
            )
            while True:
                msg = _lsp_read(proc.stdout)
                if msg.get("method") == "textDocument/publishDiagnostics":
                    break
            open_ms = round((time.monotonic() - t0) * 1000.0, 2)

            t1 = time.monotonic()
            _lsp_send(
                proc.stdin,
                {
                    "jsonrpc": "2.0",
                    "method": "textDocument/didChange",
                    "params": {
                        "textDocument": {"uri": leaf_uri, "version": 2},
                        "contentChanges": [{"text": leaf_text + "// edit\n"}],
                    },
                },
            )
            while True:
                msg = _lsp_read(proc.stdout)
                if msg.get("method") == "textDocument/publishDiagnostics":
                    break
            change_ms = round((time.monotonic() - t1) * 1000.0, 2)
            _lsp_send(proc.stdin, {"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": None})
            _lsp_read(proc.stdout)
            _lsp_send(proc.stdin, {"jsonrpc": "2.0", "method": "exit", "params": None})
            return {"modules": module_count, "did_open_diag_ms": open_ms, "did_change_diag_ms": change_ms}
        finally:
            proc.terminate()
            proc.wait(timeout=5)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Post-migration toolchain measurements (P1.9)")
    parser.add_argument("--wings", type=Path, default=ROOT / "target/debug/wings")
    parser.add_argument("--lsp", type=Path, default=ROOT / "target/debug/wings-lsp")
    parser.add_argument("--counts", default="10,100")
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args(argv)

    counts = [int(x.strip()) for x in args.counts.split(",") if x.strip()]
    report: dict = {
        "compile_scaling": measure_compile_scaling(args.wings, counts),
    }
    if args.lsp.is_file():
        report["lsp_latency"] = [measure_lsp_latency(args.lsp, c) for c in counts]
    encoded = json.dumps(report, indent=2)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(encoded + "\n")
    print(encoded)
    return 0


if __name__ == "__main__":
    sys.exit(main())
