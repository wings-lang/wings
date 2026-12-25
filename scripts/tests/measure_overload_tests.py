import sys
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(SCRIPTS_DIR))

import measure_overload as ov


class MeasureOverloadTests(unittest.TestCase):
    def test_adaptive_window_reduces_timeouts_and_peer_p99_vs_large_fixed_window(self):
        large_fixed = ov.simulate_window_policy(2000, 0.5, 5.0, mode="fixed", initial_limit=200)
        adaptive = ov.simulate_window_policy(2000, 0.5, 5.0, mode="adaptive", initial_limit=16)
        self.assertGreater(large_fixed["timed_out"], adaptive["timed_out"])
        self.assertGreater(adaptive["on_time"], large_fixed["on_time"])
        self.assertLess(adaptive["drain_ms"], large_fixed["drain_ms"])
        self.assertLess(adaptive["peer_p99_ms"], large_fixed["peer_p99_ms"])

    def test_conservation_of_job_outcomes(self):
        res = ov.simulate_window_policy(500, 0.5, 5.0, mode="adaptive", initial_limit=16)
        self.assertEqual(res["on_time"] + res["early_rejected"] + res["timed_out"], 500)


if __name__ == "__main__":
    unittest.main()
