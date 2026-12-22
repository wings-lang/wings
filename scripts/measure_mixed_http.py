#!/usr/bin/env python3
"""Measure HTTP short-request latency alone vs overlaid with CPU-bound requests.

Supports two distinct modes:
- Isolation: single-counter `/inc` alone vs overlaid with background CPU work.
- Scaling: multiple independent `CpuWorker` actors routed by worker ID across
  worker counts (e.g., 1, 2, 4, 8) with aligned measurement windows, response
  verification, per-thread CPU sampling, and speedup relative to 1 worker.

Supports Wings, Bun, Go, Node.js, and BEAM (Erlang/OTP) under a fixed request
rate with an independent short-request client process.
"""

import argparse
from collections import Counter
from concurrent.futures import ProcessPoolExecutor, ThreadPoolExecutor
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import urllib.request

from measure_thread_cpu import cpu_delta_ms, thread_times
from mixed_clients import cpu_client, short_clients

ROOT = Path(__file__).resolve().parent.parent


def expected_work_result(iters: int) -> int:
    acc = 0
    for i in range(iters):
        acc = (acc * 1103515245 + 12345 + i) & 0x7FFFFFFF
    return acc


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


def parse_cpu_list(spec):
    if not spec:
        return None
    cpus = set()
    for part in spec.split(","):
        part = part.strip()
        if not part:
            continue
        if "-" in part:
            lo_s, hi_s = part.split("-", 1)
            lo, hi = int(lo_s), int(hi_s)
            if lo < 0 or hi < lo:
                raise ValueError(f"invalid CPU range: {part}")
            cpus.update(range(lo, hi + 1))
        else:
            val = int(part)
            if val < 0:
                raise ValueError(f"invalid CPU id: {part}")
            cpus.add(val)
    return sorted(cpus) if cpus else None


def apply_affinity(cpus):
    if cpus and hasattr(os, "sched_setaffinity"):
        os.sched_setaffinity(0, set(cpus))


def wrap_server_command(cmd, server_cpus=None, cpu_quota=None):
    prefix = []
    if cpu_quota:
        prefix.extend([
            "systemd-run", "--quiet", "--scope", "--user",
            "-p", f"CPUQuota={cpu_quota}", "--",
        ])
    if server_cpus and hasattr(os, "sched_setaffinity"):
        spec = ",".join(str(c) for c in server_cpus)
        prefix.extend(["taskset", "-c", spec])
    return prefix + cmd


