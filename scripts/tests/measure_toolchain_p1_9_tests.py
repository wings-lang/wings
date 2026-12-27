import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(SCRIPTS_DIR))

import measure_toolchain_p1_9 as bench


def _good_rt_section() -> dict:
    return {
        "short_only_p99_ms": 0.5,
        "short_mixed_with_16_slow_p99_ms": 0.8,
        "spawn_and_stop_200_actors_ms": 12.0,
        "live_actors_before_exit_burst": 2,
        "live_actors_after_exit_burst": 2,
        "exit_barrier_verified": True,
        "accounting_refund_verified": True,
        "drain_report": {
            "drained": True,
            "elapsed_ms": 1,
            "remaining_active": 0,
            "remaining_queued": 0,
            "remaining_timers": 0,
            "remaining_requests": 0,
            "remaining_host_io": 0,
            "remaining_deferred_replies": 0,
            "remaining_monitor_notifications": 0,
        },
    }


class MeasureToolchainP19Tests(unittest.TestCase):
    def test_generate_module_graph_creates_expected_modules(self):
        with tempfile.TemporaryDirectory() as tmp:
            proj = Path(tmp) / "app"
            shared, leaf, main_path = bench.generate_module_graph(proj, 10)
            self.assertTrue((proj / "wings.json").is_file())
            self.assertTrue(main_path.is_file())
            self.assertTrue(shared.is_file())
            self.assertTrue(leaf.is_file())
            self.assertEqual(
                len([p for p in (proj / "src").glob("m*.wings") if p.name != "main.wings"]), 9
            )

    def test_validate_p1_9_report_passes_valid_snapshot(self):
        self.assertEqual(bench.validate_p1_9_report({"runtime_mixed_and_exit": _good_rt_section()}), [])

    def test_validate_p1_9_report_fails_synthetic_invalid_snapshots(self):
        # Unverified exit barrier and leaked live_actors
        rt = _good_rt_section()
        rt["exit_barrier_verified"] = False
        rt["live_actors_after_exit_burst"] = 5
        rt["accounting_refund_verified"] = False
        issues = bench.validate_p1_9_report({"runtime_mixed_and_exit": rt})
        self.assertTrue(any("exit_barrier_verified" in i for i in issues), issues)
        self.assertTrue(any("live_actors" in i for i in issues), issues)
        self.assertTrue(any("accounting_refund_verified" in i for i in issues), issues)

        # Missing drain report
        rt = _good_rt_section()
        rt["drain_report"] = None
        issues = bench.validate_p1_9_report({"runtime_mixed_and_exit": rt})
        self.assertTrue(any("missing drain_report" in i for i in issues), issues)

        # Non-zero remaining_monitor_notifications
        rt = _good_rt_section()
        rt["drain_report"]["drained"] = False
        rt["drain_report"]["remaining_monitor_notifications"] = 2
        issues = bench.validate_p1_9_report({"runtime_mixed_and_exit": rt})
        self.assertTrue(any("drained" in i for i in issues), issues)
        self.assertTrue(any("remaining_monitor_notifications" in i for i in issues), issues)


if __name__ == "__main__":
    unittest.main()
