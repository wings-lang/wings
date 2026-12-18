#!/usr/bin/env python3
"""Measure HTTP short-request latency alone vs overlaid with CPU-bound requests.

Supports Wings, Bun, Go, Node.js, and BEAM (Erlang/OTP) under a fixed request rate
with `oha`, plus multi-core worker sweeps (1, 2, 4, 8).
"""

import argparse
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

ROOT = Path(__file__).resolve().parent.parent


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_http_ready(port, timeout=10.0):
    deadline = time.monotonic() + timeout
    url = f"http://127.0.0.1:{port}/get"
    while time.monotonic() < deadline:
        try:
            req = urllib.request.Request(
                url, data=b"[]", headers={"Content-Type": "application/json"}, method="POST"
            )
            with urllib.request.urlopen(req, timeout=1.0) as resp:
                if resp.status == 200:
                    return
        except Exception:
            time.sleep(0.05)
    raise RuntimeError(f"server on port {port} did not become ready in {timeout}s")


def run_oha(port, path, body, duration, rate, concurrency):
    cmd = [
        "oha",
        "--no-tui",
        "-j",
        "-z", f"{duration}s",
        "-c", str(concurrency),
        "-m", "POST",
        "-H", "Content-Type: application/json",
        "-d", body,
    ]
    if rate > 0:
        cmd.extend(["-q", str(rate), "--burst-delay", "1s", "--burst-rate", str(rate)])
    cmd.append(f"http://127.0.0.1:{port}/{path}")
    proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
    data = json.loads(proc.stdout)
    status_dist = data.get("statusCodeDistribution", {})
    ok_count = int(status_dist.get("200", 0))
    rejected = int(status_dist.get("503", 0)) + int(status_dist.get("429", 0))
    errors = data.get("errorDistribution", {})
    timeouts = sum(v for k, v in errors.items() if "timed out" in k.lower() or "timeout" in k.lower())
    pcts = data.get("latencyPercentiles", {})
    return {
        "ok": ok_count,
        "rps": round(data.get("summary", {}).get("requestsPerSec", 0.0), 1),
        "p50_ms": round(pcts.get("p50", 0.0) * 1000.0, 3),
        "p99_ms": round(pcts.get("p99", 0.0) * 1000.0, 3),
        "p999_ms": round(pcts.get("p99.9", pcts.get("p99", 0.0)) * 1000.0, 3),
        "rejected": rejected,
        "timeouts": timeouts,
        "errors": sum(errors.values()),
    }


def cpu_background_driver(port, iters, stop_event, result_box, path="cpu"):
    completed = 0
    errors = 0
    url = f"http://127.0.0.1:{port}/{path}"
    body = json.dumps([iters]).encode()
    while not stop_event.is_set():
        try:
            req = urllib.request.Request(
                url, data=body, headers={"Content-Type": "application/json"}, method="POST"
            )
            with urllib.request.urlopen(req, timeout=5.0) as resp:
                if resp.status == 200:
                    completed += 1
                else:
                    errors += 1
        except Exception:
            errors += 1
    result_box["completed"] = completed
    result_box["errors"] = errors


