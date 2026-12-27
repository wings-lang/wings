import sys
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(SCRIPTS_DIR))

import measure_overload as ov


def _good_drain_report() -> dict:
    return {
        "drained": True,
        "elapsed_ms": 1,
        "remaining_active": 0,
        "remaining_queued": 0,
        "remaining_timers": 0,
        "remaining_requests": 0,
        "remaining_host_io": 0,
        "remaining_deferred_replies": 0,
        "remaining_monitor_notifications": 0,
    }


def _good_row() -> dict:
    return {
        "policy": "fixed(8)",
        "total": 20,
        "on_time": 12,
        "early_rejected": 6,
        "timed_out": 2,
        "errors": 0,
        "worker_completed": 14,
        "completed_after_timeout_verified": 2,
        "completed_after_timeout_estimated": 2,
        "scheduler_drained": True,
        "drain_report": _good_drain_report(),
        "peer_actor_scope": "same_app_actor_not_independent_tenant",
        "peer_samples": 10,
        "peer_ok": 10,
        "peer_errors": 0,
        "peer_p99_ms": 1.25,
    }


class MeasureOverloadTests(unittest.TestCase):
    def test_percentile_returns_none_for_empty_and_orders_values(self):
        self.assertIsNone(ov.percentile([], 0.99))
        self.assertEqual(ov.percentile([10.0, 20.0, 30.0, 40.0, 50.0], 0.50), 30.0)
        self.assertEqual(ov.percentile([50.0, 10.0, 40.0, 20.0, 30.0], 0.99), 40.0)
        self.assertEqual(ov.percentile([1.0] * 99 + [100.0], 1.0), 100.0)

    def test_live_overload_entrypoints_exist(self):
        self.assertTrue(callable(ov.build_overload_probe))
        self.assertTrue(callable(ov.run_live_policy))

    def test_validate_overload_report_passes_valid_snapshot(self):
        self.assertEqual(ov.validate_overload_report({"rows": [_good_row()]}), [])

    def test_validate_overload_report_fails_synthetic_invalid_snapshots(self):
        # Missing drain report
        row = _good_row()
        row["drain_report"] = None
        issues = ov.validate_overload_report({"rows": [row]})
        self.assertTrue(any("missing DrainReport" in i for i in issues), issues)

        # Undrained scheduler + non-zero remaining_requests
        row = _good_row()
        row["scheduler_drained"] = False
        row["drain_report"]["drained"] = False
        row["drain_report"]["remaining_requests"] = 3
        issues = ov.validate_overload_report({"rows": [row]})
        self.assertTrue(any("scheduler_drained" in i for i in issues), issues)
        self.assertTrue(any("drained" in i for i in issues), issues)
        self.assertTrue(any("remaining_requests" in i for i in issues), issues)

        # Zero peer successes must fail and cannot report 0.0 latency
        row = _good_row()
        row["peer_ok"] = 0
        row["peer_errors"] = 5
        row["peer_p99_ms"] = 0.0
        issues = ov.validate_overload_report({"rows": [row]})
        self.assertTrue(any("zero successful samples" in i for i in issues), issues)
        self.assertTrue(any("must be null" in i for i in issues), issues)


if __name__ == "__main__":
    unittest.main()
