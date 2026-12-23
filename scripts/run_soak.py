#!/usr/bin/env python3
"""Runs the dedicated 30s warmup + 60s sample x 5-pair soak suite.

The script builds the release CLI/runtime/examples, compiles the benchmark
artifacts, and invokes the existing paired open-loop, fairness, failure soak,
recovery soak, and lock diagnostic drivers. It is intended for a dedicated
bare-metal host; `.github/workflows/soak.yml` provides a manual workflow entry.
"""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parent.parent
ARTIFACTS = (
    ("examples/beam-multi-counter.wings", "counter"),
    ("examples/beam-fairness.wings", "fairness"),
    ("examples/beam-failure-counter.wings", "failure"),
    ("examples/concurrent-recovery.wings", "recovery"),
)
OPEN_LOOP_CASES = ("hot-queue", "sparse-256", "mixed-4k")


def command(arguments, environment):
    print("+ " + " ".join(str(argument) for argument in arguments), flush=True)
    subprocess.run([str(argument) for argument in arguments], cwd=ROOT, env=environment, check=True)


def build(environment, artifacts):
    command([
        "cargo", "build", "--release", "--locked", "-p", "wings-compiler",
        "-p", "wings-runtime", "--bins", "--examples",
    ], environment)
    artifacts.mkdir(parents=True, exist_ok=True)
    wings = ROOT / "target/release/wings"
    for source, name in ARTIFACTS:
        target = artifacts / name
        if target.exists():
            raise ValueError(f"artifact directory already exists: {target}")
        command([wings, "build", source, "-o", target], environment)


def quota_arguments(arguments):
    if arguments.cpu_quota_us is None:
        return []
    return ["--cpu-quota-us", arguments.cpu_quota_us, "--cpu-period-us", arguments.cpu_period_us]


def run_benchmarks(arguments, environment, artifacts, output):
    quota = quota_arguments(arguments)
    cases = [case.strip() for case in arguments.cases.split(",") if case.strip()]
    for case in cases:
        if case == "fairness":
            command([
                sys.executable, "scripts/measure_fairness.py",
                "--artifact", artifacts / "fairness",
                "--output", output / "fairness",
                "--warmup-seconds", arguments.warmup_seconds,
                "--sample-seconds", arguments.sample_seconds,
                "--repetitions", arguments.repetitions,
                *quota,
            ], environment)
        elif case in OPEN_LOOP_CASES:
            command([
                sys.executable, "scripts/measure_open_loop.py",
                "--case", case,
                "--artifact", artifacts / "counter",
                "--output", output / "open-loop" / case,
                "--warmup-seconds", arguments.warmup_seconds,
                "--sample-seconds", arguments.sample_seconds,
                "--repetitions", arguments.repetitions,
                *quota,
            ], environment)
        else:
            raise ValueError(f"unknown soak case: {case}")


def run_reliability(arguments, environment, artifacts, output):
    compare = ["--compare-beam"] if arguments.compare_beam else []
    command([
        sys.executable, "scripts/measure_failure_soak.py",
        "--artifact", artifacts / "failure",
        "--output", output / "failure-soak",
        *compare,
    ], environment)
    command([
        sys.executable, "scripts/measure_recovery_soak.py",
        "--artifact", artifacts / "recovery",
        "--output", output / "recovery-soak",
        *compare,
    ], environment)


def run_locks(arguments, environment, artifacts, output):
    command([
        sys.executable, "scripts/measure_lock_statistics.py",
        "--artifact", artifacts / "counter",
        "--output", output / "lock-statistics",
    ], environment)


def main():
    parser = argparse.ArgumentParser(description="Dedicated 30s/60s bare-metal soak suite")
    parser.add_argument("--output", type=Path, default=ROOT / "target/soak-results")
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--skip-build", action="store_true")
    parser.add_argument("--skip-benchmarks", action="store_true")
    parser.add_argument("--skip-reliability", action="store_true")
    parser.add_argument("--skip-locks", action="store_true")
    parser.add_argument("--compare-beam", action="store_true")
    parser.add_argument("--cases", default="hot-queue,sparse-256,mixed-4k,fairness")
    parser.add_argument("--warmup-seconds", type=int, default=30)
    parser.add_argument("--sample-seconds", type=int, default=60)
    parser.add_argument("--repetitions", type=int, default=5)
    parser.add_argument("--cpu-quota-us", type=int)
    parser.add_argument("--cpu-period-us", type=int, default=10000)
    arguments = parser.parse_args()
    if arguments.warmup_seconds != 30 or arguments.sample_seconds != 60 or arguments.repetitions != 5:
        raise ValueError("bare-metal soak requires 30s warmup, 60s sample, and 5 repetitions")
    environment = dict(os.environ)
    environment["WINGS_PROFILE"] = "release"
    output = arguments.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    artifacts = (arguments.artifacts or output / "artifacts").resolve()
    if arguments.skip_build:
        for _, name in ARTIFACTS:
            if not (artifacts / name).is_dir():
                raise ValueError(f"missing prebuilt artifact: {artifacts / name}")
    else:
        build(environment, artifacts)
    if not arguments.skip_benchmarks:
        run_benchmarks(arguments, environment, artifacts, output)
    if not arguments.skip_reliability:
        run_reliability(arguments, environment, artifacts, output)
    if not arguments.skip_locks:
        run_locks(arguments, environment, artifacts, output)
    reports = sorted(str(path.relative_to(output)) for path in output.rglob("report.json"))
    summary = {
        "warmup_seconds": arguments.warmup_seconds,
        "sample_seconds": arguments.sample_seconds,
        "repetitions": arguments.repetitions,
        "cpu_quota_us": arguments.cpu_quota_us,
        "compare_beam": arguments.compare_beam,
        "reports": reports,
    }
    (output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"soak suite complete: {output}", flush=True)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"Soak suite failed: {error}", file=sys.stderr)
        sys.exit(3)
