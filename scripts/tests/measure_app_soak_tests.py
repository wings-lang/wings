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


if __name__ == "__main__":
    unittest.main()
