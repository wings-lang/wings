#!/usr/bin/env python3
"""Run AddressSanitizer + Rust UB-checks (including cross-ABI AOT execution),
C UBSan on the native port bridge, and ThreadSanitizer on wings-runtime.
"""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parent.parent
ASAN_TARGET_DIR = ROOT / "target" / "sanitizers" / "asan"
TSAN_TARGET_DIR = ROOT / "target" / "sanitizers" / "tsan"

TSAN_FILTERS = [
    "scheduler::requests::cancellation::tests::",
    "scheduler::tests::",
    "scheduler::mailbox::tests::",
    "scheduler::ready::tests::",
    "resources::concurrent_tests::",
    "allocator::tests::",
]

PORT_C_UBSAN_DRIVER = r"""
#include <assert.h>
#include "crates/wings-compiler/src/native/port.c"

static int dispatch(const char *alias, const char *config, const char *method,
                    const unsigned char *data, size_t size) {
    (void)alias;
    (void)config;
    if (strcmp(method, "echo_int") == 0) {
        int64_t v = 0;
        if (!read_int(&data, &size, &v) || size != 0) return 0;
        return integer(v);
    }
    if (strcmp(method, "echo_real") == 0) {
        double d = 0.0;
        if (!parse_real(data, size, &d)) return 0;
        return real(d);
    }
    if (strcmp(method, "echo_buf") == 0) {
        const unsigned char *buf = NULL;
        int len = 0;
        if (!read_buffer(&data, &size, &buf, &len) || size != 0) return 0;
        return reply(buf, (size_t)len);
    }
    if (strcmp(method, "echo_str") == 0) {
        return string_reply("ok");
    }
    return 0;
}

int main(int argc, char **argv) {
    return wings_port(argc, argv);
}
"""


def detect_host_triple(toolchain: str) -> str:
    proc = subprocess.run(
        ["rustc", f"+{toolchain}", "-vV"],
        cwd=ROOT,
        text=True,
        capture_output=True,
        check=True,
    )
    for line in proc.stdout.splitlines():
        if line.startswith("host:"):
            return line.split(":", 1)[1].strip()
    raise RuntimeError(f"failed to detect host triple from rustc +{toolchain} -vV")


def run_step(
    label: str,
    cmd: list[str],
    *,
    env: dict[str, str] | None = None,
    stdin_bytes: bytes | None = None,
    expected_code: int = 0,
) -> subprocess.CompletedProcess:
    print(f"==> {label}", flush=True)
    merged = os.environ.copy()
    if env:
        merged.update(env)
    proc = subprocess.run(
        cmd,
        cwd=ROOT,
        env=merged,
        input=stdin_bytes,
    )
    if proc.returncode != expected_code:
        raise SystemExit(
            f"{label} failed: expected exit {expected_code}, got {proc.returncode}"
        )
    return proc


def ensure_compiler_and_oracle() -> None:
    profile = os.environ.get("WINGS_PROFILE", "debug")
    target = Path(os.environ.get("WINGS_TARGET_DIR", ROOT / "target"))
    compiler = target / profile / "wings"
    oracle = target / profile / "examples" / "ir_oracle"
    if compiler.is_file() and oracle.is_file():
        return
    flags = ["--release"] if profile == "release" else []
    run_step(
        "build wings compiler & ir_oracle (host)",
        [
            "cargo",
            "build",
            "--locked",
            *flags,
            "-p",
            "wings-compiler",
            "--bin",
            "wings",
            "--example",
            "ir_oracle",
        ],
    )


def frame(method: bytes, payload: bytes) -> bytes:
    body = method + b"\x00" + payload
    return struct.pack(">I", len(body)) + body


