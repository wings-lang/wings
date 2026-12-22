from contextlib import closing, contextmanager
from http.client import HTTPConnection
import json
from pathlib import Path
import select
import statistics
import subprocess
import tempfile
import time

import psutil

import aot_support as aot
from verify_http import post


SOURCES = aot.ROOT / "scripts/runtimes"
RELEASE = aot.TARGET / "release"
MIB = 1024 * 1024


@contextmanager
def fixture(command):
    with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          start_new_session=True, preexec_fn=lambda: aot.limit_child(90)) as child:
        try:
            yield child
        except Exception as error:
            if child.poll() is not None:
                raise RuntimeError(f"{command} exited with {child.returncode}: {child.stderr.read(4096)!r}") from error
            raise
        finally:
            if child.returncode is None:
                aot.kill_group(child)
            child.wait(timeout=5)


def load(address, seconds, server):
    command = ["oha", "--no-tui", "-j", "--http-version", "1.1", "-c", "16", "-w", "-z", f"{seconds}s",
               "-t", "2s", "-m", "POST", "-T", "application/json", "-d", "[1]", f"http://{address}/inc"]
    peak = 0
    deadline = time.monotonic() + seconds + 5
    with fixture(command) as client:
        while time.monotonic() < deadline:
            peak = max(peak, server.memory_info().rss)
            try:
                output, errors = client.communicate(timeout=0.01)
                break
            except subprocess.TimeoutExpired:
                continue
        else:
            raise TimeoutError(command)
        if client.returncode:
            raise RuntimeError(errors)
    result = json.loads(output)
    statuses = result["statusCodeDistribution"]
    if set(statuses) != {"200"} or not statuses["200"] or result["errorDistribution"]:
        raise ValueError((statuses, result["errorDistribution"]))
    return statuses["200"], result, peak


def measure_http(command):
    with fixture(command) as child:
        address = aot.tcp_ready(child)["listening"].removeprefix("http://")
        server = psutil.Process(child.pid)
        idle = server.memory_info().rss
        warmup, _, _ = load(address, 1, server)
        requests, result, peak = load(address, 3, server)
        with closing(HTTPConnection(address, timeout=2)) as client:
            count = post(client, "/inc", [0])
        if count != warmup + requests:
            raise ValueError(f"{command}: expected {warmup + requests} increments, got {count}")
    latency = result["latencyPercentiles"]
    return dict(rps=result["summary"]["requestsPerSec"], p50_ms=latency["p50"] * 1000,
                p99_ms=latency["p99"] * 1000, idle_mib=idle / MIB, peak_mib=peak / MIB)


def measure_memory(name, command):
    if name == "Wings":
        result = json.loads(aot.command(command).stdout)
        if result["actors"] != 100000 or not result["resources_released"]:
            raise ValueError(result)
        return result["created_rss_bytes"] / MIB
    with fixture(command) as child:
        if not select.select([child.stdout], [], [], 10)[0] or child.stdout.readline().strip() != b"100000":
            raise RuntimeError(f"{name} failed to create 100,000 counters")
        return psutil.Process(child.pid).memory_info().rss / MIB


def prepare(directory):
    artifact = directory / "counter"
    aot.command([RELEASE / "wings", "build", "examples/counter.wings", "-o", artifact])
    aot.command(["go", "build", "-o", directory / "go-counter", SOURCES / "counter.go"], timeout=60)
    aot.command(["erlc", "-o", directory, SOURCES / "counter.erl"])
    commands = {
        "Wings": ([RELEASE / "wings-runtime", "serve", "--trusted", artifact, "--http", "127.0.0.1:0",
                   "--http-mode", "local", "--rpc", "inc", "--workers", "1"],
                  [RELEASE / "examples/scheduler_sparse", "--trusted", artifact, "100000"]),
    }
    for name, program in {
        "Bun": ["bun", SOURCES / "counter.mjs"],
        "Go": [directory / "go-counter"],
        "Node.js": ["node", SOURCES / "counter.mjs"],
        "BEAM": ["erl", "-noshell", "-pa", directory, "-s", "counter"],
    }.items():
        commands[name] = (program + ["http"], program + ["memory"])
    return commands


def main():
    with tempfile.TemporaryDirectory(dir=aot.TARGET) as directory:
        commands = prepare(Path(directory))
        order = list(commands)
        samples = {name: [] for name in order}
        for cycle in range(len(order)):
            for name in order[cycle:] + order[:cycle]:
                http, memory = commands[name]
                sample = measure_http(http)
                sample["counters_mib"] = measure_memory(name, memory)
                samples[name].append(sample)
                print(json.dumps(dict(round=cycle + 1, runtime=name, **sample)), flush=True)
        for name, rows in samples.items():
            medians = {key: statistics.median(row[key] for row in rows) for key in rows[0]}
            print(json.dumps(dict(runtime=name, medians=medians)))


if __name__ == "__main__":
    main()
