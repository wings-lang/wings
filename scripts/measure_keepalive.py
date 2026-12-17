"""Bounded Linux loopback probe for an HTTP-linked examples/counter.wings executable."""

import argparse
import json
import os
from pathlib import Path
import resource
import signal
import socket
import subprocess
import time


def cgroup_memory():
    for line in Path('/proc/self/cgroup').read_text().splitlines():
        if line.startswith('0::/'):
            group = Path('/sys/fs/cgroup') / line[4:]
            if (group / 'memory.max').is_file():
                return group
    return None


def request(client, increment=False):
    body = b'[1]' if increment else b'[]'
    path = b'inc' if increment else b'get'
    client.sendall(b'POST /' + path + b' HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n'
                   b'Content-Length: ' + str(len(body)).encode() + b'\r\n\r\n' + body)
    return response(client, 200)['reply']


def response(client, status):
    data = b''
    while len(data) < 4096:
        chunk = client.recv(4096)
        if not chunk:
            break
        data += chunk
        headers, separator, body = data.partition(b'\r\n\r\n')
        if not separator:
            continue
        lines = headers.split(b'\r\n')
        fields = dict(line.lower().split(b': ', 1) for line in lines[1:])
        if len(body) == int(fields[b'content-length']):
            if int(lines[0].split()[1]) != status:
                raise ValueError(data)
            return json.loads(body)
    raise ValueError(f'invalid counter response: {data!r}')


def connect(port, index):
    client = socket.socket()
    try:
        client.settimeout(5)
        client.bind((f'127.0.{index // 50000 + 1}.1', 10000 + index % 50000))
        client.connect(('127.0.0.1', port))
        return client
    except BaseException:
        client.close()
        raise


def measure(child, count, idle, clients, group, load_client):
    announced = json.loads(child.stdout.readline())['listening']
    if not announced.startswith('http://127.0.0.1:'):
        raise ValueError(announced)
    port = int(announced.rsplit(':', 1)[1])
    start = time.monotonic()
    process = Path(f'/proc/{child.pid}')
    initial_fds = len(os.listdir(process / 'fd'))

    def sample(phase):
        stats = dict(line.split(':', 1) for line in (process / 'status').read_text().splitlines())
        report = dict(phase=phase, sockets=len(clients), server_rss_kib=int(stats['VmRSS'].split()[0]),
                      server_peak_kib=int(stats['VmHWM'].split()[0]),
                      elapsed_s=round(time.monotonic() - start, 3))
        if group:
            for name in ('current', 'peak'):
                path = group / f'memory.{name}'
                if path.exists():
                    report[f'group_{name}_kib'] = int(path.read_text()) // 1024
        print(json.dumps(report), flush=True)

    sample('start')
    for index in range(count):
        client = connect(port, index)
        clients.append(client)
        if request(client) != 0:
            raise ValueError(f'wrong initial reply at {index}')
        if len(clients) % 100000 == 0:
            sample('opening')
    with connect(port, count) as extra:
        if response(extra, 503).get('error') != 'server_busy':
            raise ValueError('missing admission rejection')
    sample('full')
    time.sleep(idle)
    sample('idle')
    latencies = []
    for index in range(4096):
        before = time.monotonic_ns()
        if request(clients[index % min(count, 64)]) != 0:
            raise ValueError('invalid reply on active connection')
        latencies.append(time.monotonic_ns() - before)
    latencies.sort()
    print(json.dumps(dict(phase='serial_get', requests=len(latencies),
                          p99_us=latencies[len(latencies) * 99 // 100] / 1000)), flush=True)
    if load_client:
        pools = [(0, 64)]
        if count >= 4096:
            pools.append((0, 4096))
        if count >= 8192:
            pools.append((count - 4096, 4096))
        ehash = Path('/proc/sys/net/ipv4/tcp_ehash_entries')
        entries = int(ehash.read_text()) if ehash.is_file() else None
        for first, pool in pools:
            descriptors = tuple(client.fileno() for client in clients[first:first + pool])
            result = subprocess.run([load_client.resolve(), str(child.pid), *map(str, descriptors)],
                                    pass_fds=descriptors, stdout=subprocess.PIPE, check=True, timeout=18)
            print(json.dumps(dict(phase='concurrent_get', first=first, tcp_ehash_entries=entries,
                                  **json.loads(result.stdout))), flush=True)
        sample('loaded')
    for index, client in enumerate(clients):
        if request(client, increment=index == 0) != 1:
            raise ValueError(f'wrong reuse reply at {index}')
        if (index + 1) % 100000 == 0:
            sample(f'reused_{index + 1}')
    sample('reused')
    with clients.pop() as released:
        released.shutdown(socket.SHUT_WR)
        if released.recv(1):
            raise ValueError('expected EOF')
    with connect(port, count + 1) as replacement:
        if request(replacement) != 1:
            raise ValueError('readmission failed')
    while clients:
        clients.pop().close()
    deadline = time.monotonic() + 15
    while len(os.listdir(process / 'fd')) > initial_fds:
        if time.monotonic() >= deadline:
            raise TimeoutError('server descriptors did not return to baseline')
        time.sleep(0.25)
    with connect(port, count + 2) as probe:
        if request(probe) != 1:
            raise ValueError('counter unavailable after disconnects')
    sample('closed')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('counter', type=Path)
    parser.add_argument('--connections', type=int, default=256)
    parser.add_argument('--idle', type=int, default=32)
    parser.add_argument('--workers', type=int, default=1)
    parser.add_argument('--load-client', type=Path, help='compiled scripts/keepalive_load.c')
    args = parser.parse_args()
    if args.load_client and args.connections < 64:
        parser.error('concurrent load requires at least 64 connections')
    if not 1 <= args.connections <= 1000000 or not 1 <= args.idle <= 120 or not 1 <= args.workers <= 16:
        parser.error('expected 1..1000000 connections, 1..120 idle seconds, 1..16 workers')
    if not Path('/proc/self/status').exists() or resource.getrlimit(resource.RLIMIT_NOFILE)[0] < args.connections + 128:
        parser.error('requires Linux and at least connections + 128 file descriptors per process')
    group = cgroup_memory()
    if args.connections > 10000:
        if os.listdir('/sys/class/net') != ['lo'] or not group or (group / 'memory.max').read_text().strip() == 'max':
            parser.error('use a private loopback namespace and a memory-limited cgroup for large runs')
        if resource.getrlimit(resource.RLIMIT_CPU)[0] == resource.RLIM_INFINITY:
            parser.error('set a CPU time limit for large runs')
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    command = [args.counter.resolve(), '--http', '127.0.0.1:0', '--http-mode', 'local',
               '--workers', str(args.workers), '--max-connections', str(args.connections)]
    clients = []

    def timeout(*_args):
        raise TimeoutError('keep-alive probe exceeded its wall time')

    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(420 + args.idle)
    with subprocess.Popen(command, stdout=subprocess.PIPE) as child:
        try:
            measure(child, args.connections, args.idle, clients, group, args.load_client)
        except BaseException:
            print(f'probe stopped with {len(clients)} client sockets', flush=True)
            raise
        finally:
            signal.alarm(0)
            child.terminate()
            try:
                child.wait(timeout=12)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
                raise
            for client in clients:
                client.close()
        if child.returncode:
            raise SystemExit(f'counter exited with {child.returncode}')


if __name__ == '__main__':
    main()
