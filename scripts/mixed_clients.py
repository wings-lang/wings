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


def cpu_client(port, path, iters, expected, start, end):
    connection = http.client.HTTPConnection('127.0.0.1', port, timeout=5)
    counts = Counter()
    body = json.dumps([iters])
    try:
        while time.monotonic() < end:
            status, reply = post(connection, path, body)
            if start <= time.monotonic() < end:
                counts['mismatches' if status == 'ok' and reply != expected else status] += 1
    finally:
        connection.close()
    return counts


def percentile(samples, fraction):
    if not samples:
        return None
    return round(samples[math.ceil(fraction * len(samples)) - 1] * 1000, 3)


def short_clients(port, rate, concurrency, start, end, initial):
    def drive(index):
        connection = http.client.HTTPConnection('127.0.0.1', port, timeout=5)
        counts = Counter()
        replies = []
        try:
            post(connection, 'get', '[]')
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
        return counts, replies

    counts = Counter()
    replies = []
    with ThreadPoolExecutor(concurrency) as pool:
        for client_counts, client_replies in pool.map(drive, range(concurrency)):
            counts.update(client_counts)
            replies.extend(client_replies)
    replies.sort()
    scheduled = round(rate * (end - start))
    missed = scheduled - sum(counts.values())
    counts['mismatches'] += sum(row[0] != initial + idx for idx, row in enumerate(replies, 1))
    samples = sorted(row[1] for row in replies if not row[3])
    return {
        'ok': len(samples), 'rps': round(len(samples) / (end - start), 1),
        'success_rate': len(samples) / scheduled, 'late': len(replies) - len(samples),
        'missed': max(0, missed), 'rejected': counts['rejected'], 'timeouts': counts['timeouts'],
        'errors': counts['errors'], 'mismatches': counts['mismatches'],
        'p50_ms': percentile(samples, 0.50), 'p99_ms': percentile(samples, 0.99),
        'p999_ms': percentile(samples, 0.999),
        'dispatch_lag_p99_ms': percentile(sorted(row[2] for row in replies), 0.99),
    }