def start_wings(artifact_dir, port, workers, http_mode, entry_instances):
    vm_bin = ROOT / "target" / "release" / "wings-vm"
    cmd = [
        str(vm_bin),
        "serve",
        "--trusted", str(artifact_dir),
        "--http", f"127.0.0.1:{port}",
        "--http-mode", http_mode,
        "--workers", str(workers),
        "--entry-instances", str(entry_instances),
        "--http-route", "workers:CpuWorker:cpu",
        "--route-messages", "256",
        "--messages", "4096",
        "--requests", "4096",
        "--max-steps", "50000000",
    ]
    return subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def start_node_like(runtime_bin, tmp_dir, port):
    script = tmp_dir / "server.mjs"
    script.write_text(
        "import http from 'node:http';\n"
        "let count = 0;\n"
        "function work(n) {\n"
        "  let acc = 0;\n"
        "  for (let i = 0; i < n; i++) acc = (Math.imul(acc, 1103515245) + 12345 + i) & 0x7fffffff;\n"
        "  return acc;\n"
        "}\n"
        "const srv = http.createServer((req, res) => {\n"
        "  let buf = '';\n"
        "  req.on('data', c => buf += c);\n"
        "  req.on('end', () => {\n"
        "    const args = JSON.parse(buf || '[]');\n"
        "    let reply = 0;\n"
        "    if (req.url === '/inc') { count += args[0] || 0; reply = count; }\n"
        "    else if (req.url === '/cpu') { reply = work(args[0] || 0); }\n"
        "    else { reply = count; }\n"
        "    const out = JSON.stringify({ reply });\n"
        "    res.writeHead(200, { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(out) });\n"
        "    res.end(out);\n"
        "  });\n"
        "});\n"
        f"srv.listen({port}, '127.0.0.1');\n"
    )
    return subprocess.Popen([runtime_bin, str(script)], stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def start_go(tmp_dir, port, gomaxprocs):
    src = tmp_dir / "main.go"
    src.write_text(
        "package main\n"
        "import (\"encoding/json\"; \"fmt\"; \"net/http\"; \"sync\")\n"
        "var (mu sync.Mutex; count int64)\n"
        "func work(n int64) int64 {\n"
        "  var acc int64\n"
        "  for i := int64(0); i < n; i++ { acc = (acc*1103515245 + 12345 + i) & 0x7fffffff }\n"
        "  return acc\n"
        "}\n"
        "func main() {\n"
        "  http.HandleFunc(\"/\", func(w http.ResponseWriter, r *http.Request) {\n"
        "    var args []int64\n"
        "    _ = json.NewDecoder(r.Body).Decode(&args)\n"
        "    var reply int64\n"
        "    switch r.URL.Path {\n"
        "    case \"/inc\": mu.Lock(); count += args[0]; reply = count; mu.Unlock()\n"
        "    case \"/cpu\": reply = work(args[0])\n"
        "    default: mu.Lock(); reply = count; mu.Unlock()\n"
        "    }\n"
        "    w.Header().Set(\"Content-Type\", \"application/json\")\n"
        "    fmt.Fprintf(w, `{\"reply\":%d}`, reply)\n"
        "  })\n"
        f"  _ = http.ListenAndServe(\"127.0.0.1:{port}\", nil)\n"
        "}\n"
    )
    bin_path = tmp_dir / "go-mixed"
    subprocess.run(["go", "build", "-o", str(bin_path), str(src)], check=True)
    env = os.environ.copy()
    env["GOMAXPROCS"] = str(gomaxprocs)
    return subprocess.Popen([str(bin_path)], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def start_beam(tmp_dir, port, workers):
    script = tmp_dir / "mixed_http.escript"
    script.write_text(
        "#!/usr/bin/env escript\n"
        "main([PortStr]) ->\n"
        "  Port = list_to_integer(PortStr),\n"
        "  Counter = spawn(fun() -> counter_loop(0) end),\n"
        "  {ok, LSock} = gen_tcp:listen(Port, [binary, {packet, raw}, {active, false}, {reuseaddr, true}, {nodelay, true}]),\n"
        "  accept_loop(LSock, Counter).\n"
        "counter_loop(N) ->\n"
        "  receive\n"
        "    {inc, By, From} -> N1 = N + By, From ! {ok, N1}, counter_loop(N1);\n"
        "    {get, From} -> From ! {ok, N}, counter_loop(N)\n"
        "  end.\n"
        "work(0, Acc) -> Acc;\n"
        "work(N, Acc) -> work(N - 1, (Acc * 1103515245 + 12345 + N) band 2147483647).\n"
        "accept_loop(LSock, Counter) ->\n"
        "  {ok, Sock} = gen_tcp:accept(LSock),\n"
        "  spawn(fun() -> conn_loop(Sock, Counter, <<>>) end),\n"
        "  accept_loop(LSock, Counter).\n"
        "conn_loop(Sock, Counter, Buf) ->\n"
        "  case binary:match(Buf, <<\"\\r\\n\\r\\n\">>) of\n"
        "    nomatch ->\n"
        "      case gen_tcp:recv(Sock, 0) of\n"
        "        {ok, Data} -> conn_loop(Sock, Counter, <<Buf/binary, Data/binary>>);\n"
        "        _ -> gen_tcp:close(Sock)\n"
        "      end;\n"
        "    {Pos, 4} ->\n"
        "      Head = binary:part(Buf, 0, Pos),\n"
        "      Rest = binary:part(Buf, Pos + 4, byte_size(Buf) - Pos - 4),\n"
        "      CL = parse_cl(binary:split(Head, <<\"\\r\\n\">>, [global])),\n"
        "      case read_exact(Sock, Rest, CL) of\n"
        "        {ok, Body, Tail} ->\n"
        "          Reply = dispatch(Head, Body, Counter),\n"
        "          Json = iolist_to_binary(io_lib:format(\"{\\\"reply\\\":~B}\", [Reply])),\n"
        "          Resp = [<<\"HTTP/1.1 200 OK\\r\\nContent-Type: application/json\\r\\nContent-Length: \">>, integer_to_binary(byte_size(Json)), <<\"\\r\\n\\r\\n\">>, Json],\n"
        "          ok = gen_tcp:send(Sock, Resp),\n"
        "          conn_loop(Sock, Counter, Tail);\n"
        "        _ -> gen_tcp:close(Sock)\n"
        "      end\n"
        "  end.\n"
        "parse_cl([]) -> 0;\n"
        "parse_cl([H | T]) ->\n"
        "  case string:prefix(string:lowercase(binary_to_list(H)), \"content-length:\") of\n"
        "    nomatch -> parse_cl(T);\n"
        "    V -> list_to_integer(string:trim(V))\n"
        "  end.\n"
        "read_exact(_Sock, Buf, CL) when byte_size(Buf) >= CL ->\n"
        "  {ok, binary:part(Buf, 0, CL), binary:part(Buf, CL, byte_size(Buf) - CL)};\n"
        "read_exact(Sock, Buf, CL) ->\n"
        "  case gen_tcp:recv(Sock, 0) of\n"
        "    {ok, Data} -> read_exact(Sock, <<Buf/binary, Data/binary>>, CL);\n"
        "    Err -> Err\n"
        "  end.\n"
        "parse_arg(Body) ->\n"
        "  S = string:trim(binary_to_list(Body), both, \"[] \\t\\r\\n\"),\n"
        "  case S of \"\" -> 0; _ -> list_to_integer(S) end.\n"
        "dispatch(Head, Body, Counter) ->\n"
        "  Arg = parse_arg(Body),\n"
        "  case binary:match(Head, <<\"/cpu\">>) of\n"
        "    nomatch ->\n"
        "      case binary:match(Head, <<\"/inc\">>) of\n"
        "        nomatch -> Counter ! {get, self()}, receive {ok, V} -> V end;\n"
        "        _ -> Counter ! {inc, Arg, self()}, receive {ok, V} -> V end\n"
        "      end;\n"
        "    _ -> work(Arg, 0)\n"
        "  end.\n"
    )
    env = os.environ.copy()
    env["ERL_FLAGS"] = f"+S {workers}:{workers}"
    return subprocess.Popen(
        ["escript", str(script), str(port)],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )


def measure_runtime(name, proc, port, args, cpu_path="cpu", init_wings=False):
    try:
        wait_http_ready(port)
        if init_wings:
            req = urllib.request.Request(
                f"http://127.0.0.1:{port}/init",
                data=b"[]",
                headers={"Content-Type": "application/json"},
                method="POST",
            )
            with urllib.request.urlopen(req, timeout=3.0) as resp:
                assert resp.status == 200
        # Warmup
        run_oha(port, "inc", "[1]", 1, args.rate, args.concurrency)
        alone = run_oha(port, "inc", "[1]", args.seconds, args.rate, args.concurrency)

        stop = threading.Event()
        cpu_boxes = []
        threads = []
        t0 = time.monotonic()
        for _ in range(args.cpu_clients):
            box = {}
            cpu_boxes.append(box)
            th = threading.Thread(
                target=cpu_background_driver,
                args=(port, args.cpu_iters, stop, box, cpu_path),
                daemon=True,
            )
            th.start()
            threads.append(th)
        time.sleep(0.2)
        mixed = run_oha(port, "inc", "[1]", args.seconds, args.rate, args.concurrency)
        stop.set()
        for th in threads:
            th.join(timeout=6.0)
        elapsed = max(0.001, time.monotonic() - t0)
        cpu_ok = sum(b.get("completed", 0) for b in cpu_boxes)
        return {
            "runtime": name,
            "alone": alone,
            "mixed": mixed,
            "cpu_completed": cpu_ok,
            "cpu_rate_per_s": round(cpu_ok / elapsed, 2),
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runtimes", nargs="+", default=["wings", "bun", "go", "node", "beam"],
                        choices=["wings", "bun", "go", "node", "beam"])
    parser.add_argument("--workers", type=int, default=2)
    parser.add_argument("--sweep-workers", nargs="*", type=int, default=None,
                        help="Optional multi-core worker counts to sweep, e.g. 1 2 4 8")
    parser.add_argument("--http-mode", choices=["split", "local"], default="split")
    parser.add_argument("--entry-instances", type=int, default=2)
    parser.add_argument("--seconds", type=int, default=3)
    parser.add_argument("--rate", type=int, default=5000)
    parser.add_argument("--concurrency", type=int, default=16)
    parser.add_argument("--cpu-clients", type=int, default=1)
    parser.add_argument("--cpu-iters", type=int, default=200000)
    args = parser.parse_args()

    if not shutil.which("oha"):
        print("oha is required on PATH", file=sys.stderr)
        sys.exit(2)

    results = []
    with tempfile.TemporaryDirectory(prefix="wings-mixed-http-") as tmp:
        tmp_dir = Path(tmp)
        artifact = tmp_dir / "mixed-http"
        if "wings" in args.runtimes:
            wings_bin = ROOT / "target" / "release" / "wings"
            subprocess.run(
                [str(wings_bin), "build-app", str(ROOT / "examples" / "mixed-http.wings"), "-o", str(artifact)],
                check=True,
                capture_output=True,
            )
        worker_list = args.sweep_workers if args.sweep_workers else [args.workers]
        for workers in worker_list:
            for rt in args.runtimes:
                port = free_port()
                cpu_path = "cpu"
                init_wings = False
                if rt == "wings":
                    entries = 1
                    proc = start_wings(artifact, port, workers, args.http_mode, entries)
                    label = f"wings({args.http_mode},w={workers},e={entries})"
                    cpu_path = "workers/1/cpu"
                    init_wings = True
                elif rt == "bun":
                    proc = start_node_like("bun", tmp_dir, port)
                    label = f"bun(w={workers})"
                elif rt == "node":
                    proc = start_node_like("node", tmp_dir, port)
                    label = f"node(w={workers})"
                elif rt == "go":
                    proc = start_go(tmp_dir, port, workers)
                    label = f"go(p={workers})"
                elif rt == "beam":
                    proc = start_beam(tmp_dir, port, workers)
                    label = f"beam(+S={workers})"
                results.append(measure_runtime(label, proc, port, args, cpu_path=cpu_path, init_wings=init_wings))
    print(json.dumps({"params": vars(args), "results": results}, indent=2))


if __name__ == "__main__":
    main()
