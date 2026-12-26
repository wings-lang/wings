import json
import tempfile
import unittest
from pathlib import Path
import sys

SCRIPTS_DIR = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(SCRIPTS_DIR))

import verify_external_packages as ext


class VerifyExternalPackagesTests(unittest.TestCase):
    def test_assert_json_reply_rejects_exit_zero_error_payload(self):
        with self.assertRaises(AssertionError) as ctx:
            ext.assert_json_reply('{"error":"unknown handler check"}\n', {"reply": True}, "demo")
        self.assertIn("unknown handler check", str(ctx.exception))

    def test_assert_json_reply_accepts_exact_match(self):
        parsed = ext.assert_json_reply('{"reply":true}\n', {"reply": True}, "demo")
        self.assertEqual(parsed, {"reply": True})

    def test_patch_check_example_exposes_pub_handler_and_rpc_allowlist(self):
        with tempfile.TemporaryDirectory() as tmp:
            app = Path(tmp)
            (app / "src").mkdir()
            (app / "wings.json").write_text(
                json.dumps({"name": "demo", "kind": "app", "entry": "src/main.wings", "start": "Main"})
            )
            (app / "src/main.wings").write_text("actor Main {\n  on check -> bool => true\n}\n")
            ext.patch_check_example(app)
            manifest = json.loads((app / "wings.json").read_text())
            self.assertEqual(manifest["rpc"], ["check"])
            self.assertIn("pub on check", (app / "src/main.wings").read_text())

    def test_pinned_baseline_covers_all_nine_libs_and_examples(self):
        self.assertEqual(len(ext.PINNED_REPOS), 10)
        for lib in ext.SEVEN_CHECK_LIBS:
            self.assertIn(lib, ext.PINNED_REPOS)


if __name__ == "__main__":
    unittest.main()
