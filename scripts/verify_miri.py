#!/usr/bin/env python3
"""Run Miri across pure-memory and lock-free `wings-runtime` unsafe modules."""

import argparse
import os
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parent.parent

MIRI_FILTERS = [
    "compact_ptr::",
    "lazy_table::",
    "allocator::tests::",
    "control_flag::tests::",
    "scheduler::slot_pool::",
    "scheduler::envelope::payload::pool::tests::",
    "scheduler::timing_wheel::tests::",
    "scheduler::deferred_replies::tests::deferred_ingress_",
    "scheduler::deferred_replies::tests::deferred_replies_keep_",
    "scheduler::deferred_replies::tests::holder_drain_",
    "scheduler::tests::miri_tests::",
    "scheduler::locks::tests::contention_counters",
    "scheduler::locks::tests::lock_counters",
    "scheduler::locks::tests::lock_observation_sampling",
    "scheduler::locks::tests::lock_statistics_concurrent",
    "scheduler::locks::tests::spin_for_tail",
    "scheduler::locks::tests::uncontended_word_lock",
    "scheduler::locks::tests::word_lock_",
    "heap::map_layout_tests::",
    "heap::map_shapes_tests::",
    "heap::gc_tests::",
    "heap::torture_tests::",
    "heap::free_hint_tests::",
    "heap::slot_probe_tests::",
    "heap::charge_tests::",
    "resources::tests::",
]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run wings-runtime Miri suite.")
    parser.add_argument(
        "--toolchain",
        default=os.environ.get("WINGS_MIRI_TOOLCHAIN", "nightly"),
        help="Rustup nightly toolchain with miri and rust-src installed.",
    )
    parser.add_argument(
        "--extra-miri-flags",
        default="",
        help="Additional flags appended to MIRIFLAGS.",
    )
    parser.add_argument(
        "filters",
        nargs="*",
        help="Optional explicit test filter subset (defaults to full Miri suite).",
    )
    args = parser.parse_args(argv)

    env = os.environ.copy()
    base_flags = "-Zmiri-disable-isolation -Zmiri-ignore-leaks"
    extra = args.extra_miri_flags.strip()
    env["MIRIFLAGS"] = f"{base_flags} {extra}".strip() if extra else base_flags

    filters = args.filters or MIRI_FILTERS
    cmd = [
        "cargo",
        f"+{args.toolchain}",
        "miri",
        "test",
        "--locked",
        "-p",
        "wings-runtime",
        "--lib",
        "--",
        *filters,
    ]
    print("+", " ".join(cmd), flush=True)
    result = subprocess.run(cmd, cwd=ROOT, env=env)
    return result.returncode


if __name__ == "__main__":
    raise SystemExit(main())
