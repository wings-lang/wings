"""Build profile-guided-optimized release binaries.

Three phases, each in an isolated target directory so the shared cargo cache
is not invalidated:

1. instrumented build (`-Cprofile-generate`) of wings-runtime/wings
2. training: drive the instrumented runtime with representative workloads —
   actor message churn, allocation/GC pressure, HTTP ingress, timers,
   cross-actor ask/reply traffic and async host I/O
3. optimized build (`-Cprofile-use`) with the merged profile

The optimized binaries land in `--output` (default `target/pgo-dist`). Usage:

    python3 scripts/build_pgo.py [--train-seconds N] [--output DIR]
"""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from http.client import HTTPConnection

ROOT = Path(__file__).resolve().parent.parent

STUB_PORT = 18231
STUB_SOURCE = (
    "from http.server import BaseHTTPRequestHandler, HTTPServer\n"
    "class H(BaseHTTPRequestHandler):\n"
    "    def log_message(self, *a): pass\n"
    "    def do_GET(self):\n"
    "        body = b'{\\\"pong\\\": true}'\n"
    "        self.send_response(200)\n"
    "        self.send_header('Content-Length', str(len(body)))\n"
    "        self.end_headers()\n"
    "        self.wfile.write(body)\n"
    f"HTTPServer(('127.0.0.1', {STUB_PORT}), H).serve_forever()\n"
)


def llvm_profdata():
    verbose = subprocess.run(
        ["rustc", "-vV"], capture_output=True, text=True, check=True
    ).stdout.splitlines()
    host = next(line.split()[-1] for line in verbose if line.startswith("host:"))
    release = next(line.split(None, 1)[1].split()[0] for line in verbose if line.startswith("release:"))
    # The profdata format version tracks the toolchain's LLVM, so the reader
    # must come from the exact toolchain that produced the profiles.
    exact = Path.home() / ".rustup/toolchains" / f"{release}-{host}" / "lib/rustlib" / host / "bin/llvm-profdata"
    if exact.is_file():
        return exact
    raise ValueError(
        f"llvm-profdata missing for the active toolchain {release}-{host}; "
        "run: rustup component add llvm-tools"
    )


def cargo_build(target_dir, rustflags, jobs=None, examples=False):
    env = dict(os.environ)
    env["RUSTFLAGS"] = rustflags
    env["CARGO_TARGET_DIR"] = str(target_dir)
    command = ["cargo", "build", "--release", "--locked", "-p", "wings-compiler", "-p", "wings-runtime", "--bins",
               "--example", "wings_runtime"]
    if examples:
        command.extend(["--example", "mvp_runtime"])
    if jobs:
        command.extend(["-j", str(jobs)])
    subprocess.run(command, cwd=ROOT, env=env, check=True)
    return target_dir / "release"


def write_workload_source(parent):
    source = parent / "workload.wings"
    source.write_text(r'''
actor Workload {
  state pending = false
  on echo(value: int) -> int { value }

  on churn(rounds: int) -> int {
    var acc = 0
    var i = 0
    while i < rounds {
      let s = f"allocation-churn-{i}-padding-padding-padding"
      acc = acc + s.len()
      i += 1
    }
    acc
  }

  on ask_self(rounds: int) -> int {
    var i = 0
    while i < rounds {
      self.ask(echo(i), timeout: 1000ms, then: done)
      i += 1
    }
    i
  }

  on timer_case {
    self.send_after(20ms, fired)
  }

  on tcp_case(endpoint: str) -> int {
    if pending { return 0 }
    pending = true
    let address = endpoint.bytes()
    let header = bytes::fill(10, 0).set(1, 1).set_i64(2, address.len())
    let packet = header + address + b"GET /ping HTTP/1.0\r\nHost: localhost\r\n\r\n"
    hostcall_async("io.tcp", packet, 2000ms, then: io_done)
    1
  }

  on reply io_done(id: req, res: Reply<bytes>) { pending = false }

  on fired {}

  on reply done(id: req, res: Reply<int>) {}
}
''')
    return source


