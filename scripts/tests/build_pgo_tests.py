import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import build_pgo


class ProfileTools(unittest.TestCase):
    @patch("build_pgo.subprocess.run")
    def test_uses_active_sysroot_for_named_toolchain(self, run):
        host = "x86_64-unknown-linux-gnu"
        with tempfile.TemporaryDirectory() as temporary:
            sysroot = Path(temporary) / f"stable-{host}"
            run.return_value.stdout = f"{sysroot}\n{host}\n"
            tool = sysroot / "lib/rustlib" / host / "bin/llvm-profdata"
            with self.assertRaisesRegex(ValueError, "rustup component add llvm-tools"):
                build_pgo.llvm_profdata()
            tool.parent.mkdir(parents=True)
            tool.touch()
            self.assertEqual(build_pgo.llvm_profdata(), tool)
            self.assertEqual(run.call_args.args[0], ["rustc", "--print", "sysroot", "--print", "host-tuple"])
