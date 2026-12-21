import unittest

from measure_mixed_http import (
    attach_scaling_ratios,
    expected_work_result,
    parse_cpu_list,
    wrap_server_command,
)
from measure_thread_cpu import cpu_delta_ms
from mixed_clients import percentile
from verify_http_sse import parse_sse_events, planned_source_port
from verify_ws import encode_client_text_frame, parse_server_text_frames


class ProbeTests(unittest.TestCase):
    def test_event_boundaries_and_multiple_frames(self):
        data = b': connected\n\nid: 1\ndata: msg-1\n\nid: 2\ndata: msg-2\n\n'
        for split in range(len(data) + 1):
            first, tail = parse_sse_events(data[:split])
            second, tail = parse_sse_events(tail + data[split:])
            self.assertEqual(first + second, [(1, 'msg-1'), (2, 'msg-2')])
            self.assertEqual(tail, b'')

    def test_scaling_needs_verified_baseline_for_same_runtime(self):
        rows = [dict(runtime_key=key, workers=workers, cpu_rate_per_s=rate, verified=valid)
                for key, workers, rate, valid in [
                    ('wings', 4, 320, True), ('wings', 1, 100, True),
                    ('go', 1, 120, False), ('go', 4, 380, True), ('wings', 8, 600, False)]]
        attach_scaling_ratios(rows)
        self.assertEqual([row['cpu_speedup_vs_1w'] for row in rows], [3.2, 1, None, None, None])

    def test_cpu_result_and_sampling_boundaries(self):
        self.assertEqual(expected_work_result(2), (12345 * 1103515245 + 12346) & 0x7fffffff)
        self.assertIsNone(percentile([], .999))
        self.assertEqual(percentile([.001] * 99 + [.009], .999), 9)
        self.assertEqual(cpu_delta_ms({'worker': 1, 'old': 2}, {'worker': 1.1, 'new': 3}),
                         {'worker': 100.0})

    def test_cpu_list_and_command_wrapping(self):
        self.assertEqual(parse_cpu_list('0-3,6,8-9'), [0, 1, 2, 3, 6, 8, 9])
        self.assertIsNone(parse_cpu_list(None))
        with self.assertRaises(ValueError):
            parse_cpu_list('5-2')
        for base_cmd in (
            ['wings-runtime', 'serve'],
            ['go-mixed'],
            ['escript', 'mixed_http.escript', '8080'],
            ['bun', 'server.mjs'],
            ['node', 'server.mjs'],
        ):
            cmd = wrap_server_command(base_cmd, server_cpus=None, cpu_quota='200%')
            self.assertEqual(
                cmd[:7],
                ['systemd-run', '--quiet', '--scope', '--user', '-p', 'CPUQuota=200%', '--'],
            )
            self.assertEqual(cmd[7:], base_cmd)

    def test_planned_source_port_reuses_across_shards(self):
        # 4 shards, base 20000 -> shards 0..3 share 20000 on first slot, 20001 on second slot.
        ports = [planned_source_port(idx, 4, 1, [], 20000) for idx in range(8)]
        self.assertEqual(ports, [20000, 20000, 20000, 20000, 20001, 20001, 20001, 20001])

    def test_ws_server_text_frame_parser_handles_fragments_and_extended_length(self):
        f1 = bytes([0x81, 5]) + b'hello'
        payload2 = b'x' * 180
        f2 = bytes([0x81, 126, 0, 180]) + payload2
        wire = f1 + f2
        for split in range(len(wire) + 1):
            first, rem = parse_server_text_frames(wire[:split])
            second, rem = parse_server_text_frames(rem + wire[split:])
            self.assertEqual(first + second, [b'hello', payload2])
            self.assertEqual(rem, b'')
        self.assertGreater(len(encode_client_text_frame(payload2)), 180)
