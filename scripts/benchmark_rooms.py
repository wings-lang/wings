"""Bounded, closed-loop Rooms HTTP benchmark. Requires oha and Python psutil."""

import argparse
from contextlib import ExitStack, closing
from http.client import HTTPConnection
import json
from pathlib import Path
import secrets
import subprocess
import tempfile

import psutil

import aot_support as aot
from verify_gateway import Client, gateway
from verify_rooms import expect, get, http_server, serve


def load(address, concurrency, rooms, token, duration):
    command = ['oha', '-j', '--stats-success-breakdown', '--no-tui', '--http-version', '1.1',
               '-c', str(concurrency), '-z', duration, '-w', '-t', '2s', '-m', 'POST',
               '-T', 'application/json', '-d', '[]']
    if token:
        command.extend(['-H', f'Authorization: Bearer {token}'])
    if rooms > 1:
        command.append('--rand-regex-url')
    key = '1' if rooms == 1 else f'[1-{rooms}]'
    command.append(f'http://{address}/rooms/{key}/members')
    return json.loads(subprocess.check_output(command, timeout=9, preexec_fn=aot.limit_child))


def cpu_seconds(processes):
    return sum(sum(process.cpu_times()[:2]) for process in processes)


def measure(args, concurrency):
    with ExitStack() as stack:
        token = None
        room_ids = range(1, args.rooms + 1)
        members = list(range(7, 7 + args.members))
        if args.mode == 'node':
            address = stack.enter_context(http_server([
                'node', aot.ROOT / 'scripts/rooms_reference.mjs', str(args.rooms), str(args.members)]))
        else:
            options = ['--route-messages', str(args.route_messages)] if args.route_messages else []
            address = stack.enter_context(serve(args.binary.resolve(), None, 1024, *options))
            with closing(HTTPConnection(address, timeout=3)) as setup:
                for room in room_ids:
                    expect(setup, '/create', [room], 'created')
                    for member in members:
                        expect(setup, f'/rooms/{room}/join', [member], 'joined')
            backend = address
            if args.mode == 'gateway':
                token = secrets.token_urlsafe(32)
                log = Path(stack.enter_context(tempfile.TemporaryDirectory())) / 'access.jsonl'
                address = stack.enter_context(gateway(backend, backend, f'http://{backend}', token, log))

        client = stack.enter_context(closing(Client(address, token) if token else HTTPConnection(address, timeout=3)))
        for room in room_ids:
            expect(client, f'/rooms/{room}/members', [], members)
        servers = psutil.Process().children()
        if len(servers) != (2 if token else 1):
            raise RuntimeError('unexpected server process count')
        load(address, concurrency, args.rooms, token, '500ms')
        start = cpu_seconds(servers)
        result = load(address, concurrency, args.rooms, token, '3s')
        elapsed = cpu_seconds(servers) - start
        rss = sum(server.memory_info().rss for server in servers)
        for room in room_ids:
            expect(client, f'/rooms/{room}/members', [], members)
        if args.mode != 'node':
            with closing(HTTPConnection(backend, timeout=3)) as connection:
                if get(connection, '/faults'):
                    raise AssertionError('VM fault during benchmark')

    statuses = result['statusCodeDistribution']
    successes = statuses.get('200', 0)
    seconds = result['summary']['total']
    percentiles = result['latencyPercentilesSuccessful']
    return dict(mode=args.mode, rooms=args.rooms, members=args.members, concurrency=concurrency,
                route_messages=args.route_messages, http=statuses, transport_errors=result['errorDistribution'],
                ok_qps=round(successes / seconds), cores=round(elapsed / seconds, 3), rss_bytes=rss,
                cpu_us_per_ok=round(elapsed * 1e6 / successes, 2) if successes else None,
                success_us={key: round(percentiles[key] * 1e6, 1) for key in ('p50', 'p95', 'p99')} if successes else None)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, default=aot.ROOT / 'target/rooms-server')
    parser.add_argument('--mode', choices=['direct', 'node', 'gateway'], default='direct')
    parser.add_argument('--rooms', type=int, choices=[1, 8], default=1)
    parser.add_argument('--members', type=int, choices=[1, 8, 32], default=1)
    parser.add_argument('--route-messages', type=int)
    parser.add_argument('--concurrency', nargs='+', type=int, default=[1, 8, 14, 16, 32, 64])
    args = parser.parse_args()
    if args.route_messages is not None and (args.mode == 'node' or not 3 <= args.route_messages <= 16384):
        parser.error('--route-messages requires a Wings backend and 3..=16384 slots for Rooms')
    if not all(1 <= count <= 64 for count in args.concurrency):
        parser.error('concurrency must be in 1..=64')
    for count in args.concurrency:
        print(json.dumps(measure(args, count)), flush=True)


if __name__ == '__main__':
    main()