def train(runtime, compiler, artifact_parent, seconds):
    """Drive the instrumented binaries through representative runtime paths."""
    artifact = artifact_parent / "workload"
    subprocess.run([compiler, "build", artifact_parent / "workload.wings", "-o", artifact], check=True,
                   capture_output=True)

    # Phase 1: stdio JSON-RPC — message passing, allocation churn, ask/reply,
    # timers, actor invocation scheduling.
    deadline = time.monotonic() + max(4, seconds * 2 // 3)
    proc = subprocess.Popen(
        [runtime, "serve", "--trusted", artifact, "--workers", "4", "--host-io", "io.tcp"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    counter = 0
    while time.monotonic() < deadline:
        proc.stdin.write('{"message":"echo","args":[%d]}\n' % counter)
        proc.stdin.write('{"message":"churn","args":[200]}\n')
        proc.stdin.write('{"message":"timer_case","args":[]}\n')
        if counter % 20 == 0:
            proc.stdin.write('{"message":"ask_self","args":[8]}\n')
        proc.stdin.flush()
        for _ in range(3 + (1 if counter % 20 == 0 else 0)):
            proc.stdout.readline()
        counter += 1
    proc.stdin.close()
    proc.wait(timeout=15)

    probe = artifact_parent / "probe"
    subprocess.run([compiler, "build", ROOT / "examples/ingress-probe.wings", "-o", probe], check=True,
                   capture_output=True)
    server = subprocess.Popen(
        [runtime, "serve", "--trusted", probe, "--workers", "2",
         "--http", "127.0.0.1:0", "--http-route", "lookup:Probe:bump,read"],
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    port = None
    for line in server.stdout:
        if "http://" in line:
            port = int(line.split("http://127.0.0.1:")[1].split()[0].rstrip('"}'))
            break
    if port is None:
        server.kill()
        raise ValueError("HTTP training server did not report a port")

    setup = HTTPConnection("127.0.0.1", port, timeout=5)
    setup.request("POST", "/occupy", "[]", {"Content-Type": "application/json"})
    if json.loads(setup.getresponse().read()) != {"reply": 1}:
        server.terminate()
        server.wait(timeout=10)
        raise ValueError("failed to initialize HTTP training actor")
    setup.close()

    def http_client(worker):
        connection = HTTPConnection("127.0.0.1", port, timeout=5)
        end = time.monotonic() + max(3, seconds // 3)
        sequence = worker * 1000
        while time.monotonic() < end:
            for path, body in (
                ("/lookup/1/bump", json.dumps([sequence])),
                ("/lookup/1/read", "[]"),
                ("/next", "[]"),
            ):
                try:
                    connection.request("POST", path, body, {"Content-Type": "application/json"})
                    connection.getresponse().read()
                except OSError:
                    return
            sequence += 1
        connection.close()

    threads = [threading.Thread(target=http_client, args=(worker,)) for worker in range(4)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    server.terminate()
    server.wait(timeout=10)

    upstream = subprocess.Popen(
        [sys.executable, "-c", STUB_SOURCE],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for attempt in range(50):
        try:
            HTTPConnection("127.0.0.1", STUB_PORT, timeout=1).request("GET", "/ping")
            break
        except OSError:
            time.sleep(0.1)
    io_proc = subprocess.Popen(
        [runtime, "serve", "--trusted", artifact, "--workers", "2", "--host-io", "io.tcp"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    end = time.monotonic() + max(3, seconds // 3)
    endpoint = f"127.0.0.1:{STUB_PORT}"
    while time.monotonic() < end:
        io_proc.stdin.write(json.dumps({"message": "tcp_case", "args": [endpoint]}) + "\n")
        io_proc.stdin.write('{"message":"churn","args":[100]}\n')
        io_proc.stdin.flush()
        io_proc.stdout.readline()
        io_proc.stdout.readline()
    io_proc.stdin.close()
    io_proc.wait(timeout=15)
    upstream.terminate()
    upstream.wait(timeout=5)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=ROOT / "target/pgo-dist",
                        help="target-directory layout root; binaries land in <output>/release")
    parser.add_argument("--train-seconds", type=int, default=30)
    arguments = parser.parse_args()

    profdata = llvm_profdata()
    instrumented_dir = ROOT / "target/pgo-instrumented"
    optimized_dir = ROOT / "target/pgo-optimized"
    profiles = instrumented_dir / "profiles"
    for directory in (instrumented_dir, optimized_dir):
        if directory.exists():
            shutil.rmtree(directory)
    profiles.mkdir(parents=True)

    print("==> building instrumented binaries")
    instrumented = cargo_build(instrumented_dir, f"-Cprofile-generate={profiles}")
    runtime = instrumented / "wings-runtime"
    compiler = instrumented / "wings"

    print(f"==> training for ~{arguments.train_seconds}s of representative traffic")
    with tempfile.TemporaryDirectory(prefix="wings-pgo-train-") as temporary:
        parent = Path(temporary)
        write_workload_source(parent)
        train(runtime, compiler, parent, arguments.train_seconds)

    raw_profiles = list(profiles.glob("**/*.profraw"))
    if not raw_profiles:
        raise ValueError("training produced no profiles")
    merged = profiles / "merged.profdata"
    subprocess.run([profdata, "merge", "-o", merged, *raw_profiles], check=True)
    print(f"==> merged {len(raw_profiles)} profiles")

    print("==> building PGO-optimized binaries")
    optimized = cargo_build(optimized_dir, f"-Cprofile-use={merged} -Cllvm-args=-pgo-warn-missing-function", examples=True)
    # Mirror a cargo target-directory layout (<output>/release[/examples]) so
    # verify_smoke.py --target-dir consumes the distribution unchanged.
    release_out = arguments.output / "release"
    examples_out = release_out / "examples"
    examples_out.mkdir(parents=True, exist_ok=True)
    for binary in ("wings-runtime", "wings"):
        shutil.copy2(optimized / binary, release_out / binary)
    for example in ("libwings_runtime.a", "mvp_runtime"):
        source = optimized / "examples" / example
        if source.is_file():
            # build-exe looks for the runtime archive beside wings and
            # in its examples/ subdirectory; shipping it under examples/ means
            # standalone applications built from this distribution are PGO'd too.
            shutil.copy2(source, examples_out / example)
    sizes = {binary: (release_out / binary).stat().st_size // 1024 for binary in ("wings-runtime", "wings")}
    print(f"PGO distribution in {release_out}: wings-runtime {sizes['wings-runtime']} KiB, wings {sizes['wings']} KiB")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        raise SystemExit(str(error)) from error
