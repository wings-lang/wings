import sys
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(SCRIPTS_DIR))

import measure_overload as ov


class MeasureOverloadTests(unittest.TestCase):
    def test_percentile_handles_empty_and_ordered_values(self):
        self.assertEqual(ov.percentile([], 0.99), 0.0)
        self.assertEqual(ov.percentile([10.0, 20.0, 30.0, 40.0, 50.0], 0.50), 30.0)
        self.assertEqual(ov.percentile([50.0, 10.0, 40.0, 20.0, 30.0], 0.99), 40.0)
        self.assertEqual(ov.percentile([1.0] * 99 + [100.0], 1.0), 100.0)

    def test_live_overload_entrypoints_exist(self):
        self.assertTrue(callable(ov.build_overload_probe))
        self.assertTrue(callable(ov.run_live_policy))


if __name__ == "__main__":
    unittest.main()
