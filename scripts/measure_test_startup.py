#!/usr/bin/env python3
"""Measure wings test per-case runtime process startup cost (P1.8).

Splits generated tests across multiple modules (<=50 tests per file) inside a
temporary project so 100 and 1,000 cases can be measured directly.
"""

import argparse
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent
TESTS_PER_FILE = 50


def measure_cases(wings: Path, case_count: int) -> dict:
    with tempfile.TemporaryDirectory(prefix="wings-test-startup-") as tmp:
        proj = Path(tmp) / "app"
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
        t0 = time.monotonic()
        res = subprocess.run([str(wings), "test", str(proj)], text=True, capture_output=True)
        elapsed_ms = (time.monotonic() - t0) * 1000.0
        if res.returncode != 0:
            raise RuntimeError(f"wings test failed: {res.stderr}")
        return {
            "cases": case_count,
            "files": file_idx,
            "total_ms": round(elapsed_ms, 2),
            "ms_per_case": round(elapsed_ms / max(case_count, 1), 3),
        }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Measure wings test startup cost (P1.8)")
    parser.add_argument("--wings", type=Path, default=ROOT / "target/debug/wings")
    parser.add_argument("--counts", default="10,100")
    args = parser.parse_args(argv)
    counts = [int(x.strip()) for x in args.counts.split(",") if x.strip()]
    rows = [measure_cases(args.wings, c) for c in counts]
    print(json.dumps({"rows": rows}, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
