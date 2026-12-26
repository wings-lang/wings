import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(SCRIPTS_DIR))

import measure_toolchain_p1_9 as bench


class MeasureToolchainP19Tests(unittest.TestCase):
    def test_generate_module_graph_creates_expected_modules(self):
        with tempfile.TemporaryDirectory() as tmp:
            proj = Path(tmp) / "app"
            shared, leaf = bench.generate_module_graph(proj, 10)
            self.assertTrue((proj / "wings.json").is_file())
            self.assertTrue((proj / "src/main.wings").is_file())
            self.assertTrue(shared.is_file())
            self.assertTrue(leaf.is_file())
            self.assertEqual(
                len([p for p in (proj / "src").glob("m*.wings") if p.name != "main.wings"]), 9
            )


if __name__ == "__main__":
    unittest.main()
