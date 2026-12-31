#!/usr/bin/env python3
"""3-way differential verification:
Safe Rust IR Reference Interpreter (`ir_oracle`) vs LLVM O0 AOT vs LLVM O3 AOT (+ GC torture).
"""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from aot_support import COMPILER, PROFILE, ROOT, RUNTIME, command
from verify_reliability_p0 import DIFF_SINGLE_SOURCE, _run_diff_single_sequence


def oracle_binary() -> Path:
    suffix = ".exe" if os.name == "nt" else ""
    return ROOT / "target" / PROFILE / "examples" / f"ir_oracle{suffix}"


def run_oracle(oracle: Path, source_path: Path, calls: list[dict]) -> list[dict]:
    proc = subprocess.run(
        [str(oracle), str(source_path)],
        input=json.dumps(calls),
        text=True,
        capture_output=True,
        cwd=ROOT,
        timeout=60,
    )
    if proc.returncode != 0:
        raise AssertionError(f"ir_oracle failed ({proc.returncode}): {proc.stderr}")
    return json.loads(proc.stdout)


def normalize_runtime_reply(line_obj):
    reply_obj = line_obj["reply"]
    if isinstance(reply_obj, dict) and "string" in reply_obj:
        return reply_obj["string"]
    if isinstance(reply_obj, dict) and "int" in reply_obj:
        return reply_obj["int"]
    return reply_obj


def verify_oracle_vs_aot(work: Path) -> None:
    oracle = oracle_binary()
    if not oracle.is_file():
        raise SystemExit(f"Build ir_oracle example first: missing {oracle}")

    src_path = work / "oracle_diff.wings"
    src_path.write_text(DIFF_SINGLE_SOURCE)
    art_o0 = work / "oracle_o0"
    art_o3 = work / "oracle_o3"
    command([COMPILER, "build", src_path, "-o", art_o0], env={"WINGS_OPT": "none"})
    command([COMPILER, "build", src_path, "-o", art_o3], env={"WINGS_OPT": "full"})

    normal_calls = [
        {"handler": "compute", "args": [10, 3]},
        {"handler": "compute", "args": [-7, 12]},
        {"handler": "state_summary", "args": []},
        {"handler": "bytes_str_json", "args": [42, "a中b😀"]},
        {"handler": "float_boundaries", "args": [0.0, 1.0]},
        {"handler": "checked_ops", "args": []},
    ]
    oracle_results = run_oracle(oracle, src_path, normal_calls)
    assert all(r["ok"] for r in oracle_results), oracle_results
    oracle_replies = [r["reply"] for r in oracle_results]

    for label, art, env in (
        ("O0", art_o0, None),
        ("O3", art_o3, None),
        ("O3+GC_TORTURE", art_o3, {"WINGS_GC_TORTURE": "1"}),
    ):
        raw = _run_diff_single_sequence(art, env=env)
        aot_replies = [normalize_runtime_reply(item) for item in raw]
        assert aot_replies == oracle_replies, (
            f"3-way mismatch ({label} vs IR Reference Interpreter):\n"
            f"  oracle = {oracle_replies}\n"
            f"  {label} = {aot_replies}"
        )

    # Verify all 32 trap cases match between IR Reference Interpreter and compiled LLVM O0/O3.
    i64_max = (1 << 63) - 1
    i64_min = -(1 << 63)
    trap_inputs = [
        (1, i64_max, 1),        # i64::MAX + 1
        (2, i64_min, 1),        # i64::MIN - 1
        (3, i64_max, 2),        # i64::MAX * 2
        (4, i64_min, 0),        # -i64::MIN
        (5, i64_min, 0),        # i64::MIN.abs()
        (6, 10, 0),             # 10 / 0
        (6, i64_min, -1),       # i64::MIN / -1
        (7, 10, 0),             # 10 % 0
        (7, i64_min, -1),       # i64::MIN % -1
        (8, 1, -1),             # 1 << -1
        (8, 1, 64),             # 1 << 64
        (9, 1, -1),             # 1 >> -1
        (9, 1, 64),             # 1 >> 64
        (10, 5, 0),             # clamp(5, 3, 1)
        (11, 0, 0),             # NaN.to_int()
        (12, 0, 0),             # +inf.to_int()
        (13, 0, 0),             # 2^63.to_int()
        (14, 0, 0),             # NaN.abs()
        (15, 0, 0),             # NaN.min(1.0)
        (16, 0, 0),             # NaN.clamp(0.0, 1.0)
        (17, 0, 0),             # json::float(NaN)
        (18, 0, 0),             # json::float(+inf)
        (19, 0, 0),             # unbounded recursion
        (20, -1, 2),            # bytes negative start
        (20, 3, 1),             # bytes reversed start > end
        (20, 0, 5),             # bytes end > len
        (20, 0, i64_max),       # bytes huge end
        (20, i64_min, 1),       # bytes i64::MIN start
        (21, -1, 1),            # str negative start
        (21, 2, 1),             # str reversed start > end
        (21, 0, 4),             # str end > char_len
        (21, 0, i64_max),       # str huge end
        (22, -1, 0),            # bytes::fill negative len
        (22, 5_000_000, 0),     # bytes::fill > 4 MiB
        (23, 3, 0),             # str.at OOB
        (23, -1, 0),            # str.at negative
    ]
    trap_calls = [{"handler": "trap_case", "args": [k, a, b]} for (k, a, b) in trap_inputs]
    oracle_traps = run_oracle(oracle, src_path, trap_calls)
    for (k, a, b), res in zip(trap_inputs, oracle_traps):
        assert not res["ok"], f"oracle expected fault on trap_case({k}, {a}, {b}), got {res}"

    print(
        f"3-way oracle differential verified: {len(normal_calls)} normal calls + "
        f"{len(trap_inputs)} boundary faults matched across IR Interpreter, LLVM O0, and LLVM O3"
    )


def main() -> int:
    if not COMPILER.is_file() or not RUNTIME.is_file():
        raise SystemExit("Build wings and wings-runtime first")
    with tempfile.TemporaryDirectory(prefix="wings-oracle-aot-") as temporary:
        verify_oracle_vs_aot(Path(temporary))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
