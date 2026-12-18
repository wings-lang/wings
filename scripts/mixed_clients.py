"""HTTP/1.1 clients sharing a monotonic load window across processes."""

from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import http.client
import json
import math
import time


def post(connection, path, body):
    try:
        connection.request('POST', '/' + path, body, {'Content-Type': 'application/json'})
        response = connection.getresponse()
        raw = response.read()
        if response.status in (429, 503):
            return 'rejected', None
        if response.status != 200:
            return 'errors', None
        value = json.loads(raw)
        if not isinstance(value, dict) or type(value.get('reply')) is not int:
            return 'mismatches', None
        return 'ok', value['reply']
    except TimeoutError:
        connection.close()
        return 'timeouts', None
    except (OSError, http.client.HTTPException):
        connection.close()
        return 'errors', None
    except ValueError:
        return 'mismatches', None


def cpu_client(port, path, iters, expected, start, end, warmup_end=None):
    connection = http.client.HTTPConnection('127.0.0.1', port, timeout=5)
    counts = Counter()
    body = json.dumps([iters])
    if warmup_end is None:
        warmup_end = start
    try:
        while time.monotonic() < end:
            sent = time.monotonic()
            status, reply = post(connection, path, body)
            received = time.monotonic()
            if received < warmup_end:
                continue
            if sent >= start and received < end:
                counts['mismatches' if status == 'ok' and reply != expected else status] += 1
            elif sent >= start and received >= end and status == 'ok':
                if reply != expected:
                    counts['mismatches'] += 1
                else:
                    counts['late'] += 1
    finally:
        connection.close()
    return counts


def percentile(samples, fraction):
    if not samples:
        return None
    return round(samples[math.ceil(fraction * len(samples)) - 1] * 1000, 3)


def short_clients(port, rate, concurrency, start, end, initial, warmup_seconds=0.0):
    warmup_start = start - warmup_seconds

    def drive(index):
        connection = http.client.HTTPConnection('127.0.0.1', port, timeout=5)
        counts = Counter()
        replies = []
        warmup_ok = 0
        try:
            post(connection, 'get', '[]')
            if warmup_seconds > 0:
                warmup_slots = round(rate * warmup_seconds)
                for slot in range(index, warmup_slots, concurrency):
                    due = warmup_start + slot / rate
                    delay = due - time.monotonic()
                    if delay > 0:
                        time.sleep(delay)
                    if time.monotonic() >= start:
                        break
                    status, _ = post(connection, 'inc', '[1]')
                    if status == 'ok':
                        warmup_ok += 1
            for slot in range(index, round(rate * (end - start)), concurrency):
                due = start + slot / rate
                delay = due - time.monotonic()
                if delay > 0:
                    time.sleep(delay)
                sent = time.monotonic()
                if sent >= end:
                    break
                status, reply = post(connection, 'inc', '[1]')
                received = time.monotonic()
                counts[status] += 1
                if status == 'ok':
                    replies.append((reply, received - sent, sent - due, received >= end))
        finally:
            connection.close()
        return counts, replies, warmup_ok

    counts = Counter()
    replies = []
    warmup_ok = 0
    with ThreadPoolExecutor(concurrency) as pool:
        for client_counts, client_replies, client_warmup in pool.map(drive, range(concurrency)):
            counts.update(client_counts)
            replies.extend(client_replies)
            warmup_ok += client_warmup
    replies.sort()
    scheduled = round(rate * (end - start))
    missed = scheduled - sum(counts.values())
    counts['mismatches'] += sum(
        row[0] != initial + warmup_ok + idx for idx, row in enumerate(replies, 1)
    )
    samples = sorted(row[1] for row in replies if not row[3])
    return {
        'ok': len(samples), 'rps': round(len(samples) / (end - start), 1),
        'success_rate': len(samples) / scheduled, 'late': len(replies) - len(samples),
        'warmup_ok': warmup_ok,
        'missed': max(0, missed), 'rejected': counts['rejected'], 'timeouts': counts['timeouts'],
        'errors': counts['errors'], 'mismatches': counts['mismatches'],
        'p50_ms': percentile(samples, 0.50), 'p99_ms': percentile(samples, 0.99),
        'p999_ms': percentile(samples, 0.999),
        'dispatch_lag_p99_ms': percentile(sorted(row[2] for row in replies), 0.99),
    }
