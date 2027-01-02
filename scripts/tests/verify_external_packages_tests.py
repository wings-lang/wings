import hashlib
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

    def test_verify_vendored_archives_detects_good_and_tampered_digest(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            app = root / "examples" / "demo"
            vendor = app / "vendor" / "sha256"
            vendor.mkdir(parents=True)
            payload = b"archive-bytes"
            digest = hashlib.sha256(payload).hexdigest()
            (vendor / f"{digest}.tar.gz").write_bytes(payload)
            (app / "wings.json").write_text(
                json.dumps({"name": "demo", "dependencies": {"dep": {"hash": f"sha256:{digest}"}}})
            )
            ok = ext.verify_vendored_archives(root)
            self.assertEqual(ok["status"], "ok")
            self.assertEqual(ok["verified"], 1)

            (vendor / f"{digest}.tar.gz").write_bytes(b"tampered")
            bad = ext.verify_vendored_archives(root)
            self.assertEqual(bad["status"], "archive_mismatch")
            self.assertEqual(len(bad["errors"]), 1)

    def test_pinned_baseline_covers_all_external_repos(self):
        self.assertEqual(len(ext.PINNED_REPOS), 14)
        for lib in ext.SEVEN_CHECK_LIBS:
            self.assertIn(lib, ext.PINNED_REPOS)
        for extra in ("wings-http", "wings-sqlite", "wings-live", "wings-examples", "wings-redis", "wings-pg", "wings-vscode"):
            self.assertIn(extra, ext.PINNED_REPOS)


if __name__ == "__main__":
    unittest.main()
