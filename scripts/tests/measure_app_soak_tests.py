import sys
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(SCRIPTS_DIR))

import measure_app_soak as soak


class MeasureAppSoakTests(unittest.TestCase):
    def test_tiers_include_30m_2h_8h_and_smoke(self):
        for tier in ("smoke", "30m", "2h", "8h"):
            self.assertIn(tier, soak.TIERS)
        self.assertEqual(soak.TIERS["30m"]["duration_s"], 1800)
        self.assertEqual(soak.TIERS["2h"]["duration_s"], 7200)
        self.assertEqual(soak.TIERS["8h"]["duration_s"], 28800)

    def test_detect_monotonic_growth_passes_stable_baselines(self):
        baselines = [
            {
                "rss_bytes": 20_000_000,
                "allocator_requested_bytes": 4_000_000,
                "requests_active": 0,
                "requests_ready": 0,
                "connections_active": 0,
                "host_io_inflight": 0,
                "queued_messages": 0,
            },
            {
                "rss_bytes": 21_000_000,
                "allocator_requested_bytes": 4_200_000,
                "requests_active": 0,
                "requests_ready": 0,
                "connections_active": 0,
                "host_io_inflight": 0,
                "queued_messages": 0,
            },
            {
                "rss_bytes": 20_500_000,
                "allocator_requested_bytes": 4_100_000,
                "requests_active": 0,
                "requests_ready": 0,
                "connections_active": 0,
                "host_io_inflight": 0,
                "queued_messages": 0,
            },
        ]
        self.assertEqual(soak.detect_monotonic_growth(baselines), [])

    def test_detect_monotonic_growth_flags_inflight_and_rss_leak(self):
        baselines = [
            {
                "rss_bytes": 10_000_000,
                "allocator_requested_bytes": 2_000_000,
                "requests_active": 0,
                "requests_ready": 0,
                "connections_active": 0,
                "host_io_inflight": 0,
                "queued_messages": 0,
            },
            {
                "rss_bytes": 15_000_000,
                "allocator_requested_bytes": 3_000_000,
                "requests_active": 1,
                "requests_ready": 1,
                "connections_active": 1,
                "host_io_inflight": 2,
                "queued_messages": 1,
            },
            {
                "rss_bytes": 20_000_000,
                "allocator_requested_bytes": 4_000_000,
                "requests_active": 2,
                "requests_ready": 2,
                "connections_active": 2,
                "host_io_inflight": 4,
                "queued_messages": 3,
            },
        ]
        issues = soak.detect_monotonic_growth(baselines)
        self.assertTrue(any("requests_active" in i for i in issues), issues)
        self.assertTrue(any("requests_ready" in i for i in issues), issues)
        self.assertTrue(any("host_io_inflight" in i for i in issues), issues)
        self.assertTrue(any("queued_messages" in i for i in issues), issues)
        self.assertTrue(any("allocator_requested_bytes" in i for i in issues), issues)
        self.assertTrue(any("rss_bytes" in i for i in issues), issues)

    def test_non_monotonic_drift_and_low_watermark_catch_masked_leak(self):
        # Single dip in round 3 must not mask sustained post-warmup growth.
        baselines = [
            {"rss_bytes": 10_000_000, "allocator_requested_bytes": 2_000_000, "requests_active": 0, "requests_ready": 0, "host_io_inflight": 0, "queued_messages": 0},
            {"rss_bytes": 10_000_000, "allocator_requested_bytes": 2_000_000, "requests_active": 0, "requests_ready": 0, "host_io_inflight": 0, "queued_messages": 0},
            {"rss_bytes": 14_000_000, "allocator_requested_bytes": 2_800_000, "requests_active": 0, "requests_ready": 0, "host_io_inflight": 0, "queued_messages": 0},
            {"rss_bytes": 13_500_000, "allocator_requested_bytes": 2_700_000, "requests_active": 0, "requests_ready": 0, "host_io_inflight": 0, "queued_messages": 0},
            {"rss_bytes": 16_000_000, "allocator_requested_bytes": 3_200_000, "requests_active": 0, "requests_ready": 0, "host_io_inflight": 0, "queued_messages": 0},
        ]
        drift, issues = soak.analyze_memory_drift(baselines, memory_tolerance_ratio=0.25)
        self.assertGreater(drift["allocator_requested_bytes"]["slope_bytes_per_round"], 0)
        self.assertGreater(drift["allocator_requested_bytes"]["low_watermark_growth_ratio"], 0.25)
        self.assertTrue(any("allocator_requested_bytes" in i for i in issues), issues)
        self.assertTrue(any("rss_bytes" in i for i in issues), issues)

    def test_bounded_histogram_reports_none_when_empty_and_percentiles_when_populated(self):
        hist = soak.BoundedLatencyHistogram()
        empty = hist.summary()
        self.assertEqual(empty["samples"], 0)
        self.assertIsNone(empty["p50_ms"])
        self.assertIsNone(empty["p99_ms"])
        self.assertIsNone(empty["max_ms"])

        for ms in range(1, 101):
            hist.record_seconds(ms / 1000.0)
        populated = hist.summary()
        self.assertEqual(populated["samples"], 100)
        self.assertIsNotNone(populated["p50_ms"])
        self.assertIsNotNone(populated["p95_ms"])
        self.assertIsNotNone(populated["p99_ms"])
        self.assertGreaterEqual(populated["p99_ms"], populated["p50_ms"])
        self.assertAlmostEqual(populated["max_ms"], 100.0, places=2)

    def test_summarize_repeat_runs_computes_fluctuation_bands(self):
        reports = [
            {
                "passed": True,
                "load_rounds": [{"sent": 100, "errors": 0, "latency_ms": {"p99_ms": 1.2}}],
                "memory_drift": {
                    "allocator_requested_bytes": {"post_warmup_net_growth_ratio": 0.01},
                    "rss_bytes": {"post_warmup_net_growth_ratio": 0.02},
                },
            },
            {
                "passed": True,
                "load_rounds": [{"sent": 100, "errors": 1, "latency_ms": {"p99_ms": 2.4}}],
                "memory_drift": {
                    "allocator_requested_bytes": {"post_warmup_net_growth_ratio": 0.03},
                    "rss_bytes": {"post_warmup_net_growth_ratio": 0.04},
                },
            },
        ]
        summary = soak.summarize_repeat_runs(reports)
        self.assertTrue(summary["all_passed"])
        self.assertEqual(summary["p99_ms_band"]["min"], 1.2)
        self.assertEqual(summary["p99_ms_band"]["max"], 2.4)
        self.assertEqual(summary["error_rate_band"]["max"], 0.01)

    def test_next_agent_session_slot_rotates_before_32_key_limit(self):
        import threading

        state = {"current_sid": 0, "current_cycle": 0, "next_sid": 1, "lock": threading.Lock()}
        seen_keys = set()
        sids = []
        for _ in range(25):
            sid, req_base = soak.next_agent_session_slot(state, max_cycles_per_session=10)
            sids.append(sid)
            for offset in (1, 2, 3):
                key = (sid, req_base + offset)
                self.assertNotIn(key, seen_keys)
                seen_keys.add(key)
        self.assertEqual(sids[:10], [1] * 10)
        self.assertEqual(sids[10:20], [2] * 10)
        self.assertEqual(sids[20:25], [3] * 5)

    def test_detect_open_fds_leak_and_pass_stable_fds(self):
        stable = [
            {"rss_bytes": 10_000_000, "allocator_requested_bytes": 2_000_000, "requests_active": 0, "requests_ready": 0, "host_io_inflight": 1, "queued_messages": 0, "open_fds": 24},
            {"rss_bytes": 10_100_000, "allocator_requested_bytes": 2_010_000, "requests_active": 0, "requests_ready": 0, "host_io_inflight": 1, "queued_messages": 0, "open_fds": 25},
            {"rss_bytes": 10_050_000, "allocator_requested_bytes": 2_005_000, "requests_active": 0, "requests_ready": 0, "host_io_inflight": 1, "queued_messages": 0, "open_fds": 24},
        ]
        drift, issues = soak.analyze_memory_drift(stable)
        self.assertEqual(issues, [])
        self.assertEqual(drift["open_fds"]["net_delta"], 0)

        leaking = [
            {"rss_bytes": 10_000_000, "allocator_requested_bytes": 2_000_000, "requests_active": 0, "requests_ready": 0, "host_io_inflight": 1, "queued_messages": 0, "open_fds": 20},
            {"rss_bytes": 10_000_000, "allocator_requested_bytes": 2_000_000, "requests_active": 0, "requests_ready": 0, "host_io_inflight": 1, "queued_messages": 0, "open_fds": 28},
            {"rss_bytes": 10_000_000, "allocator_requested_bytes": 2_000_000, "requests_active": 0, "requests_ready": 0, "host_io_inflight": 1, "queued_messages": 0, "open_fds": 36},
        ]
        _, leak_issues = soak.analyze_memory_drift(leaking)
        self.assertTrue(any("open_fds" in i for i in leak_issues), leak_issues)


if __name__ == "__main__":
    unittest.main()