def start_wings(artifact_dir, port, workers, http_mode, cpu_actors, server_cpus=None, cpu_quota=None):
    runtime_bin = ROOT / "target" / "release" / "wings-runtime"
    cmd = wrap_server_command([
        str(runtime_bin),
        "serve",
        "--trusted", str(artifact_dir),
        "--http", f"127.0.0.1:{port}",
        "--http-mode", http_mode,
        "--workers", str(workers),
        "--actors", str(max(256, cpu_actors + 32)),
        "--http-route", "workers:CpuWorker:cpu",
        "--rpc", "init,inc,get",
        "--route-messages", "256",
        "--messages", "4096",
        "--requests", "4096",
        "--max-steps", "50000000",
    ], server_cpus=server_cpus, cpu_quota=cpu_quota)
    return subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def start_node_like(runtime_bin, tmp_dir, port, server_cpus=None, cpu_quota=None):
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
        "    else if (req.url === '/cpu' || (req.url && req.url.endsWith('/cpu'))) { reply = work(args[0] || 0); }\n"
        "    else { reply = count; }\n"
        "    const out = JSON.stringify({ reply });\n"
        "    res.writeHead(200, { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(out) });\n"
        "    res.end(out);\n"
        "  });\n"
        "});\n"
        f"srv.listen({port}, '127.0.0.1');\n"
    )
    cmd = wrap_server_command([runtime_bin, str(script)], server_cpus=server_cpus, cpu_quota=cpu_quota)
    return subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def start_go(tmp_dir, port, gomaxprocs, server_cpus=None, cpu_quota=None):
    src = tmp_dir / "main.go"
    src.write_text(
        "package main\n"
        "import (\"encoding/json\"; \"fmt\"; \"net/http\"; \"strings\"; \"sync\")\n"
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
        "    if r.URL.Path == \"/inc\" {\n"
        "      mu.Lock(); count += args[0]; reply = count; mu.Unlock()\n"
        "    } else if r.URL.Path == \"/cpu\" || strings.HasSuffix(r.URL.Path, \"/cpu\") {\n"
        "      reply = work(args[0])\n"
        "    } else {\n"
        "      mu.Lock(); reply = count; mu.Unlock()\n"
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
    cmd = wrap_server_command([str(bin_path)], server_cpus=server_cpus, cpu_quota=cpu_quota)
    return subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def start_beam(tmp_dir, port, workers, server_cpus=None, cpu_quota=None):
    script = tmp_dir / "mixed_http.escript"
    script.write_text(
        "#!/usr/bin/env escript\n"
        "-mode(compile).\n"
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
        "work(I, N, Acc) when I >= N -> Acc;\n"
        "work(I, N, Acc) -> work(I + 1, N, (Acc * 1103515245 + 12345 + I) band 2147483647).\n"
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
        "    _ -> work(0, Arg, 0)\n"
        "  end.\n"
    )
    env = os.environ.copy()
    env["ERL_FLAGS"] = f"+S {workers}:{workers}"
    cmd = wrap_server_command(
        ["escript", str(script), str(port)],
        server_cpus=server_cpus,
        cpu_quota=cpu_quota,
    )
    return subprocess.Popen(
        cmd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )


def verify_cpu_response(port, path, iters, expected_reply):
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/{path}",
        data=json.dumps([iters]).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=5.0) as resp:
        assert resp.status == 200, f"expected 200 from /{path}, got {resp.status}"
        payload = json.loads(resp.read())
        actual = payload.get("reply")
        assert actual == expected_reply, (
            f"CPU result mismatch on /{path}: expected {expected_reply}, got {actual}"
        )


def verify_counter_response(port):
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/get",
        data=b"[]",
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=5.0) as resp:
        assert resp.status == 200
        payload = json.loads(resp.read())
        assert isinstance(payload.get("reply"), int), payload
        return payload["reply"]


