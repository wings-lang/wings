#!/usr/bin/env python3
"""Sample per-thread CPU time and voluntary/involuntary context switches for a PID."""

import argparse
import json
import os
from pathlib import Path
import platform
import subprocess
import sys


def sample_linux(pid: int):
    task_dir = Path(f"/proc/{pid}/task")
    if not task_dir.is_dir():
        raise RuntimeError(f"process {pid} not found under /proc")
    threads = []
    for entry in sorted(task_dir.iterdir()):
        tid = entry.name
        try:
            comm = (entry / "comm").read_text().strip()
            stat = (entry / "stat").read_text().rsplit(")", 1)[1].split()
            utime_ticks = int(stat[11])
            stime_ticks = int(stat[12])
            status_map = {}
            for line in (entry / "status").read_text().splitlines():
                if ":" in line:
                    k, v = line.split(":", 1)
                    status_map[k.strip()] = v.strip()
            threads.append({
                "tid": int(tid),
                "name": comm,
                "utime_ticks": utime_ticks,
                "stime_ticks": stime_ticks,
                "voluntary_ctxt_switches": int(status_map.get("voluntary_ctxt_switches", "0")),
                "nonvoluntary_ctxt_switches": int(status_map.get("nonvoluntary_ctxt_switches", "0")),
            })
        except OSError:
            continue
    return threads


def sample_macos(pid: int):
    out = subprocess.check_output(["ps", "-M", "-p", str(pid)], text=True)
    lines = out.splitlines()
    if len(lines) < 2:
        return []
    threads = []
    for idx, line in enumerate(lines[1:]):
        parts = line.split()
        if idx == 0 and len(parts) >= 8:
            threads.append({
                "index": idx,
                "pcpu": float(parts[3]),
                "state": parts[4],
                "stime": parts[6],
                "utime": parts[7],
            })
        elif idx > 0 and len(parts) >= 6:
            threads.append({
                "index": idx,
                "pcpu": float(parts[1]),
                "state": parts[2],
                "stime": parts[4],
                "utime": parts[5],
            })
    return threads


def thread_times(pid):
    if sys.platform.startswith('linux'):
        ticks = os.sysconf('SC_CLK_TCK')
        return {f"{row['tid']}:{row['name']}": (row['utime_ticks'] + row['stime_ticks']) / ticks
                for row in sample_linux(pid)}
    if sys.platform == 'darwin':
        def seconds(value):
            minutes, rest = value.split(':')
            return int(minutes) * 60 + float(rest)
        return {f"ps_row_{row['index']}": seconds(row['utime']) + seconds(row['stime'])
                for row in sample_macos(pid)}
    return {}


def cpu_delta_ms(before, after):
    return {key: round((after[key] - value) * 1000, 2) for key, value in before.items()
            if key in after and after[key] >= value}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pid", type=int, help="Target wings-runtime PID")
    args = parser.parse_args()
    system = platform.system().lower()
    if system == "linux":
        threads = sample_linux(args.pid)
    elif system == "darwin":
        threads = sample_macos(args.pid)
    else:
        print(f"unsupported platform: {system}", file=sys.stderr)
        sys.exit(2)
    print(json.dumps({"pid": args.pid, "platform": system, "thread_count": len(threads), "threads": threads}, indent=2))


if __name__ == "__main__":
    main()
