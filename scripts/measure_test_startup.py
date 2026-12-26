#!/usr/bin/env python3
"""Measure wings test build overhead vs per-case runtime startup cost (P1.8).

Splits generated tests across multiple modules (<=50 tests per file) inside a
temporary project so 100 and 1,000 cases can be measured directly, separating:
  - cold_total_ms: first `wings test` (compile + link + per-case runtime spawns)
  - warm_total_ms: second `wings test` with warm artifact cache (mostly per-case spawns)
  - estimated_build_ms: cold_total_ms - warm_total_ms
  - estimated_per_case_startup_ms: warm_total_ms / cases
"""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent
TESTS_PER_FILE = 50


def measure_cases(wings: Path, case_count: int) -> dict:
    with tempfile.TemporaryDirectory(prefix="wings-test-startup-") as tmp:
        tmp_path = Path(tmp)
        proj = tmp_path / "app"
        cache_dir = tmp_path / "cache"
        src = proj / "src"
        src.mkdir(parents=True)
        (proj / "wings.json").write_text(
            json.dumps(
                {
                    "name": "startup_bench",
                    "kind": "lib",
                    "wings": "0.0.6",
                    "entry": "src/lib.wings",
                }
            )
            + "\n"
        )
        (src / "lib.wings").write_text("pub fn id(x: int) -> int => x\n")
        remaining = case_count
        file_idx = 0
        case_idx = 0
        while remaining > 0:
            chunk = min(TESTS_PER_FILE, remaining)
            lines = ['import "./lib" { id }']
            for _ in range(chunk):
                lines.append(f'test "case_{case_idx}" {{ id({case_idx}) == {case_idx} }}')
                case_idx += 1
            (src / f"t{file_idx}.wings").write_text("\n".join(lines) + "\n")
            remaining -= chunk
            file_idx += 1

        env = dict(os.environ)
        env["WINGS_CACHE_DIR"] = str(cache_dir)

        t0 = time.monotonic()
        cold = subprocess.run([str(wings), "test", str(proj)], env=env, text=True, capture_output=True)
        cold_ms = (time.monotonic() - t0) * 1000.0
        if cold.returncode != 0:
            raise RuntimeError(f"cold wings test failed: {cold.stderr}")

        t1 = time.monotonic()
        warm = subprocess.run([str(wings), "test", str(proj)], env=env, text=True, capture_output=True)
        warm_ms = (time.monotonic() - t1) * 1000.0
        if warm.returncode != 0:
            raise RuntimeError(f"warm wings test failed: {warm.stderr}")

        build_ms = max(0.0, cold_ms - warm_ms)
        return {
            "cases": case_count,
            "files": file_idx,
            "cold_total_ms": round(cold_ms, 2),
            "warm_runtime_total_ms": round(warm_ms, 2),
            "estimated_build_ms": round(build_ms, 2),
            "build_share_pct": round((build_ms / max(cold_ms, 0.01)) * 100.0, 1),
            "per_case_startup_ms": round(warm_ms / max(case_count, 1), 3),
        }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Measure wings test build vs startup cost (P1.8)")
    parser.add_argument("--wings", type=Path, default=ROOT / "target/debug/wings")
    parser.add_argument("--counts", default="100,1000")
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args(argv)
    counts = [int(x.strip()) for x in args.counts.split(",") if x.strip()]
    rows = [measure_cases(args.wings, c) for c in counts]
    encoded = json.dumps({"rows": rows}, indent=2)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(encoded + "\n")
    print(encoded)
    return 0


if __name__ == "__main__":
    sys.exit(main())