def measure_runtime(
    name,
    runtime_key,
    workers,
    proc,
    port,
    args,
    cpu_paths,
    expected_reply,
    init_wings=False,
    cpu_actors=1,
):
    try:
        wait_http_ready(port)
        if init_wings:
            req = urllib.request.Request(
                f"http://127.0.0.1:{port}/init",
                data=json.dumps([cpu_actors]).encode(),
                headers={"Content-Type": "application/json"},
                method="POST",
            )
            with urllib.request.urlopen(req, timeout=5.0) as resp:
                assert resp.status == 200
                body = json.loads(resp.read())
                assert body.get("reply") == cpu_actors, body

        for path in cpu_paths:
            verify_cpu_response(port, path, args.cpu_iters, expected_reply)
        alone = None
        mixed = None
        counts = Counter()
        warmup = args.warmup_seconds
        init_client_pool = (apply_affinity, (args.client_cpus_parsed,)) if args.client_cpus_parsed else (None, ())
        with ProcessPoolExecutor(
            1,
            initializer=init_client_pool[0],
            initargs=init_client_pool[1],
        ) as short, ThreadPoolExecutor(args.cpu_clients) as background:
            if not args.cpu_only:
                short.submit(verify_counter_response, port).result()
                initial = verify_counter_response(port)
                start = time.monotonic() + 0.3 + warmup
                alone = short.submit(
                    short_clients, port, args.rate, args.concurrency,
                    start, start + args.seconds, initial, warmup,
                ).result()
                alone['counter_delta'] = verify_counter_response(port) - initial
            initial = verify_counter_response(port)
            start = time.monotonic() + 0.3 + warmup
            end = start + args.seconds
            if not args.cpu_only:
                foreground = short.submit(
                    short_clients, port, args.rate, args.concurrency,
                    start, end, initial, warmup,
                )
            clients = [
                background.submit(
                    cpu_client, port, cpu_paths[idx % len(cpu_paths)],
                    args.cpu_iters, expected_reply, start, end, start,
                )
                for idx in range(args.cpu_clients)
            ]
            time.sleep(max(0, start - time.monotonic()))
            before = thread_times(proc.pid)
            time.sleep(max(0, end - time.monotonic()))
            after = thread_times(proc.pid)
            for client in clients:
                counts.update(client.result())
            if not args.cpu_only:
                mixed = foreground.result()
                mixed['counter_delta'] = verify_counter_response(port) - initial
        valid = counts['mismatches'] == 0 and all(
            result['mismatches'] == 0
            and result['counter_delta'] == result['warmup_ok'] + result['ok'] + result['late']
            for result in (alone, mixed) if result is not None
        )
        return {
            'runtime': name, 'runtime_key': runtime_key,
            'execution_class': 'single-instance' if runtime_key in ('bun', 'node') else 'multi-worker',
            'workers': workers,
            'cpu_actors': cpu_actors if init_wings else None, 'cpu_clients': args.cpu_clients,
            'warmup_seconds': warmup, 'window_seconds': args.seconds,
            'server_cpus': args.server_cpus, 'client_cpus': args.client_cpus,
            'cpu_quota': args.cpu_quota,
            'alone': alone, 'mixed': mixed,
            'cpu_completed': counts['ok'], 'cpu_late': counts['late'],
            'cpu_rate_per_s': round(counts['ok'] / args.seconds, 2),
            'cpu_rejected': counts['rejected'], 'cpu_errors': counts['errors'],
            'cpu_timeouts': counts['timeouts'], 'cpu_mismatches': counts['mismatches'],
            'thread_cpu_ms': cpu_delta_ms(before, after), 'verified': valid,
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def attach_scaling_ratios(results):
    baselines = {}
    for item in results:
        key = item["runtime_key"]
        if item['verified'] and item["workers"] == 1 and key not in baselines and item["cpu_rate_per_s"] > 0:
            baselines[key] = item["cpu_rate_per_s"]
    for item in results:
        base = baselines.get(item["runtime_key"])
        if base and item['verified']:
            item["cpu_speedup_vs_1w"] = round(item["cpu_rate_per_s"] / base, 2)
        else:
            item["cpu_speedup_vs_1w"] = None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runtimes", nargs="+", default=["wings", "bun", "go", "node", "beam"],
                        choices=["wings", "bun", "go", "node", "beam"])
    parser.add_argument("--workers", type=int, default=2)
    parser.add_argument("--sweep-workers", nargs="*", type=int, default=None,
                        help="Optional multi-core worker counts to sweep, e.g. 1 2 4 8")
    parser.add_argument("--http-mode", choices=["split", "local"], default="split")
    parser.add_argument("--cpu-actors", type=int, default=1,
                        help="Independent CpuWorker actors to spawn in Wings (routed via /workers/<id>/cpu)")
    parser.add_argument("--cpu-only", action="store_true",
                        help="Skip /inc load and measure independent CPU scaling only")
    parser.add_argument("--warmup-seconds", type=float, default=1.0,
                        help="Independent warmup duration before sampling starts (default: 1.0s)")
    parser.add_argument("--seconds", type=int, default=3)
    parser.add_argument("--rate", type=int, default=5000)
    parser.add_argument("--concurrency", type=int, default=16)
    parser.add_argument("--cpu-clients", type=int, default=1)
    parser.add_argument("--cpu-iters", type=int, default=200000)
    parser.add_argument("--server-cpus", type=str, default=None,
                        help="Optional Linux CPU list for server affinity (e.g. 0-7)")
    parser.add_argument("--client-cpus", type=str, default=None,
                        help="Optional Linux CPU list for client affinity (e.g. 8-15)")
    parser.add_argument("--cpu-quota", type=str, default=None,
                        help="Optional Linux systemd-run CPUQuota (e.g. 200%) for hard cgroup quota")
    args = parser.parse_args()

    if not 1 <= args.cpu_actors <= 256 or not 1 <= args.cpu_clients <= 256:
        parser.error('cpu actors and clients must be in 1..256')
    if args.warmup_seconds < 0:
        parser.error('warmup-seconds must be non-negative')
    if min(args.seconds, args.rate, args.cpu_iters, args.concurrency) < 1 or args.concurrency > 256:
        parser.error('seconds, rate, cpu iterations and concurrency must be positive; concurrency <= 256')
    if any(not 1 <= workers <= 16 for workers in args.sweep_workers or [args.workers]):
        parser.error('worker counts must be in 1..16')
    try:
        args.server_cpus_parsed = parse_cpu_list(args.server_cpus)
        args.client_cpus_parsed = parse_cpu_list(args.client_cpus)
    except ValueError as exc:
        parser.error(str(exc))
    if args.client_cpus_parsed:
        apply_affinity(args.client_cpus_parsed)

    expected_reply = expected_work_result(args.cpu_iters)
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
        single_instance_done = set()
        for workers in worker_list:
            for rt in args.runtimes:
                if rt in ("bun", "node"):
                    if rt in single_instance_done:
                        continue
                    single_instance_done.add(rt)
                port = free_port()
                cpu_paths = [f"workers/{idx}/cpu" for idx in range(1, args.cpu_actors + 1)]
                init_wings = False
                if rt == "wings":
                    proc = start_wings(
                        artifact, port, workers, args.http_mode, args.cpu_actors,
                        server_cpus=args.server_cpus_parsed, cpu_quota=args.cpu_quota,
                    )
                    label = (
                        f"wings({args.http_mode},w={workers},"
                        f"cpu_actors={args.cpu_actors})"
                    )
                    init_wings = True
                elif rt == "bun":
                    proc = start_node_like(
                        "bun", tmp_dir, port,
                        server_cpus=args.server_cpus_parsed, cpu_quota=args.cpu_quota,
                    )
                    label = "bun(single-instance)"
                    cpu_paths = ["cpu"]
                elif rt == "node":
                    proc = start_node_like(
                        "node", tmp_dir, port,
                        server_cpus=args.server_cpus_parsed, cpu_quota=args.cpu_quota,
                    )
                    label = "node(single-instance)"
                    cpu_paths = ["cpu"]
                elif rt == "go":
                    proc = start_go(
                        tmp_dir, port, workers,
                        server_cpus=args.server_cpus_parsed, cpu_quota=args.cpu_quota,
                    )
                    label = f"go(p={workers})"
                    cpu_paths = ["cpu"]
                elif rt == "beam":
                    proc = start_beam(
                        tmp_dir, port, workers,
                        server_cpus=args.server_cpus_parsed, cpu_quota=args.cpu_quota,
                    )
                    label = f"beam(+S={workers})"
                    cpu_paths = ["cpu"]
                results.append(
                    measure_runtime(
                        label,
                        rt,
                        1 if rt in ("bun", "node") else workers,
                        proc,
                        port,
                        args,
                        cpu_paths=cpu_paths,
                        expected_reply=expected_reply,
                        init_wings=init_wings,
                        cpu_actors=args.cpu_actors,
                    )
                )
    attach_scaling_ratios(results)
    single_instance = [r for r in results if r["execution_class"] == "single-instance"]
    multi_worker = [r for r in results if r["execution_class"] == "multi-worker"]
    print(json.dumps({
        "params": {k: v for k, v in vars(args).items() if not k.endswith("_parsed")},
        "expected_cpu_reply": expected_reply,
        "results": results,
        "by_class": {
            "single_instance": single_instance,
            "multi_worker": multi_worker,
        },
    }, indent=2))
    if not all(item['verified'] for item in results):
        raise SystemExit('response verification failed')


if __name__ == "__main__":
    main()