def run_port_c_ubsan() -> None:
    compiler = shutil.which("clang") or shutil.which("cc")
    if compiler is None:
        print("==> skipping port.c C UBSan (no clang/cc found)", flush=True)
        return
    with tempfile.TemporaryDirectory(prefix="wings-port-ubsan-") as tmp:
        tmp_dir = Path(tmp)
        driver_c = tmp_dir / "port_ubsan_driver.c"
        driver_bin = tmp_dir / "port_ubsan_driver"
        driver_c.write_text(PORT_C_UBSAN_DRIVER)
        run_step(
            f"compile port.c with {Path(compiler).name} ASan+UBSan",
            [
                compiler,
                "-std=c11",
                "-O1",
                "-g",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-fsanitize=address,undefined",
                "-fno-sanitize-recover=all",
                f"-I{ROOT}",
                str(driver_c),
                "-o",
                str(driver_bin),
                "-lm",
            ],
        )
        valid_stream = b"".join(
            [
                frame(b"echo_int", struct.pack(">q", -(1 << 63))),
                frame(b"echo_int", struct.pack(">q", (1 << 63) - 1)),
                frame(b"echo_real", b"-123.456e-2"),
                frame(b"echo_buf", struct.pack(">q", 5) + b"hello\x00"),
                frame(b"echo_str", b""),
            ]
        )
        ubsan_env = {
            "ASAN_OPTIONS": "detect_leaks=0:abort_on_error=1:halt_on_error=1",
            "UBSAN_OPTIONS": "print_stacktrace=1:halt_on_error=1",
        }
        run_step(
            "run port.c ASan+UBSan valid frames",
            [str(driver_bin), "--wings-native-port", "a", "cfg"],
            env=ubsan_env,
            stdin_bytes=valid_stream,
            expected_code=0,
        )
        # Adversarial malformed inputs must fail closed (exit 1) without UB.
        for label, bad in [
            ("zero length header", b"\x00\x00\x00\x00"),
            ("oversized frame header", struct.pack(">I", 0xFF00_0001)),
            ("high-bit length header", struct.pack(">I", 0x8000_0001)),
            ("missing NUL terminator", struct.pack(">I", 4) + b"abcd"),
            ("truncated int payload", frame(b"echo_int", b"\x01\x02")),
            ("negative buffer len", frame(b"echo_buf", struct.pack(">q", -1))),
            ("unterminated buffer", frame(b"echo_buf", struct.pack(">q", 3) + b"abcx")),
            ("non-finite real", frame(b"echo_real", b"NaN")),
        ]:
            run_step(
                f"run port.c ASan+UBSan malformed ({label})",
                [str(driver_bin), "--wings-native-port", "a", "cfg"],
                env=ubsan_env,
                stdin_bytes=bad,
                expected_code=1,
            )


def run_asan(toolchain: str, target: str, skip_aot: bool) -> None:
    asan_env = {
        "CARGO_TARGET_DIR": str(ASAN_TARGET_DIR),
        "RUSTFLAGS": "-Zsanitizer=address -Zub-checks=yes",
        "ASAN_OPTIONS": "detect_leaks=0:abort_on_error=1:halt_on_error=1",
    }
    run_step(
        f"ASan + ub-checks: wings-runtime unit tests ({target})",
        [
            "cargo",
            f"+{toolchain}",
            "test",
            "--locked",
            "--target",
            target,
            "-p",
            "wings-runtime",
            "--features",
            "sanitizer",
            "--lib",
        ],
        env=asan_env,
    )
    if not skip_aot:
        ensure_compiler_and_oracle()
        run_step(
            f"ASan + ub-checks: build wings-runtime binary ({target})",
            [
                "cargo",
                f"+{toolchain}",
                "build",
                "--locked",
                "--target",
                target,
                "-p",
                "wings-runtime",
                "--features",
                "sanitizer",
                "--bin",
                "wings-runtime",
            ],
            env=asan_env,
        )
        asan_runtime = ASAN_TARGET_DIR / target / "debug" / "wings-runtime"
        cross_abi_env = {
            "WINGS_RUNTIME_BIN": str(asan_runtime),
            "ASAN_OPTIONS": "detect_leaks=0:abort_on_error=1:halt_on_error=1",
        }
        run_step(
            "ASan + ub-checks cross-ABI: verify_oracle_aot.py (O0/O3 + GC torture)",
            [sys.executable, str(ROOT / "scripts" / "verify_oracle_aot.py")],
            env=cross_abi_env,
        )
        run_step(
            "ASan + ub-checks cross-ABI: verify_reliability_p0.py (AOT + multi-actor)",
            [sys.executable, str(ROOT / "scripts" / "verify_reliability_p0.py")],
            env=cross_abi_env,
        )
    run_port_c_ubsan()


def run_tsan(toolchain: str, target: str) -> None:
    tsan_env = {
        "CARGO_TARGET_DIR": str(TSAN_TARGET_DIR),
        "RUSTFLAGS": "-Zsanitizer=thread",
        "TSAN_OPTIONS": "halt_on_error=1",
    }
    run_step(
        f"TSan: wings-runtime multi-worker & lock-free suites ({target})",
        [
            "cargo",
            f"+{toolchain}",
            "test",
            "--locked",
            "-Zbuild-std=std,panic_abort",
            "--target",
            target,
            "-p",
            "wings-runtime",
            "--lib",
            "--",
            *TSAN_FILTERS,
        ],
        env=tsan_env,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--toolchain",
        default=os.environ.get("WINGS_SANITIZER_TOOLCHAIN", "nightly"),
        help="Rust nightly toolchain with rust-src installed (default: nightly)",
    )
    parser.add_argument(
        "--mode",
        choices=("asan", "tsan", "all"),
        default="all",
        help="Sanitizer mode to run (default: all)",
    )
    parser.add_argument(
        "--target",
        default=None,
        help="Explicit Rust target triple (defaults to host triple)",
    )
    parser.add_argument(
        "--skip-aot",
        action="store_true",
        help="Skip cross-ABI compiled AOT execution under ASan",
    )
    args = parser.parse_args()
    target = args.target or detect_host_triple(args.toolchain)
    if args.mode in ("asan", "all"):
        run_asan(args.toolchain, target, args.skip_aot)
    if args.mode in ("tsan", "all"):
        run_tsan(args.toolchain, target)
    print("sanitizer verification passed", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
